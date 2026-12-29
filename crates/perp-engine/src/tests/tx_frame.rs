//! Tx-framed perf harness — the `perf_tx_*` benches behind the T3 (undo-log) A/B gate.
//!
//! The direct-handler benches (`trading::tests::perf`: `perf_block_*`, `perf_place_rest_then_cancel`)
//! call the engine's handlers with no call shell, no journal checkpoint and no `commit_tx`. They
//! cannot see a cost that lands per CALL (a savepoint the shell opens) or per TRANSACTION (an undo
//! log released at `commit_tx`), and with no tx boundary every key would be recorded once for the
//! whole run. Every call here is framed exactly like the revm handler runs a precompile call on
//! chain (`commit_only_conservation::framed_place` is the pattern):
//!
//! ```text
//! cp = journal.checkpoint()                     ┐
//! out = run_perp_dex_call(..)                    │ timed: "call"
//! out.reverted ? checkpoint_revert(cp) : commit  ┘
//! logs = take_logs()                              untimed (the receipt's logs; O(1) move)
//! records = undo_records()                        untimed (diagnostic)
//! journal.commit_tx()                             timed: "commit_tx"
//! ```
//!
//! The gated figure is µs/call = (call + commit_tx) / calls: `commit_tx` is INSIDE it, because
//! that is where T3 moves the release of every snapshotted pre-image. It is also reported on its
//! own (`commit_tx share`).
//!
//! Every `block` calls ([`TxFramer::call_blk`]) the block executor's boundary runs on a [`TxCtx`]:
//! `take_perp_delta` (timed separately, NOT in µs/call), the delta merged into the committed store
//! ([`CanonDb`], reth's `canonical_perp` shape: canonical bytes + the decoded `Arc`), and a fresh
//! live store — so the next block cold-fills from the committed store exactly like a fresh
//! production journal (and pays the first-touch copy-on-write the way chain execution does).
//!
//! Environment knobs (all optional):
//! * `PERP_TX_SMOKE=1` — shrink every workload ~20x (a debug-build smoke run, not a measurement);
//! * `PERP_TX_SCALE=K` — multiply every workload by K (default 1; the defaults run ~30–100 ms of
//!   timed calls each in release — raise K when the A/B's median absolute deviation is too wide);
//! * `PERP_TX_BLOCK=N` — calls per simulated block (default 400; 0 = no boundaries).
//!
//! Run (release, pinned, one thread):
//! `cargo test -p perp-engine --release --lib perf_tx_ -- --ignored --nocapture --test-threads=1`.
//! Each bench prints a human block and one `PERF_TX <label> key=value ...` line for scripts.

use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use alloy_sol_types::SolError;
use context::{BlockEnv, CfgEnv, Context, ContextTr, Journal, JournalTr, TxEnv};
use context_interface::journaled_state::PerpBlob;
use database::{Database, InMemoryDB};
use primitives::{hardfork::SpecId, Address, Log, StorageKey, StorageValue, B256, U256};

use crate::{run_perp_dex_call, typed_store::TypedPerpStore, PerpOutput};

/// Gas limit handed to every framed call (the shell charges a flat per-selector cost far below).
pub(crate) const GAS: u64 = 30_000_000;

/// Default calls per simulated block (the T3 spec's B).
pub(crate) const DEFAULT_BLOCK: u64 = 400;

/// Whether `PERP_TX_SMOKE` asks for the shrunken debug-build smoke size.
pub(crate) fn smoke() -> bool {
    std::env::var("PERP_TX_SMOKE").is_ok_and(|v| v != "0" && !v.is_empty())
}

/// `PERP_TX_SCALE` (default 1, at least 1).
pub(crate) fn scale() -> u64 {
    std::env::var("PERP_TX_SCALE")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1u64)
        .max(1)
}

/// A workload size: `n × PERP_TX_SCALE` normally, `n / 20` (at least `floor`) under
/// `PERP_TX_SMOKE`.
pub(crate) fn size(n: u64, floor: u64) -> u64 {
    if smoke() {
        (n / 20).max(floor)
    } else {
        n * scale()
    }
}

/// Calls per simulated block: `PERP_TX_BLOCK`, else [`DEFAULT_BLOCK`].
pub(crate) fn block_calls() -> u64 {
    std::env::var("PERP_TX_BLOCK")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_BLOCK)
}

// ── Committed store ───────────────────────────────────────────────────────────

/// In-memory stand-in for reth's committed off-trie store (`canonical_perp`), as in
/// `revm-precompile`'s `bench_util::CanonPerpDb`: serves the journal's cross-block cold reads once
/// a simulated block boundary has drained the overlay and reset the live store. EVM-side reads
/// fall through to an [`InMemoryDB`].
#[derive(Debug, Default)]
pub(crate) struct CanonDb {
    pub(crate) inner: InMemoryDB,
    pub(crate) perp: HashMap<B256, (Vec<u8>, Option<Arc<PerpBlob>>)>,
}

impl Database for CanonDb {
    type Error = <InMemoryDB as Database>::Error;

    fn basic(&mut self, address: Address) -> Result<Option<state::AccountInfo>, Self::Error> {
        self.inner.basic(address)
    }

    fn code_by_hash(&mut self, code_hash: B256) -> Result<state::Bytecode, Self::Error> {
        self.inner.code_by_hash(code_hash)
    }

    fn storage(&mut self, address: Address, index: StorageKey) -> Result<StorageValue, Self::Error> {
        self.inner.storage(address, index)
    }

    fn block_hash(&mut self, number: u64) -> Result<B256, Self::Error> {
        self.inner.block_hash(number)
    }

    fn perp_storage(&mut self, key: B256) -> Result<Vec<u8>, Self::Error> {
        Ok(self.perp.get(&key).map(|(b, _)| b.clone()).unwrap_or_default())
    }

    fn perp_load_arc(&mut self, key: B256) -> Result<Option<Arc<PerpBlob>>, Self::Error> {
        Ok(self.perp.get(&key).and_then(|(_, d)| d.clone()))
    }
}

/// The revm context of the block-framed benches: a real `Journal` over a [`CanonDb`].
pub(crate) type TxCtx = Context<BlockEnv, TxEnv, CfgEnv, CanonDb, Journal<CanonDb>, ()>;

/// A fresh [`TxCtx`] with `accounts` loaded into the EVM journal, under the same isolated-margin
/// test default as the suites' `make_ctx` (`margin_type::test_gate::isolated_by_default`).
pub(crate) fn make_tx_ctx(accounts: &[Address]) -> TxCtx {
    crate::margin::margin_type::test_gate::isolated_by_default();
    let mut ctx: TxCtx = Context::new(CanonDb::default(), SpecId::CANCUN);
    for &a in [crate::PERP_DEX_ADDRESS].iter().chain(accounts) {
        JournalTr::load_account(ctx.journal_mut(), a).unwrap();
    }
    ctx
}

/// The block executor's boundary on a [`TxCtx`]: harvest the block's perp delta, merge it into the
/// committed store, and hand the journal a fresh live store (in place — `perp_live_init` asserts
/// single-init). Returns the number of delta keys.
pub(crate) fn end_block(ctx: &mut TxCtx) -> usize {
    let delta = ctx.journal_mut().take_perp_delta();
    let keys = delta.len();
    merge_and_reset(ctx, delta);
    keys
}

/// Merges a harvested block delta into the committed store and hands the journal a fresh live
/// store — [`end_block`] for a caller that inspects the delta first.
pub(crate) fn merge_and_reset(ctx: &mut TxCtx, delta: context_interface::journaled_state::PerpDelta) {
    for (k, e) in delta {
        if e.bytes.is_empty() {
            ctx.db_mut().perp.remove(&k);
        } else {
            ctx.db_mut().perp.insert(k, (e.bytes, e.decoded));
        }
    }
    if let Some(store) = ctx.journal_mut().perp_live_get_mut() {
        if let Some(typed) = store.as_any_mut().downcast_mut::<TypedPerpStore>() {
            *typed = TypedPerpStore::default();
        }
    }
}

/// Undo records the current transaction holds right before its `commit_tx` — the T3 spec's
/// records/call: the journal's byte-overlay undo length plus the live typed store's
/// (`JournalTr::perp_undo_len`). (`None` at the pre-T3 baseline, which printed `n/a`.)
pub(crate) fn undo_records<CTX: ContextTr>(ctx: &mut CTX) -> Option<u64> {
    Some(JournalTr::perp_undo_len(ctx.journal_ref()) as u64)
}

// ── The framer ────────────────────────────────────────────────────────────────

/// Frames calls like the handler and accumulates their timings. See the module docs.
pub(crate) struct TxFramer {
    /// Calls per simulated block for [`Self::call_blk`]; 0 = never.
    pub(crate) block: u64,
    /// Seconds the block clock advances at each boundary (0 = frozen clock).
    pub(crate) ts_step: u64,
    calls: u64,
    reverted: u64,
    call_time: Duration,
    commit_tx_time: Duration,
    /// Per-call (call + commit_tx) nanoseconds, for the median.
    samples: Vec<u64>,
    records: Option<u64>,
    blocks: u64,
    block_time: Duration,
    block_keys: u64,
    since_block: u64,
    /// The test-only checks of the price levels are no part of a node's call.
    _unchecked: crate::storage::level_check::Allowed,
}

impl TxFramer {
    /// A framer that ends a block every `block` calls of [`Self::call_blk`].
    pub(crate) fn new(block: u64) -> Self {
        Self {
            block,
            ts_step: 0,
            calls: 0,
            reverted: 0,
            call_time: Duration::ZERO,
            commit_tx_time: Duration::ZERO,
            samples: Vec::new(),
            records: Some(0),
            blocks: 0,
            block_time: Duration::ZERO,
            block_keys: 0,
            since_block: 0,
            _unchecked: crate::storage::level_check::allow_faults(),
        }
    }

    /// One framed call (checkpoint → call → commit/revert → take_logs → commit_tx). Panics on a
    /// hard failure (`Err`): the workloads here never produce one. Returns the output and the
    /// call's logs (taken before `commit_tx`, as the handler takes the receipt's).
    pub(crate) fn call<CTX: ContextTr>(
        &mut self,
        ctx: &mut CTX,
        caller: Address,
        input: &[u8],
    ) -> (PerpOutput, Vec<Log>) {
        let t0 = Instant::now();
        let cp = ctx.journal_mut().checkpoint();
        let res = run_perp_dex_call(input, GAS, caller, U256::ZERO, false, ctx);
        let reverted = !matches!(res, Ok(ref o) if !o.reverted);
        if reverted {
            ctx.journal_mut().checkpoint_revert(cp);
        } else {
            ctx.journal_mut().checkpoint_commit();
        }
        let call_dt = t0.elapsed();
        let out = res.unwrap_or_else(|e| panic!("perf_tx: a framed call hard-failed: {e:?}"));
        let logs = JournalTr::take_logs(ctx.journal_mut());
        let recs = undo_records(ctx);
        let t1 = Instant::now();
        ctx.journal_mut().commit_tx();
        let commit_dt = t1.elapsed();

        self.calls += 1;
        self.reverted += reverted as u64;
        self.call_time += call_dt;
        self.commit_tx_time += commit_dt;
        self.samples.push((call_dt + commit_dt).as_nanos() as u64);
        self.records = match (self.records, recs) {
            (Some(a), Some(b)) => Some(a + b),
            _ => None,
        };
        (out, logs)
    }

    /// [`Self::call`] that must not revert (decodes the reason into the panic otherwise).
    pub(crate) fn call_ok<CTX: ContextTr>(
        &mut self,
        ctx: &mut CTX,
        caller: Address,
        input: &[u8],
    ) -> (PerpOutput, Vec<Log>) {
        let (out, logs) = self.call(ctx, caller, input);
        assert!(!out.reverted, "perf_tx: a framed call reverted: {}", reason(&out));
        (out, logs)
    }

    /// [`Self::call_ok`] on a [`TxCtx`], then the block boundary when `block` calls have run
    /// since the last one.
    pub(crate) fn call_blk(
        &mut self,
        ctx: &mut TxCtx,
        caller: Address,
        input: &[u8],
    ) -> (PerpOutput, Vec<Log>) {
        let r = self.call_ok(ctx, caller, input);
        self.since_block += 1;
        if self.block > 0 && self.since_block >= self.block {
            self.end_block(ctx);
        }
        r
    }

    /// Runs the block boundary now (timed separately; see the module docs).
    pub(crate) fn end_block(&mut self, ctx: &mut TxCtx) {
        let t = Instant::now();
        let delta = ctx.journal_mut().take_perp_delta();
        self.block_time += t.elapsed();
        self.block_keys += delta.len() as u64;
        self.blocks += 1;
        self.since_block = 0;
        merge_and_reset(ctx, delta);
        if self.ts_step > 0 {
            ctx.block.timestamp += U256::from(self.ts_step);
        }
    }

    /// Ends a trailing partial block, so every call's delta is harvested and timed.
    pub(crate) fn finish(&mut self, ctx: &mut TxCtx) {
        if self.since_block > 0 {
            self.end_block(ctx);
        }
    }

    /// Prints the result block and the `PERF_TX` key=value line. Returns µs/call.
    pub(crate) fn report(&mut self, label: &str) -> f64 {
        let calls = self.calls.max(1) as f64;
        let total = self.call_time + self.commit_tx_time;
        let us_call = total.as_nanos() as f64 / 1e3 / calls;
        let commit_pct = 100.0 * self.commit_tx_time.as_nanos() as f64 / total.as_nanos().max(1) as f64;
        self.samples.sort_unstable();
        let p50 = self.samples.get(self.samples.len() / 2).copied().unwrap_or(0) as f64 / 1e3;
        let blk_us = self.block_time.as_nanos() as f64 / 1e3 / self.blocks.max(1) as f64;
        let blk_amort = self.block_time.as_nanos() as f64 / 1e3 / calls;
        let recs = match self.records {
            Some(r) => format!("{:.2}", r as f64 / calls),
            None => "n/a".to_string(),
        };
        println!(
            "PERF TX {label}: {} calls ({} reverted), {} blocks of {}",
            self.calls, self.reverted, self.blocks, self.block
        );
        println!("  us/call (frame + call + commit_tx) {us_call:.3}  [p50 {p50:.3}]");
        println!("  commit_tx share {commit_pct:.2}%");
        println!(
            "  block-end take_perp_delta {blk_us:.1} us/block ({:.1} keys/block), {blk_amort:.3} \
             us/call amortized",
            self.block_keys as f64 / self.blocks.max(1) as f64
        );
        println!("  undo records/call {recs}");
        println!(
            "PERF_TX {} us_per_call={us_call:.4} p50_us={p50:.4} commit_tx_pct={commit_pct:.3} \
             records_per_call={recs} calls={} reverted={} blocks={} block_us={blk_us:.2}",
            label.split_whitespace().next().unwrap_or(label),
            self.calls,
            self.reverted,
            self.blocks
        );
        us_call
    }
}

/// The revert reason of a reverted output ("" when it is not an `Error(string)`).
pub(crate) fn reason(out: &PerpOutput) -> String {
    alloy_sol_types::Revert::abi_decode(&out.bytes)
        .map(|r| r.reason)
        .unwrap_or_default()
}

/// The order id a successful `placeOrder` returns.
pub(crate) fn order_id(out: &PerpOutput) -> [u8; 32] {
    out.bytes[..32].try_into().expect("placeOrder returns a 32-byte id")
}
