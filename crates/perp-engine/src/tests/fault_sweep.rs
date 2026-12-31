//! **Fault sweeps**: the undo backstop under a failpoint after EVERY perp write of every call of
//! the pinned scenarios (`crate::fault`, the test-only `fault-inject` feature).
//!
//! The scenarios' own choke points — the isolated golden's `dex_call` / `dex_call_expect_revert`,
//! the cross golden's `run` / `refused`, the fixture exporter's `Recorder::send` — call
//! [`maybe_sweep`] before their real call. While a sweep is active on the thread ([`Sweeping`]),
//! that sweeps the call on COPIES of the host, at a fresh transaction boundary: for each kind
//! (`Reject`, `Fatal`) and `k = 1, 2, …`, the `k`-th hooked write of a trial copy fails, until
//! `k` is past the call's last write. The real call then runs un-armed on the real host, so each
//! scenario still ends at its pinned values — which every sweep test asserts.
//!
//! What a trial must give, against the copy's state before the call ([`Print`]: the block's net
//! perp delta on both tiers, the logs, the batch working set, the depth —
//! and the typed store's non-dirty cache, which must agree wherever both sides hold an entry):
//!
//! * **`Reject`** → `Ok(reverted)`, and the state exactly as before — except that a SIGNED call may
//!   keep its replay burn (the replay guard's keys, `keys::is_replay_guard_key`: sticky writes).
//!   The transaction then continues identically: the same call, un-armed, gives exactly the
//!   un-armed reference's output, logs and state — or, once the signature is burned, reverts as a
//!   duplicate.
//! * **`Fatal`** → `Err(Fatal)` (never swallowed), and after the handler's `discard_tx` the state
//!   is EXACTLY as before, burn included; the call then re-runs exactly like the reference.
//! * **Absorbed** (`Ok`, not reverted, after an injected `Reject`) is accepted only where the
//!   contract absorbs a reject by design, each listed in [`Absorbed`]: the signed calls'
//!   best-effort seen-log GC, and a SYSTEM-LOOP ITEM's skip (T4 — a liquidation candidate, a
//!   trigger fire or an out-of-band expiry whose attempt faulted inside its own checkpoint is rolled
//!   back and skipped; the tick stands). A skip is verified EXACTLY ([`assert_skip_exact`]): the
//!   trial must equal a FORCED-SKIP REFERENCE — the same call, on the same state, with the same
//!   item skipped at its start (`fault::force_skip`) — in output, logs, state and cache, which
//!   proves the item's partial writes and logs were rolled back exactly, its locals restored and
//!   charged, and every later item ran the same; and the skip must have done what its kind does —
//!   a liquidation candidate quarantined, a fire's trigger spent with `AlgoOrderCancelled(12)`
//!   right before the skip row, an expired order still resting. A BATCH never
//!   absorbs one (T4): every hook fires right after a counted write, so a fault inside a batch item
//!   is after that item's first write, and the whole call must revert (`reject_mid_batch`); an
//!   absorbed one would mean the per-item write witness missed a write. Anything else fails the
//!   sweep.
//! * **A STEP of a price batch** (`updateIndexPrices`, v47: one market's price, stops or
//!   liquidation sweep) absorbs a `Reject` outside every item the same way, and is verified the
//!   same way: the reference skips the whole step at its start.
//! * **A `Fatal` inside an item** is never caught: it closes the item's checkpoint and propagates
//!   (`fatal_in_item`), and the `Fatal` arm's exact rollback — the journal depth included — is the
//!   oracle for every inner checkpoint being closed.
//! * **Panics**: never accepted (T4 deleted the liquidation sweep's `panic!`s).
//!
//! The READ sweeps ([`Sweeping::start_reads`], `mod reads`) use the other failpoint instead: the
//! `k`-th host READ of a trial fails with a storage error (`fault::arm_read`), and every trial must
//! come back `Err(Fatal)` with an empty skip log and discard exactly — a node-local storage error
//! is never a revert, a skip, a `Rejected` batch tag or a `TriggerRejected` (T4 P0).
//!
//! Size: the two golden scenarios (and their fixture replays) sweep every call; the other fixture
//! scenarios every `PERP_FAULT_SWEEP_STRIDE`-th (default 7), plus the calls a scenario marks as KEY
//! calls ([`sweep_next_call`]: `same_second`'s liquidation and trigger-fire ticks and its first
//! collecting signed call), whatever the stride. The `#[ignore]`d `full::*` and `reads::full::*`
//! tests sweep every call of those too, under `PERP_FAULT_SWEEP_FULL=1` — release CI runs
//! `cargo test --release -p perp-engine --lib --features fault-inject -- --ignored
//! fault_sweep::full fault_sweep::reads::full`, naming BOTH groups: libtest filters are substrings,
//! and `fault_sweep::full` alone never selects `fault_sweep::reads::full::*`.
//!
//! Run: `cargo test -p perp-engine --lib --features fault-inject fault_sweep`. The oracle-tick
//! trigger sweep lives with its fixture (`risk::tests::algo::algo_trigger_rejected`).

use std::cell::{Cell, RefCell};
use std::panic::{catch_unwind, AssertUnwindSafe};

use alloy_sol_types::{SolCall, SolError};
use context::{BlockEnv, CfgEnv, Context, ContextTr, Journal, JournalTr, TxEnv};
use database::InMemoryDB;
use primitives::{Address, Log, B256, U256};

use perp_core::{keys::is_replay_guard_key, typed_store::TypedPerpStore};

use crate::{
    fault::{self, FaultKind},
    host::{InMemoryHost, PerpHost},
    interface::IPerpDex,
    run_perp_dex_call, PerpError, PerpOutput,
};

/// The concrete revm context the golden scenarios run on.
pub(crate) type TestCtx = Context<BlockEnv, TxEnv, CfgEnv, InMemoryDB, Journal<InMemoryDB>, ()>;

// ── What a failed call must leave untouched ──────────────────────────────────────────────────

/// A host's observable state at a transaction boundary. `==` compares everything but the cache,
/// which [`Print::cache_off`] compares.
#[derive(Clone, Debug)]
pub(crate) struct Print {
    /// The block's net perp delta so far (both tiers), sorted by key.
    delta: Vec<(B256, Vec<u8>)>,
    /// Logs of the current transaction (the journal clears them at its tx boundary; the standalone
    /// host keeps a block-long stream, which only ever grows or is truncated).
    logs: usize,
    /// A batch working set is attached.
    attached: bool,
    /// The journal depth.
    depth: usize,
    /// The typed live store, for its RESIDENT entries: the block delta shows only the dirty ones,
    /// but a non-dirty cache entry a rollback restored wrongly would be served to every later read.
    cache: Cache,
}

/// A copy of the typed live store, kept for [`Print::cache_off`] (its `Debug` is a summary).
#[derive(Clone)]
pub(crate) struct Cache(TypedPerpStore);

impl std::fmt::Debug for Cache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Cache(..)")
    }
}

impl PartialEq for Print {
    fn eq(&self, o: &Print) -> bool {
        (&self.delta, self.logs, self.attached, self.depth)
            == (&o.delta, o.logs, o.attached, o.depth)
    }
}

impl Print {
    /// The keys whose cached entries disagree between the two: resident on both sides, with
    /// different values. An entry only one side holds is not compared (a cache fill the call
    /// made outlives its rollback, and mirrors the committed store).
    fn cache_off(&self, other: &Print) -> Vec<B256> {
        self.cache.0.resident_disagreements(&other.cache.0)
    }

    /// The keys whose bytes differ between the two deltas (present in either).
    fn delta_diff(&self, other: &Print) -> Vec<B256> {
        let a: std::collections::BTreeMap<_, _> = self.delta.iter().cloned().collect();
        let b: std::collections::BTreeMap<_, _> = other.delta.iter().cloned().collect();
        let mut keys: Vec<B256> = a.keys().chain(b.keys()).copied().collect();
        keys.sort();
        keys.dedup();
        keys.retain(|k| a.get(k) != b.get(k));
        keys
    }

    /// Equal except in the signed-call replay guard's keys (`keys::is_replay_guard_key`) — the
    /// sticky writes.
    fn eq_but_replay_guard(&self, other: &Print) -> bool {
        self.logs == other.logs
            && self.attached == other.attached
            && self.depth == other.depth
            && self.delta_diff(other).iter().all(is_replay_guard_key)
    }
}

/// A host the sweep can copy, frame and fingerprint.
pub(crate) trait SweepHost: PerpHost + Sized {
    /// A copy of the host at a fresh transaction boundary.
    fn cloned(&self) -> Self;
    /// Transaction boundary (`commit_tx`).
    fn tx_commit(&mut self);
    /// Discards the current transaction (the handler's `discard_tx`).
    fn tx_discard(&mut self);
    /// The state fingerprint.
    fn print(&self) -> Print;
    /// The log stream (the current transaction's, for the journal).
    fn logs(&self) -> &[Log];
}

impl SweepHost for TestCtx {
    fn cloned(&self) -> Self {
        let mut c = self.clone();
        c.journal_mut().commit_tx();
        c
    }
    fn tx_commit(&mut self) {
        self.journal_mut().commit_tx();
    }
    fn tx_discard(&mut self) {
        self.journal_mut().discard_tx();
    }
    fn print(&self) -> Print {
        let mut c = self.clone();
        let attached = c.live().batch_attached();
        let cache = Cache(c.live().clone());
        let mut delta: Vec<_> =
            c.journal_mut().take_perp_delta().into_iter().map(|(k, e)| (k, e.bytes)).collect();
        delta.sort();
        let j = self.journal_ref();
        Print { delta, logs: j.logs.len(), attached, depth: j.depth, cache }
    }
    fn logs(&self) -> &[Log] {
        &self.journal_ref().logs
    }
}

impl SweepHost for InMemoryHost {
    fn cloned(&self) -> Self {
        let mut c = self.clone();
        c.commit_tx();
        c
    }
    fn tx_commit(&mut self) {
        self.commit_tx();
    }
    fn tx_discard(&mut self) {
        self.discard_tx();
    }
    fn print(&self) -> Print {
        // The delta is the live store's and the overlay's alone: no need to copy the committed map.
        let mut c = InMemoryHost::default();
        c.live = self.live.clone();
        c.overlay = self.overlay.clone();
        let attached = c.live.batch_attached();
        let mut delta: Vec<_> = c.end_block().into_iter().map(|(k, e)| (k, e.bytes)).collect();
        delta.sort();
        let cache = Cache(self.live.clone());
        Print { delta, logs: self.logs.len(), attached, depth: self.call_depth(), cache }
    }
    fn logs(&self) -> &[Log] {
        &self.logs
    }
}

// ── The sweep mode (thread-local) ────────────────────────────────────────────────────────────

/// Totals of one sweep run.
#[derive(Clone, Debug, Default)]
pub(crate) struct Stats {
    /// Calls the scenario made through a hooked choke point.
    pub calls: u64,
    /// … of which the scenario marked as KEY calls ([`sweep_next_call`]): swept whatever the
    /// stride.
    pub key_calls: u64,
    /// Calls swept.
    pub swept: u64,
    /// Trials whose failpoint fired.
    pub trips: u64,
    /// `Reject` trips that reverted with the exact rollback.
    pub rejects: u64,
    /// … of which the signed call kept its replay burn.
    pub kept_burn: u64,
    /// `Fatal` trips that came back as `Err(Fatal)` and were discarded exactly.
    pub fatals: u64,
    /// … of which landed while a batch working set was attached (inside a batch's items).
    pub fatal_mid_batch: u64,
    /// `Reject` trips inside a batch's items, each of which reverted the WHOLE call (T4). Equal to
    /// `fatal_mid_batch`: both kinds trip at the same hooked writes.
    pub reject_mid_batch: u64,
    /// Absorbed `Reject`s, by kind.
    pub absorbed: Absorbed,
    /// `Fatal` trips inside a system-loop item, by kind: each propagated (never caught) after
    /// closing the item's checkpoint. Equal to the matching `absorbed` skips: both kinds trip at
    /// the same hooked writes.
    pub fatal_in_item: InItem,
    /// Largest `spent` (steps the attempt had spent before its fault) of an absorbed skip.
    pub max_skip_spent: u32,
    /// Absorbed liquidation skips whose attempt had spent ADL fills before the fault — the
    /// `adl_budget` restore exercised (amendment A10).
    pub adl_restores: u64,
    /// Absorbed liquidation skips whose attempt had set the deferral before the fault — the
    /// `deferred` restore exercised (amendment A10).
    pub deferred_restores: u64,
    /// Largest number of hooked writes one call made.
    pub max_writes: u64,
    /// READ sweeps ([`Sweeping::start_reads`]): trials whose read failpoint fired, each of which
    /// came back `Err(Fatal)` with no skip and was discarded exactly.
    pub read_trips: u64,
    /// Largest number of host reads one call made.
    pub max_reads: u64,
}

/// Injected `Reject`s a call absorbed by contract. (A batch's abort-forward was one until T4; a
/// batch now reverts whole on a fault after an item's first write.)
#[derive(Clone, Debug, Default)]
pub(crate) struct Absorbed {
    /// A signed call's best-effort seen-log GC (`signing::gc_seen_buckets_best_effort`): the
    /// GC is storage bounding only, and its partial deletes are sticky replay-guard writes.
    pub signed_gc: u64,
    /// A liquidation candidate's skip (T4): rolled back by its own checkpoint, quarantined, and
    /// verified against the forced-skip reference.
    pub liquidation_skip: u64,
    /// A trigger fire's skip (T4).
    pub fire_skip: u64,
    /// An out-of-band expiry's skip (T4).
    pub expiry_skip: u64,
    /// The skip of a price batch's step, by stage (v47).
    pub step_skip: [u64; 3],
}

/// Per system-loop item kind.
#[derive(Clone, Debug, Default)]
pub(crate) struct InItem {
    pub liquidation: u64,
    pub fire: u64,
    pub expiry: u64,
    /// Inside a price batch's step and outside every item, by stage (v47).
    pub step: [u64; 3],
}

impl InItem {
    fn bump(&mut self, kind: crate::sweep_skip::SkipKind) {
        use crate::sweep_skip::SkipKind::*;
        match kind {
            IsolatedLiquidation | CrossLiquidation => self.liquidation += 1,
            TriggerFire => self.fire += 1,
            BandExpiry => self.expiry += 1,
            PriceStep | StopsStep | LiquidationsStep => self.step[kind.stage() as usize] += 1,
        }
    }
}

struct Mode {
    stride: u64,
    /// The READ failpoint instead of the write failpoint ([`read_sweep_call`]).
    reads: bool,
    stats: Stats,
}

std::thread_local! {
    static MODE: RefCell<Option<Mode>> = const { RefCell::new(None) };
    /// Re-entrancy guard: the sweep's own reference and continuation calls are not swept.
    static INSIDE: Cell<bool> = const { Cell::new(false) };
    /// [`sweep_next_call`] was called: the next call through [`maybe_sweep`] is a KEY call.
    static KEY_NEXT: Cell<bool> = const { Cell::new(false) };
}

/// Marks the NEXT call a scenario sends through its choke point as a KEY call: an active sweep
/// sweeps it whatever its stride (amendment T3 — a strided sweep must not skip the calls a
/// scenario exists for, such as `same_second`'s liquidation and trigger-fire ticks and its first
/// collecting signed call). Consumed by that call, sweep or no sweep.
pub(crate) fn sweep_next_call() {
    KEY_NEXT.set(true);
}

/// RAII sweep mode on this thread; [`Sweeping::finish`] returns the totals.
#[must_use]
pub(crate) struct Sweeping(());

impl Sweeping {
    /// Sweeps every `stride`-th call (`1` = every call).
    pub(crate) fn start(stride: u64) -> Sweeping {
        Self::start_mode(stride, false)
    }

    /// Sweeps every `stride`-th call with the READ failpoint (`fault::arm_read`, amendment A10):
    /// every host read of the call fails in turn ([`read_sweep_call`]).
    pub(crate) fn start_reads(stride: u64) -> Sweeping {
        Self::start_mode(stride, true)
    }

    fn start_mode(stride: u64, reads: bool) -> Sweeping {
        assert!(stride >= 1);
        MODE.with(|m| {
            let prev = m.borrow_mut().replace(Mode { stride, reads, stats: Stats::default() });
            assert!(prev.is_none(), "nested sweep mode");
        });
        Sweeping(())
    }

    /// Ends the mode and returns its totals.
    pub(crate) fn finish(self) -> Stats {
        let mode = MODE.with(|m| m.borrow_mut().take()).expect("sweep mode on");
        std::mem::forget(self);
        assert!(!fault::armed(), "a sweep left the failpoint armed");
        mode.stats
    }
}

impl Drop for Sweeping {
    fn drop(&mut self) {
        MODE.with(|m| m.borrow_mut().take());
    }
}

/// The strided fixture scenarios' stride: `PERP_FAULT_SWEEP_STRIDE` (default 7).
pub(crate) fn fixture_stride() -> u64 {
    std::env::var("PERP_FAULT_SWEEP_STRIDE").ok().and_then(|s| s.parse().ok()).unwrap_or(7).max(1)
}

/// `PERP_FAULT_SWEEP_FULL=1`: the `#[ignore]`d `full::*` sweeps run (every call of every fixture).
fn full_mode() -> bool {
    std::env::var("PERP_FAULT_SWEEP_FULL").is_ok_and(|v| v == "1")
}

/// The choke-point hook: sweeps `caller`'s call `input` on copies of `h` when a sweep is active on
/// this thread and this call is on its stride. The caller holds
/// `trading::tests::lock_tripwire_counter()` (the scenarios do, for their own pin).
pub(crate) fn maybe_sweep<H: SweepHost>(h: &H, caller: Address, input: &[u8], gas: u64) {
    if INSIDE.get() {
        return;
    }
    let key = KEY_NEXT.replace(false);
    let (due, reads) = MODE.with(|m| {
        let mut m = m.borrow_mut();
        let Some(mode) = m.as_mut() else { return (false, false) };
        mode.stats.calls += 1;
        mode.stats.key_calls += u64::from(key);
        (key || (mode.stats.calls - 1) % mode.stride == 0, mode.reads)
    });
    if !due {
        return;
    }
    INSIDE.set(true);
    let mut stats = Stats::default();
    let r = catch_unwind(AssertUnwindSafe(|| {
        if reads {
            read_sweep_call(h, caller, input, gas, &mut stats)
        } else {
            sweep_call(h, caller, input, gas, &mut stats)
        }
    }));
    INSIDE.set(false);
    if let Err(p) = r {
        std::panic::resume_unwind(p);
    }
    MODE.with(|m| {
        let mut m = m.borrow_mut();
        let s = &mut m.as_mut().expect("sweep mode on").stats;
        s.swept += 1;
        s.trips += stats.trips;
        s.rejects += stats.rejects;
        s.kept_burn += stats.kept_burn;
        s.fatals += stats.fatals;
        s.fatal_mid_batch += stats.fatal_mid_batch;
        s.reject_mid_batch += stats.reject_mid_batch;
        s.absorbed.signed_gc += stats.absorbed.signed_gc;
        s.absorbed.liquidation_skip += stats.absorbed.liquidation_skip;
        s.absorbed.fire_skip += stats.absorbed.fire_skip;
        s.absorbed.expiry_skip += stats.absorbed.expiry_skip;
        s.fatal_in_item.liquidation += stats.fatal_in_item.liquidation;
        s.fatal_in_item.fire += stats.fatal_in_item.fire;
        s.fatal_in_item.expiry += stats.fatal_in_item.expiry;
        for i in 0..3 {
            s.absorbed.step_skip[i] += stats.absorbed.step_skip[i];
            s.fatal_in_item.step[i] += stats.fatal_in_item.step[i];
        }
        s.max_skip_spent = s.max_skip_spent.max(stats.max_skip_spent);
        s.adl_restores += stats.adl_restores;
        s.deferred_restores += stats.deferred_restores;
        s.max_writes = s.max_writes.max(stats.max_writes);
        s.read_trips += stats.read_trips;
        s.max_reads = s.max_reads.max(stats.max_reads);
    });
}

// ── The sweep of one call ────────────────────────────────────────────────────────────────────

/// The selector a call's handler runs (an `asSubAccount` envelope's INNER one).
fn effective_selector(input: &[u8]) -> [u8; 4] {
    let sel: [u8; 4] = input[..4].try_into().unwrap();
    if sel == IPerpDex::asSubAccountCall::SELECTOR {
        if let Ok(c) = IPerpDex::asSubAccountCall::abi_decode(input) {
            if let Some(inner) = c.data.get(..4) {
                return inner.try_into().unwrap();
            }
        }
    }
    sel
}

fn is_batch(sel: [u8; 4]) -> bool {
    use IPerpDex::*;
    [
        batchPlaceOrdersCall::SELECTOR,
        batchCancelOrdersCall::SELECTOR,
        batchPlaceOrdersSignedCall::SELECTOR,
        batchCancelOrdersSignedCall::SELECTOR,
        // v46 B: one driver run over a modify's cancels then its new orders.
        modifyOrdersCall::SELECTOR,
        modifyOrdersSignedCall::SELECTOR,
    ]
    .contains(&sel)
}

/// A signed selector — the shell's own list (`call::SIGNED_SELECTORS`, seventeen since v47), so a new
/// one is swept as signed without being listed here too.
fn is_signed(sel: [u8; 4]) -> bool {
    crate::call::is_signed_selector(sel)
}

fn revert_reason(out: &PerpOutput) -> String {
    alloy_sol_types::Revert::abi_decode(&out.bytes)
        .map(|r| r.reason)
        .unwrap_or_else(|_| format!("0x{}", primitives::hex::encode(&out.bytes)))
}

fn panic_message(p: &(dyn std::any::Any + Send)) -> String {
    p.downcast_ref::<String>()
        .cloned()
        .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
        .unwrap_or_else(|| "<non-string panic>".into())
}

/// One un-armed call as its own transaction: the result, the call's logs, the state after.
fn tx<H: SweepHost>(
    h: &mut H,
    caller: Address,
    input: &[u8],
    gas: u64,
) -> (Result<PerpOutput, PerpError>, Vec<Log>, Print) {
    let n = h.logs().len();
    let out = run_perp_dex_call(input, gas, caller, U256::ZERO, false, h);
    let logs = h.logs()[n..].to_vec();
    h.tx_commit();
    let print = h.print();
    (out, logs, print)
}

/// Sweeps one call (module docs). Holds the backstop and sweep-skip opt-outs for the trials, and
/// leaves the process-wide backstop and skip counters as it found them: the scenarios pin that
/// their REAL calls never needed the backstop and never skipped an item.
fn sweep_call<H: SweepHost>(h: &H, caller: Address, input: &[u8], gas: u64, stats: &mut Stats) {
    use core::sync::atomic::Ordering::Relaxed;
    let sel = effective_selector(input);
    let (batch, signed) = (is_batch(sel), is_signed(sel));

    let base = h.cloned();
    let pre = base.print();
    // The un-armed reference.
    let mut reference = base.cloned();
    let (ref_out, ref_logs, ref_print) = tx(&mut reference, caller, input, gas);
    drop(reference);

    let _allow = crate::call::allow_backstop();
    let _allow_skip = crate::sweep_skip::allow_sweep_skip();
    let backstop_before = crate::call::last_perp_write_then_revert();
    let skips_before = crate::sweep_skip::snapshot();
    let what_call = format!("{caller} {:#010x}", u32::from_be_bytes(sel));

    let n_logs = base.logs().len();
    for kind in [FaultKind::Reject, FaultKind::Fatal] {
        for k in 1u64.. {
            assert!(k < 100_000, "{what_call}: runaway sweep");
            let mut trial = base.cloned();
            let (res, tripped, hits, in_batch, in_item, skips) = {
                let _armed = fault::arm(k, kind);
                let res = catch_unwind(AssertUnwindSafe(|| {
                    run_perp_dex_call(input, gas, caller, U256::ZERO, false, &mut trial)
                }));
                (
                    res,
                    fault::take_tripped(),
                    fault::hits(),
                    fault::tripped_in_batch(),
                    fault::tripped_in_item(),
                    fault::take_skip_log(),
                )
            };
            assert!(!fault::armed(), "the trial guard did not disarm");
            if !tripped {
                // `k` is past the call's last hooked write: the trial ran the un-armed call.
                assert_eq!(hits, k - 1, "{what_call}: hook count");
                let out = res.unwrap_or_else(|p| {
                    panic!("{what_call}: an un-tripped trial panicked: {}", panic_message(&*p))
                });
                assert_eq!(out, ref_out, "{what_call}: an un-tripped trial is not the reference");
                assert!(skips.is_empty(), "{what_call}: an un-tripped trial skipped {skips:?}");
                stats.max_writes = stats.max_writes.max(hits);
                break;
            }
            stats.trips += 1;
            let what = format!("{what_call}: {kind:?} after hooked write {k}");
            let out = res.unwrap_or_else(|p| panic!("{what}: panicked: {}", panic_message(&*p)));
            // A skip absorbs a `Reject` and only a `Reject`: anything else left the log empty.
            if !matches!((kind, &out), (FaultKind::Reject, Ok(o)) if !o.reverted) {
                assert!(skips.is_empty(), "{what}: skipped {skips:?} yet came back {out:?}");
            }
            // The state the call left, inside its transaction.
            let post = trial.print();
            assert!(!post.attached, "{what}: the working set is still attached");
            if matches!((kind, &out), (FaultKind::Reject, Ok(o)) if o.reverted)
                || matches!((kind, &out), (FaultKind::Fatal, Err(PerpError::Fatal(_))))
            {
                assert_same_cache(&what, "the rolled-back call", &post, &pre);
            }
            match (kind, out) {
                (FaultKind::Reject, Ok(o)) if o.reverted => {
                    // A `Reject` inside a system-loop item is that item's skip, never the call's.
                    assert!(
                        in_item.is_none(),
                        "{what}: a Reject inside a {in_item:?} item reverted the whole call: \
                         {}",
                        revert_reason(&o)
                    );
                    stats.rejects += 1;
                    stats.reject_mid_batch += in_batch as u64;
                    trial.tx_commit();
                    if post == pre {
                        continue_like_reference(
                            &mut trial, caller, input, gas, &what, &ref_out, &ref_logs, &ref_print,
                        );
                    } else {
                        assert!(
                            signed && post.eq_but_replay_guard(&pre),
                            "{what}: the reverted call left a trace: keys {:?}\n  pre  {pre:?}\n  \
                             post {post:?}",
                            post.delta_diff(&pre)
                        );
                        stats.kept_burn += 1;
                        let (again, _, _) = tx(&mut trial, caller, input, gas);
                        let again =
                            again.unwrap_or_else(|e| panic!("{what}: re-run hard failure {e:?}"));
                        assert!(
                            again.reverted && revert_reason(&again).contains("duplicate signature"),
                            "{what}: the burned signature replays: {again:?}"
                        );
                    }
                }
                (FaultKind::Reject, Ok(o)) => {
                    // Absorbed: only where a reject is absorbed by contract (`Absorbed`).
                    let logs = trial.logs()[n_logs..].to_vec();
                    trial.tx_commit();
                    let after = trial.print();
                    if !skips.is_empty() {
                        // A system-loop item's skip (T4): exactly the one item the fault landed in.
                        assert_eq!(skips.len(), 1, "{what}: one fault, {} skips: {skips:?}", skips.len());
                        let rec = &skips[0];
                        assert_eq!(Some(rec.kind), in_item, "{what}: the skip is not the faulted item");
                        assert_eq!(rec.reason, fault::FAULT_REASON, "{what}: {rec:?}");
                        assert_skip_exact(
                            &what, &base, caller, input, gas, &Ok(o), &logs, &after, rec,
                        );
                        stats.max_skip_spent = stats.max_skip_spent.max(rec.spent);
                        stats.adl_restores += (rec.adl_at_fault < rec.adl_before) as u64;
                        stats.deferred_restores +=
                            (rec.deferred_at_fault && !rec.deferred_before) as u64;
                        use crate::sweep_skip::SkipKind::*;
                        match rec.kind {
                            IsolatedLiquidation | CrossLiquidation => {
                                stats.absorbed.liquidation_skip += 1
                            }
                            TriggerFire => stats.absorbed.fire_skip += 1,
                            BandExpiry => stats.absorbed.expiry_skip += 1,
                            PriceStep | StopsStep | LiquidationsStep => {
                                stats.absorbed.step_skip[rec.kind.stage() as usize] += 1
                            }
                        }
                    } else if batch && in_batch {
                        // The fault fired right after a counted write of an item: the WHOLE call
                        // must revert (T4), never pass as a write-clean `Rejected` — that would
                        // mean the per-item write witness missed its write and the batch carried
                        // on past a half-applied item.
                        panic!(
                            "{what}: a batch absorbed a fault after a counted write: {o:?} \
                             (reference {ref_out:?})"
                        );
                    } else if signed
                        && Ok(&o) == ref_out.as_ref()
                        && logs == ref_logs
                        && after.eq_but_replay_guard(&ref_print)
                    {
                        assert_same_cache(&what, "the absorbed GC fault", &after, &ref_print);
                        stats.absorbed.signed_gc += 1;
                    } else {
                        panic!(
                            "{what}: an injected reject was absorbed outside the listed \
                             absorbers: {o:?} (reference {ref_out:?}), keys off the reference \
                             {:?}",
                            after.delta_diff(&ref_print)
                        );
                    }
                }
                (FaultKind::Fatal, Err(PerpError::Fatal(_))) => {
                    // Never caught: an item's `Fatal` closed its checkpoint and propagated (the
                    // depth in `post == pre` below is the oracle for that).
                    if let Some(k) = in_item {
                        stats.fatal_in_item.bump(k);
                    }
                    assert!(
                        post == pre || (signed && post.eq_but_replay_guard(&pre)),
                        "{what}: the shell's revert left a trace: keys {:?}",
                        post.delta_diff(&pre)
                    );
                    trial.tx_discard();
                    let discarded = trial.print();
                    assert_eq!(discarded, pre, "{what}: discard_tx did not restore the tx start");
                    assert_same_cache(&what, "the discarded tx", &discarded, &pre);
                    stats.fatals += 1;
                    stats.fatal_mid_batch += in_batch as u64;
                    continue_like_reference(
                        &mut trial, caller, input, gas, &what, &ref_out, &ref_logs, &ref_print,
                    );
                }
                (_, other) => panic!("{what}: unexpected outcome {other:?}"),
            }
        }
    }
    assert!(!fault::armed());
    crate::call::PERP_WRITE_THEN_REVERT_COUNT.store(backstop_before.0, Relaxed);
    crate::call::LAST_WRITE_THEN_REVERT_SELECTOR.store(backstop_before.1, Relaxed);
    crate::sweep_skip::restore(&skips_before);
}

/// Sweeps one call with the READ failpoint (amendment A10, T4 P0): for `k = 1, 2, …` the `k`-th
/// host read of a trial copy fails with a storage error (`fault::arm_read`), until `k` is past the
/// call's last read. Whatever handler the error passes through — a batch item, a liquidation
/// candidate, a trigger fire, an expiry, the signed GC, a view's cross-check — the call must come
/// back `Err(Fatal)`: never a revert, never `Ok` (a swallowed read would be a per-item `Rejected`,
/// a `TriggerRejected` or a skip on the one node that could not read, and the state would fork).
/// The skip log stays empty, the shell's rollback leaves the state as before (a signed call may
/// keep its sticky burn until the handler discards the transaction), `discard_tx` restores the
/// transaction start exactly, and the call then re-runs exactly like the reference.
fn read_sweep_call<H: SweepHost>(h: &H, caller: Address, input: &[u8], gas: u64, stats: &mut Stats) {
    use core::sync::atomic::Ordering::Relaxed;
    let sel = effective_selector(input);
    let signed = is_signed(sel);

    let base = h.cloned();
    let pre = base.print();
    let mut reference = base.cloned();
    let (ref_out, ref_logs, ref_print) = tx(&mut reference, caller, input, gas);
    drop(reference);

    // A read fault is never a skip nor a backstop rollback the scenarios' pins should see.
    let _allow = crate::call::allow_backstop();
    let _allow_skip = crate::sweep_skip::allow_sweep_skip();
    let backstop_before = crate::call::last_perp_write_then_revert();
    let skips_before = crate::sweep_skip::snapshot();
    let what_call = format!("{caller} {:#010x}", u32::from_be_bytes(sel));

    for k in 1u64.. {
        assert!(k < 100_000, "{what_call}: runaway read sweep");
        let mut trial = base.cloned();
        let (res, tripped, hits, skips) = {
            let _armed = fault::arm_read(k);
            let res = catch_unwind(AssertUnwindSafe(|| {
                run_perp_dex_call(input, gas, caller, U256::ZERO, false, &mut trial)
            }));
            (res, fault::take_read_tripped(), fault::read_hits(), fault::take_skip_log())
        };
        if !tripped {
            assert_eq!(hits, k - 1, "{what_call}: read count");
            let out = res.unwrap_or_else(|p| {
                panic!("{what_call}: an un-tripped read trial panicked: {}", panic_message(&*p))
            });
            assert_eq!(out, ref_out, "{what_call}: an un-tripped read trial is not the reference");
            stats.max_reads = stats.max_reads.max(hits);
            break;
        }
        stats.read_trips += 1;
        let what = format!("{what_call}: storage error at host read {k}");
        let out = res.unwrap_or_else(|p| panic!("{what}: panicked: {}", panic_message(&*p)));
        assert!(
            matches!(out, Err(PerpError::Fatal(_))),
            "{what}: a storage read error must fail the transaction (Err(Fatal)), got {out:?}"
        );
        assert!(skips.is_empty(), "{what}: a storage read error became a skip: {skips:?}");
        let post = trial.print();
        assert!(!post.attached, "{what}: the working set is still attached");
        assert!(
            post == pre || (signed && post.eq_but_replay_guard(&pre)),
            "{what}: the shell's revert left a trace: keys {:?}",
            post.delta_diff(&pre)
        );
        trial.tx_discard();
        let discarded = trial.print();
        assert_eq!(discarded, pre, "{what}: discard_tx did not restore the tx start");
        assert_same_cache(&what, "the discarded tx", &discarded, &pre);
        continue_like_reference(
            &mut trial, caller, input, gas, &what, &ref_out, &ref_logs, &ref_print,
        );
    }
    crate::call::PERP_WRITE_THEN_REVERT_COUNT.store(backstop_before.0, Relaxed);
    crate::call::LAST_WRITE_THEN_REVERT_SELECTOR.store(backstop_before.1, Relaxed);
    crate::sweep_skip::restore(&skips_before);
}

/// The EXACT oracle of an absorbed skip (T4): `base` replayed with the same item skipped at its
/// start (`fault::force_skip(rec)`, charging the same steps) must give exactly the trial's output,
/// logs, state and cache. The faulted item's partial writes and logs were therefore rolled back
/// exactly, the sweep's locals restored and charged (the ADL budget, the deferral, the step budget
/// through `spent`), and every LATER item ran identically. Then, explicitly: the trial emitted
/// exactly one `SweepItemSkipped` for the item, and a liquidation skip quarantined its candidate.
#[allow(clippy::too_many_arguments)]
fn assert_skip_exact<H: SweepHost>(
    what: &str,
    base: &H,
    caller: Address,
    input: &[u8],
    gas: u64,
    trial_out: &Result<PerpOutput, PerpError>,
    trial_logs: &[Log],
    trial_print: &Print,
    rec: &fault::SkipRecord,
) {
    use alloy_sol_types::SolEvent;
    use crate::sweep_skip::SkipKind;

    let mut reference = base.cloned();
    let (out, logs, print, log) = {
        let _forced = fault::force_skip(rec);
        let (out, logs, print) = tx(&mut reference, caller, input, gas);
        assert!(fault::forced_skip_consumed(), "{what}: the forced skip never reached {rec:?}");
        (out, logs, print, fault::take_skip_log())
    };
    assert_eq!(
        log.iter().map(|r| r.outcome()).collect::<Vec<_>>(),
        vec![rec.outcome()],
        "{what}: the forced-skip reference skipped something else"
    );
    assert_eq!(&out, trial_out, "{what}: the skip's output is not the forced-skip reference's");
    assert_eq!(logs, trial_logs, "{what}: the skip's logs are not the forced-skip reference's");
    assert_eq!(
        &print,
        trial_print,
        "{what}: the skip's state is not the forced-skip reference's: keys {:?}",
        print.delta_diff(trial_print)
    );
    assert_same_cache(what, "the skip (against its forced-skip reference)", trial_print, &print);

    // Exactly one skip event, the step's or the item's.
    if matches!(rec.kind, SkipKind::PriceStep | SkipKind::StopsStep | SkipKind::LiquidationsStep) {
        let rows: Vec<_> = trial_logs
            .iter()
            .filter_map(|l| IPerpDex::IndexPriceStepSkipped::decode_log_data(&l.data).ok())
            .filter(|e| e.reason == fault::FAULT_REASON)
            .map(|e| (e.marketId, e.stage))
            .collect();
        assert_eq!(rows, [(rec.market_id, rec.kind.stage())], "{what}: the step's row");
        assert!(!rec.quarantined, "{what}: a step quarantines nobody");
        return;
    }
    let events: Vec<_> = trial_logs
        .iter()
        .filter_map(|l| IPerpDex::SweepItemSkipped::decode_log_data(&l.data).ok())
        .collect();
    assert_eq!(events.len(), 1, "{what}: {} SweepItemSkipped rows", events.len());
    let ev = &events[0];
    assert_eq!(
        (ev.user, ev.marketId, ev.itemId.0, ev.kind, ev.quarantined, ev.reason.as_str()),
        (rec.user, rec.market_id, rec.item_id, rec.kind as u8, rec.quarantined, fault::FAULT_REASON),
        "{what}: the skip event"
    );

    // A liquidation candidate's skip quarantined it: the faulted attempt ran inside its checkpoint.
    match rec.kind {
        SkipKind::IsolatedLiquidation | SkipKind::CrossLiquidation => {
            assert!(rec.quarantined, "{what}: an apply-stage liquidation skip must quarantine");
            let quarantined = |h: &H| {
                let mut h = h.cloned();
                if rec.kind == SkipKind::CrossLiquidation {
                    crate::storage::load_account_ref(&mut h, rec.user).unwrap().liq_quarantined()
                } else {
                    crate::storage::load_position_ref(&mut h, rec.user, rec.market_id)
                        .unwrap()
                        .liq_quarantined
                }
            };
            assert!(!quarantined(base), "{what}: the candidate was quarantined already");
            assert!(quarantined(&reference), "{what}: the skip did not quarantine {rec:?}");
        }
        SkipKind::TriggerFire => {
            assert!(!rec.quarantined, "{what}: only a liquidation candidate is quarantined");
            // The order-lifecycle terminal IMMEDIATELY precedes the skip row: the fire spent its
            // trigger with `TriggerFaulted` (12).
            let at = trial_logs
                .iter()
                .position(|l| IPerpDex::SweepItemSkipped::decode_log_data(&l.data).is_ok())
                .unwrap();
            let cancel = at
                .checked_sub(1)
                .and_then(|i| IPerpDex::AlgoOrderCancelled::decode_log_data(&trial_logs[i].data).ok())
                .unwrap_or_else(|| panic!("{what}: no AlgoOrderCancelled right before the skip row"));
            assert_eq!(
                (cancel.user, cancel.marketId, cancel.algoId.0, cancel.reason),
                (
                    rec.user,
                    rec.market_id,
                    rec.item_id,
                    crate::types::CancelReason::TriggerFaulted as u8
                ),
                "{what}: the faulted fire's cancel"
            );
            let mut h = reference.cloned();
            assert!(
                crate::storage::load_order(&mut h, &rec.item_id).unwrap().is_none(),
                "{what}: the faulted fire's trigger is not spent"
            );
        }
        SkipKind::BandExpiry => {
            assert!(!rec.quarantined, "{what}: only a liquidation candidate is quarantined");
            // The order STAYS resting through the skip: no expiry of it, and its record survives.
            // A LATER step of the same call may still cancel it for a reason of its own — an ADL
            // or liquidation cancel-all of its owner (reasons 8 / 3), after the skip row — which
            // is not the skipped expiry; then the record is gone for that reason.
            let at = trial_logs
                .iter()
                .position(|l| IPerpDex::SweepItemSkipped::decode_log_data(&l.data).is_ok())
                .unwrap();
            let cancels: Vec<(usize, u8)> = trial_logs
                .iter()
                .enumerate()
                .filter_map(|(i, l)| {
                    IPerpDex::OrderCancelled::decode_log_data(&l.data)
                        .ok()
                        .filter(|c| c.orderId.0 == rec.item_id)
                        .map(|c| (i, c.reason))
                })
                .collect();
            for &(i, reason) in &cancels {
                assert!(
                    i > at && reason != crate::types::CancelReason::PriceBandExpiry as u8,
                    "{what}: the skipped expiry cancelled its order (log {i}, reason {reason})"
                );
            }
            if cancels.is_empty() {
                let mut h = reference.cloned();
                assert!(
                    crate::storage::load_order(&mut h, &rec.item_id).unwrap().is_some(),
                    "{what}: the skipped order no longer rests"
                );
            }
        }
        SkipKind::PriceStep | SkipKind::StopsStep | SkipKind::LiquidationsStep => {
            unreachable!("returned above")
        }
    }
}

/// The transaction continues identically: the same call, un-armed, on the rolled-back trial gives
/// exactly the reference's output, logs and state.
#[allow(clippy::too_many_arguments)]
fn continue_like_reference<H: SweepHost>(
    trial: &mut H,
    caller: Address,
    input: &[u8],
    gas: u64,
    what: &str,
    ref_out: &Result<PerpOutput, PerpError>,
    ref_logs: &[Log],
    ref_print: &Print,
) {
    let (out, logs, print) = tx(trial, caller, input, gas);
    assert_eq!(&out, ref_out, "{what}: the continuation's output differs");
    assert_eq!(logs, ref_logs, "{what}: the continuation's logs differ");
    assert_eq!(
        &print,
        ref_print,
        "{what}: the continuation's state differs: keys {:?}",
        print.delta_diff(ref_print)
    );
    assert_same_cache(what, "the continuation", &print, ref_print);
}

/// `got`'s typed-store cache agrees with `want`'s wherever both hold an entry
/// ([`Print::cache_off`]).
fn assert_same_cache(what: &str, whose: &str, got: &Print, want: &Print) {
    let off = got.cache_off(want);
    assert!(off.is_empty(), "{what}: {whose} left the typed store's cache off at keys {off:?}");
}

// ── The sweeps ───────────────────────────────────────────────────────────────────────────────

fn report(name: &str, s: &Stats) {
    println!("fault sweep {name}: {s:?}");
}

/// Coverage every sweep must reach: calls swept, faults injected, both kinds landing — and the
/// two symmetries (T4), since a `Reject` and a `Fatal` trial trip at the same hooked writes: every
/// hooked write inside a batch's items that a `Fatal` trial hit, a `Reject` trial hit too, and it
/// reverted the whole call; and every one inside a system-loop item that a `Fatal` trial hit, a
/// `Reject` trial hit too, and it was absorbed as that item's exact skip.
fn assert_covered(name: &str, s: &Stats) {
    assert!(s.swept > 0 && s.trips > 0, "{name}: nothing was swept: {s:?}");
    assert!(s.rejects > 0 && s.fatals > 0, "{name}: a fault kind never landed: {s:?}");
    assert_eq!(
        s.reject_mid_batch, s.fatal_mid_batch,
        "{name}: an in-batch Reject did not revert the whole call: {s:?}"
    );
    assert_eq!(
        (s.absorbed.liquidation_skip, s.absorbed.fire_skip, s.absorbed.expiry_skip),
        (s.fatal_in_item.liquidation, s.fatal_in_item.fire, s.fatal_in_item.expiry),
        "{name}: an in-item Reject was not absorbed as that item's skip: {s:?}"
    );
    assert_eq!(
        s.absorbed.step_skip, s.fatal_in_item.step,
        "{name}: an in-step Reject was not absorbed as that step's skip: {s:?}"
    );
}

/// The isolated golden scenario, every call swept; it still ends at its pinned commitment and
/// business snapshot.
#[test]
fn isolated_golden() {
    let sweeping = Sweeping::start(1);
    crate::trading::tests::golden::run_and_assert_pins();
    let s = sweeping.finish();
    report("isolated golden", &s);
    assert_covered("isolated golden", &s);
    assert_eq!(s.swept, s.calls, "every call is swept");
    assert!(s.kept_burn > 0, "no signed call kept its burn through a rollback: {s:?}");
    // Every hooked write inside a liquidation candidate's attempt is now an exact skip (T4). Until
    // T4 each such trial PANICKED the sweep: 94 panics here, one per kind at each of 47 writes —
    // the hooked-write positions did not move, so the skips are exactly half of them. The freeze
    // round's open interest (D3) adds 2: `save_position`'s `mhot` write at each save that moves a
    // long inside ALICE's attempt — her long on the book leg and again on the ADL residual (BOB,
    // the counterparty of both, only covers part of his short: no long moves). Phase 11 trades
    // nothing. v44 V5a takes 5 (spec Q38): the cancel-all of BOB, ALICE's ADL counterparty, finds
    // no order of his (he holds none at the fill), so it no longer writes his two empty entry
    // lists, the two unchanged bests and his zero aggregates.
    assert_eq!(s.absorbed.liquidation_skip, 44, "{s:?}");
    assert!(s.adl_restores > 0, "no skip exercised the ADL-budget restore: {s:?}");
}

/// The cross golden scenario, every call swept; it still ends at its pins.
#[test]
fn cross_golden() {
    let sweeping = Sweeping::start(1);
    super::cross_golden::run_and_assert_pins();
    let s = sweeping.finish();
    report("cross golden", &s);
    assert_covered("cross golden", &s);
    assert_eq!(s.swept, s.calls, "every call is swept");
    // T4: 124 liquidation-sweep panics before, one per kind at each of 62 hooked writes inside a
    // candidate's attempt (see `isolated_golden`); a cross episode charges the steps it had spent.
    // The freeze round adds 5. Open interest (D3), 3 `mhot` writes: ALICE's M1 long (10 → 6) and
    // MAKER's new M1 long (0 → 4) in her episode, BOB's isolated M3 long ADL-ed away (10 → 0) in
    // DAVE's (DAVE's short moves no long). The market's default rates (D1) with the separate
    // recipient (D5), 2: MAKER now pays the market's maker fee on his fill in ALICE's episode, so
    // the match writes the market's fee total and credits the recipient's account. v44 V5a takes 9
    // (spec Q38): ALICE's episode cancels only bids on M1 and on M2, so neither cancel-all writes
    // her empty sell list or the unchanged best ask (2 + 2), and the cancel-all of BOB, the ADL
    // counterparty on M3 in DAVE's episode, finds no order of his and writes nothing (his two
    // lists, the two bests and his aggregates: 5).
    assert_eq!(s.absorbed.liquidation_skip, 58, "{s:?}");
    assert!(s.max_skip_spent >= 2, "no faulted episode had spent steps: {s:?}");
}

/// Runs a fixture exporter un-swept, then swept at `stride`: the swept run must build the
/// byte-identical fixture (the real calls ran un-armed on the real host).
fn fixture(name: &str, export: fn(), stride: u64) -> Stats {
    use super::fixture_export::take_last_json;
    export();
    let plain = take_last_json().expect("the exporter emitted its fixture");
    let sweeping = Sweeping::start(stride);
    export();
    let s = sweeping.finish();
    let swept = take_last_json().expect("the exporter emitted its fixture");
    assert!(plain == swept, "{name}: the swept run built a different fixture");
    report(&format!("fixture {name} (stride {stride})"), &s);
    assert_covered(name, &s);
    s
}

use super::fixture_export as fx;

/// The fixture scenarios at their default stride: the two golden replays every call, the others
/// every `PERP_FAULT_SWEEP_STRIDE`-th (default 7).
mod fixtures {
    use super::*;

    #[test]
    fn isolated_golden() {
        let s = fixture("isolated_golden", fx::fixture_export_isolated_golden, 1);
        assert!(s.kept_burn > 0, "{s:?}");
    }
    #[test]
    fn cross_golden() {
        fixture("cross_golden", fx::fixture_export_cross_golden, 1);
    }
    #[test]
    fn mixed_random() {
        fixture("mixed_random", fx::fixture_export_mixed_random, fixture_stride());
    }
    #[test]
    fn isolated_random() {
        fixture("isolated_random", fx::fixture_export_isolated_random, fixture_stride());
    }
    #[test]
    fn isolated_random_m2() {
        fixture("isolated_random_m2", fx::fixture_export_isolated_random_m2, fixture_stride());
    }
    #[test]
    fn cross_scenes() {
        fixture("cross_scenes", fx::fixture_export_cross_scenes, fixture_stride());
    }
    #[test]
    fn cross_episodes() {
        fixture("cross_episodes", fx::fixture_export_cross_episodes, fixture_stride());
    }
    #[test]
    fn cross_adl_window() {
        fixture("cross_adl_window", fx::fixture_export_cross_adl_window, fixture_stride());
    }
    /// The v44 scenes: the stride plus their KEY calls — the cancel-alls, the market drains, the
    /// crash ticks and the deferred-work drains — so the trigger budget's fires and liquidations
    /// are faulted (and absorbed as skips) on every run.
    #[test]
    fn cancel_all() {
        let s = fixture("cancel_all", fx::fixture_export_cancel_all, fixture_stride());
        assert_eq!(s.key_calls, fx::V44_KEY_CALLS.0, "{s:?}");
        assert!(s.kept_burn > 0, "no signed call kept its burn through a rollback: {s:?}");
    }
    #[test]
    fn market_cancel() {
        let s = fixture("market_cancel", fx::fixture_export_market_cancel, fixture_stride());
        assert_eq!(s.key_calls, fx::V44_KEY_CALLS.1, "{s:?}");
    }
    #[test]
    fn trigger_budget() {
        let s = fixture("trigger_budget", fx::fixture_export_trigger_budget, fixture_stride());
        assert_eq!(s.key_calls, fx::V44_KEY_CALLS.2, "{s:?}");
        assert!(s.absorbed.liquidation_skip > 0 && s.absorbed.fire_skip > 0, "{s:?}");
    }
    /// The v45 scene: the stride plus its KEY calls, every flip it settles or cancels.
    #[test]
    fn flip_fee() {
        let s = fixture("flip_fee", fx::fixture_export_flip_fee, fixture_stride());
        assert_eq!(s.key_calls, fx::V45_KEY_CALLS, "{s:?}");
    }
    /// The v46 round scene: the stride plus its KEY calls — the modifies (direct and signed), the
    /// signed add and revoke, the scoped key's accepted order, the close on a stale market and
    /// the two pushes of the cross episode that skips a stale leg. (`rearm` is not swept: its
    /// vehicle is an engine fault on purpose, as `engine_faults`'.)
    #[test]
    fn v46_round() {
        let s = fixture("v46_round", fx::fixture_export_v46_round, fixture_stride());
        assert_eq!(s.key_calls, fx::V46_KEY_CALLS, "{s:?}");
        assert!(s.kept_burn > 0, "no signed call kept its burn through a rollback: {s:?}");
        assert!(s.absorbed.liquidation_skip > 0, "{s:?}");
    }
    /// The v47 scenes: the stride plus their KEY calls. Here every kind of accepted `modifyOrder`,
    /// direct, signed and through `asSubAccount`, and the fire of the limit stop.
    #[test]
    fn modify_order() {
        let s = fixture("modify_order", fx::fixture_export_modify_order, fixture_stride());
        assert_eq!(s.key_calls, fx::V47_MODIFY_ORDER_KEY_CALLS, "{s:?}");
        assert!(s.kept_burn > 0, "no signed call kept its burn through a rollback: {s:?}");
        assert!(s.absorbed.fire_skip > 0, "{s:?}");
    }
    /// The matches that end a position and its conditionals, one of them inside a trigger's fire,
    /// the fire that re-arms a trailing stop, and two liquidations in the last push.
    #[test]
    fn position_end() {
        let s = fixture("position_end", fx::fixture_export_position_end, fixture_stride());
        assert_eq!(s.key_calls, fx::V47_POSITION_END_KEY_CALLS, "{s:?}");
        assert!(s.absorbed.liquidation_skip > 0 && s.absorbed.fire_skip > 0, "{s:?}");
    }
    /// Two matches that end several positions and their conditionals, and the calls that end the
    /// three that the first one did not reach.
    #[test]
    fn position_end_budget() {
        let export = fx::fixture_export_position_end_budget;
        let s = fixture("position_end_budget", export, fixture_stride());
        assert_eq!(s.key_calls, fx::V47_POSITION_END_BUDGET_KEY_CALLS, "{s:?}");
    }
    /// Every way an entry's TP/SL end: in its owner's call, in a taker's, in a cancel-all, in the
    /// clearing of a market and in a liquidation; and three flips.
    #[test]
    fn attached_tpsl() {
        let s = fixture("attached_tpsl", fx::fixture_export_attached_tpsl, fixture_stride());
        assert_eq!(s.key_calls, fx::V47_ATTACHED_TPSL_KEY_CALLS, "{s:?}");
        assert!(s.kept_burn > 0, "no signed call kept its burn through a rollback: {s:?}");
        assert!(s.absorbed.liquidation_skip > 0, "{s:?}");
    }
    /// The matches and cancels that count what an entry opened, and create legs for it.
    #[test]
    fn attached_quantity() {
        let export = fx::fixture_export_attached_quantity;
        let s = fixture("attached_quantity", export, fixture_stride());
        assert_eq!(s.key_calls, fx::V47_ATTACHED_QUANTITY_KEY_CALLS, "{s:?}");
    }
    /// The fires of the legs, with the other leg cut or cancelled in the fire's own checkpoint.
    #[test]
    fn attached_legs() {
        let s = fixture("attached_legs", fx::fixture_export_attached_legs, fixture_stride());
        assert_eq!(s.key_calls, fx::V47_ATTACHED_LEGS_KEY_CALLS, "{s:?}");
        assert!(s.absorbed.fire_skip > 0, "{s:?}");
    }
    /// The rounds of `updateIndexPrices`: a write that fails outside an item skips the step of its
    /// market, in every stage.
    #[test]
    fn batch_push() {
        let s = fixture("batch_push", fx::fixture_export_batch_push, fixture_stride());
        assert_eq!(s.key_calls, fx::V47_BATCH_PUSH_KEY_CALLS, "{s:?}");
        assert!(s.absorbed.liquidation_skip > 0 && s.absorbed.fire_skip > 0, "{s:?}");
        assert!(s.absorbed.step_skip.iter().all(|&n| n > 0), "{s:?}");
    }
    /// The stride, plus the scenario's KEY calls whatever the stride (amendment T3): the
    /// liquidation and trigger-fire ticks of same-second blocks, and the first signed call that
    /// collects the seen log's burst — so its sticky GC deletes, the liquidation skips and the fire
    /// skips are faulted on every run, not only in release CI's full sweep.
    #[test]
    fn same_second() {
        let s = fixture("same_second", fx::fixture_export_same_second, fixture_stride());
        assert_eq!(s.key_calls, fx::SAME_SECOND_KEY_CALLS, "{s:?}");
        assert!(s.kept_burn > 0, "no signed call kept its burn through a rollback: {s:?}");
        assert!(s.absorbed.signed_gc > 0, "no fault landed in the seen-log GC: {s:?}");
        assert!(s.absorbed.liquidation_skip > 0 && s.absorbed.fire_skip > 0, "{s:?}");
    }
}

/// The strided fixture scenarios with EVERY call swept — release CI, with their read twins in
/// `reads::full` (`PERP_FAULT_SWEEP_FULL=1 cargo test --release -p perp-engine --lib --features
/// fault-inject -- --ignored fault_sweep::full fault_sweep::reads::full`; locally `fault_sweep --
/// --include-ignored` runs every sweep). Without `PERP_FAULT_SWEEP_FULL=1` they return at once.
mod full {
    use super::*;

    fn full(name: &str, export: fn()) {
        if !full_mode() {
            eprintln!("fault sweep full {name}: skipped (set PERP_FAULT_SWEEP_FULL=1)");
            return;
        }
        let s = fixture(name, export, 1);
        assert_eq!(s.swept, s.calls, "{name}: every call is swept");
    }

    #[test]
    #[ignore = "full fault sweep: PERP_FAULT_SWEEP_FULL=1, release"]
    fn mixed_random() {
        full("mixed_random", fx::fixture_export_mixed_random);
    }
    #[test]
    #[ignore = "full fault sweep: PERP_FAULT_SWEEP_FULL=1, release"]
    fn isolated_random() {
        full("isolated_random", fx::fixture_export_isolated_random);
    }
    #[test]
    #[ignore = "full fault sweep: PERP_FAULT_SWEEP_FULL=1, release"]
    fn isolated_random_m2() {
        full("isolated_random_m2", fx::fixture_export_isolated_random_m2);
    }
    #[test]
    #[ignore = "full fault sweep: PERP_FAULT_SWEEP_FULL=1, release"]
    fn cross_scenes() {
        full("cross_scenes", fx::fixture_export_cross_scenes);
    }
    #[test]
    #[ignore = "full fault sweep: PERP_FAULT_SWEEP_FULL=1, release"]
    fn cross_episodes() {
        full("cross_episodes", fx::fixture_export_cross_episodes);
    }
    #[test]
    #[ignore = "full fault sweep: PERP_FAULT_SWEEP_FULL=1, release"]
    fn cross_adl_window() {
        full("cross_adl_window", fx::fixture_export_cross_adl_window);
    }
    #[test]
    #[ignore = "full fault sweep: PERP_FAULT_SWEEP_FULL=1, release"]
    fn cancel_all() {
        full("cancel_all", fx::fixture_export_cancel_all);
    }
    #[test]
    #[ignore = "full fault sweep: PERP_FAULT_SWEEP_FULL=1, release"]
    fn market_cancel() {
        full("market_cancel", fx::fixture_export_market_cancel);
    }
    #[test]
    #[ignore = "full fault sweep: PERP_FAULT_SWEEP_FULL=1, release"]
    fn trigger_budget() {
        full("trigger_budget", fx::fixture_export_trigger_budget);
    }
    #[test]
    #[ignore = "full fault sweep: PERP_FAULT_SWEEP_FULL=1, release"]
    fn flip_fee() {
        full("flip_fee", fx::fixture_export_flip_fee);
    }
    #[test]
    #[ignore = "full fault sweep: PERP_FAULT_SWEEP_FULL=1, release"]
    fn v46_round() {
        full("v46_round", fx::fixture_export_v46_round);
    }
    #[test]
    #[ignore = "full fault sweep: PERP_FAULT_SWEEP_FULL=1, release"]
    fn modify_order() {
        full("modify_order", fx::fixture_export_modify_order);
    }
    #[test]
    #[ignore = "full fault sweep: PERP_FAULT_SWEEP_FULL=1, release"]
    fn position_end() {
        full("position_end", fx::fixture_export_position_end);
    }
    #[test]
    #[ignore = "full fault sweep: PERP_FAULT_SWEEP_FULL=1, release"]
    fn position_end_budget() {
        full("position_end_budget", fx::fixture_export_position_end_budget);
    }
    #[test]
    #[ignore = "full fault sweep: PERP_FAULT_SWEEP_FULL=1, release"]
    fn attached_tpsl() {
        full("attached_tpsl", fx::fixture_export_attached_tpsl);
    }
    #[test]
    #[ignore = "full fault sweep: PERP_FAULT_SWEEP_FULL=1, release"]
    fn attached_quantity() {
        full("attached_quantity", fx::fixture_export_attached_quantity);
    }
    #[test]
    #[ignore = "full fault sweep: PERP_FAULT_SWEEP_FULL=1, release"]
    fn attached_legs() {
        full("attached_legs", fx::fixture_export_attached_legs);
    }
    #[test]
    #[ignore = "full fault sweep: PERP_FAULT_SWEEP_FULL=1, release"]
    fn batch_push() {
        full("batch_push", fx::fixture_export_batch_push);
    }
    /// Every call of the same-second scenario: the seen log's sticky GC deletes, the liquidation
    /// and trigger sweeps of same-second blocks, all absorbed.
    #[test]
    #[ignore = "full fault sweep: PERP_FAULT_SWEEP_FULL=1, release"]
    fn same_second() {
        if !full_mode() {
            eprintln!("fault sweep full same_second: skipped (set PERP_FAULT_SWEEP_FULL=1)");
            return;
        }
        let s = fixture("same_second", fx::fixture_export_same_second, 1);
        assert_eq!(s.swept, s.calls, "same_second: every call is swept");
        assert!(s.absorbed.signed_gc > 0, "no fault landed in the seen-log GC: {s:?}");
        assert!(s.absorbed.liquidation_skip > 0 && s.absorbed.fire_skip > 0, "{s:?}");
    }
}

// ── The READ failpoint (amendment A10) ───────────────────────────────────────────────────────

/// Every host read of the pinned scenarios' calls fails in turn (`fault::arm_read`): each must be
/// `Err(Fatal)`, never a revert, a skip, a `Rejected` batch tag or a `TriggerRejected` (T4 P0:
/// a node-local storage error must never become a deterministic-looking outcome on one node).
/// The goldens every call, the fixture scenarios every `PERP_FAULT_SWEEP_STRIDE`-th (plus their key
/// calls), and the standalone scenarios — the remaining signed selectors, the seen log's shapes,
/// the index-mode selectors (the only reader of the EWMA basis) and the market-interval selectors
/// (`updateMarket`'s funding-clock writes) — every call; the real calls run un-armed, so each
/// scenario still ends at its pins.
mod reads {
    use super::*;

    fn assert_read_covered(name: &str, s: &Stats) {
        assert!(s.swept > 0 && s.read_trips > 0, "{name}: no read was failed: {s:?}");
        assert_eq!((s.trips, s.rejects, s.fatals), (0, 0, 0), "{name}: a write trial ran: {s:?}");
    }

    fn fixture_reads(name: &str, export: fn(), stride: u64) -> Stats {
        use super::super::fixture_export::take_last_json;
        export();
        let plain = take_last_json().expect("the exporter emitted its fixture");
        let sweeping = Sweeping::start_reads(stride);
        export();
        let s = sweeping.finish();
        let swept = take_last_json().expect("the exporter emitted its fixture");
        assert!(plain == swept, "{name}: the read-swept run built a different fixture");
        report(&format!("reads {name} (stride {stride})"), &s);
        assert_read_covered(name, &s);
        s
    }

    #[test]
    fn isolated_golden() {
        let sweeping = Sweeping::start_reads(1);
        crate::trading::tests::golden::run_and_assert_pins();
        let s = sweeping.finish();
        report("reads isolated golden", &s);
        assert_read_covered("isolated golden", &s);
        assert_eq!(s.swept, s.calls, "every call is swept");
    }

    #[test]
    fn cross_golden() {
        let sweeping = Sweeping::start_reads(1);
        super::super::cross_golden::run_and_assert_pins();
        let s = sweeping.finish();
        report("reads cross golden", &s);
        assert_read_covered("cross golden", &s);
        assert_eq!(s.swept, s.calls, "every call is swept");
    }

    #[test]
    fn fixtures_isolated_golden() {
        fixture_reads("isolated_golden", fx::fixture_export_isolated_golden, 1);
    }
    #[test]
    fn fixtures_cross_golden() {
        fixture_reads("cross_golden", fx::fixture_export_cross_golden, 1);
    }
    #[test]
    fn fixtures_mixed_random() {
        fixture_reads("mixed_random", fx::fixture_export_mixed_random, fixture_stride());
    }
    #[test]
    fn fixtures_isolated_random() {
        fixture_reads("isolated_random", fx::fixture_export_isolated_random, fixture_stride());
    }
    #[test]
    fn fixtures_isolated_random_m2() {
        fixture_reads(
            "isolated_random_m2",
            fx::fixture_export_isolated_random_m2,
            fixture_stride(),
        );
    }
    #[test]
    fn fixtures_cross_scenes() {
        fixture_reads("cross_scenes", fx::fixture_export_cross_scenes, fixture_stride());
    }
    #[test]
    fn fixtures_cross_episodes() {
        fixture_reads("cross_episodes", fx::fixture_export_cross_episodes, fixture_stride());
    }
    #[test]
    fn fixtures_cross_adl_window() {
        fixture_reads("cross_adl_window", fx::fixture_export_cross_adl_window, fixture_stride());
    }
    /// The stride plus the scene's key calls, as in `fixtures::cancel_all` and its siblings.
    #[test]
    fn fixtures_cancel_all() {
        let s = fixture_reads("cancel_all", fx::fixture_export_cancel_all, fixture_stride());
        assert_eq!(s.key_calls, fx::V44_KEY_CALLS.0, "{s:?}");
    }
    #[test]
    fn fixtures_market_cancel() {
        let s = fixture_reads("market_cancel", fx::fixture_export_market_cancel, fixture_stride());
        assert_eq!(s.key_calls, fx::V44_KEY_CALLS.1, "{s:?}");
    }
    #[test]
    fn fixtures_trigger_budget() {
        let s =
            fixture_reads("trigger_budget", fx::fixture_export_trigger_budget, fixture_stride());
        assert_eq!(s.key_calls, fx::V44_KEY_CALLS.2, "{s:?}");
    }
    #[test]
    fn fixtures_flip_fee() {
        let s = fixture_reads("flip_fee", fx::fixture_export_flip_fee, fixture_stride());
        assert_eq!(s.key_calls, fx::V45_KEY_CALLS, "{s:?}");
    }
    #[test]
    fn fixtures_v46_round() {
        let s = fixture_reads("v46_round", fx::fixture_export_v46_round, fixture_stride());
        assert_eq!(s.key_calls, fx::V46_KEY_CALLS, "{s:?}");
    }
    #[test]
    fn fixtures_modify_order() {
        let s = fixture_reads("modify_order", fx::fixture_export_modify_order, fixture_stride());
        assert_eq!(s.key_calls, fx::V47_MODIFY_ORDER_KEY_CALLS, "{s:?}");
    }
    #[test]
    fn fixtures_position_end() {
        let s = fixture_reads("position_end", fx::fixture_export_position_end, fixture_stride());
        assert_eq!(s.key_calls, fx::V47_POSITION_END_KEY_CALLS, "{s:?}");
    }
    #[test]
    fn fixtures_position_end_budget() {
        let export = fx::fixture_export_position_end_budget;
        let s = fixture_reads("position_end_budget", export, fixture_stride());
        assert_eq!(s.key_calls, fx::V47_POSITION_END_BUDGET_KEY_CALLS, "{s:?}");
    }
    #[test]
    fn fixtures_attached_tpsl() {
        let s = fixture_reads("attached_tpsl", fx::fixture_export_attached_tpsl, fixture_stride());
        assert_eq!(s.key_calls, fx::V47_ATTACHED_TPSL_KEY_CALLS, "{s:?}");
    }
    #[test]
    fn fixtures_attached_quantity() {
        let export = fx::fixture_export_attached_quantity;
        let s = fixture_reads("attached_quantity", export, fixture_stride());
        assert_eq!(s.key_calls, fx::V47_ATTACHED_QUANTITY_KEY_CALLS, "{s:?}");
    }
    #[test]
    fn fixtures_attached_legs() {
        let s = fixture_reads("attached_legs", fx::fixture_export_attached_legs, fixture_stride());
        assert_eq!(s.key_calls, fx::V47_ATTACHED_LEGS_KEY_CALLS, "{s:?}");
    }
    #[test]
    fn fixtures_batch_push() {
        let s = fixture_reads("batch_push", fx::fixture_export_batch_push, fixture_stride());
        assert_eq!(s.key_calls, fx::V47_BATCH_PUSH_KEY_CALLS, "{s:?}");
    }
    /// The stride plus the scenario's key calls, as in `fixtures::same_second`.
    #[test]
    fn fixtures_same_second() {
        let s = fixture_reads("same_second", fx::fixture_export_same_second, fixture_stride());
        assert_eq!(s.key_calls, fx::SAME_SECOND_KEY_CALLS, "{s:?}");
    }

    /// The seven signed selectors outside the golden scenarios
    /// ([`super::remaining_signed_selectors`]), every read of every call failed in turn.
    #[test]
    fn remaining_signed_selectors() {
        let s = super::remaining_signed_selectors_swept(Sweeping::start_reads(1));
        report("reads remaining signed selectors", &s);
        assert_read_covered("remaining signed selectors", &s);
        assert_eq!((s.calls, s.swept), (7, 7));
    }

    /// The seen log's shapes ([`super::seen_log_shapes`]): its meta and page reads — before the
    /// burn in the mark, after it in the GC — every one failed in turn.
    #[test]
    fn seen_log_shapes() {
        let s = super::seen_log_shapes_swept(Sweeping::start_reads(1));
        report("reads seen log shapes", &s);
        assert_read_covered("seen log shapes", &s);
        assert_eq!((s.calls, s.swept), (5, 5));
    }

    /// `setBasisMode`, `updateIndexPriceFromBook` and the feed's handover on an EWMA-basis market
    /// ([`super::index_mode_selectors`]) — the only scenario that reads the EWMA basis, the index
    /// mode state and the ramp — every read of every call failed in turn.
    #[test]
    fn index_mode_selectors() {
        let s = super::index_mode_selectors_swept(Sweeping::start_reads(1));
        report("reads index mode selectors", &s);
        assert_read_covered("index mode selectors", &s);
        assert_eq!((s.calls, s.swept), (4, 4));
    }

    /// `updateMarket`'s funding-clock reads and writes and the pushes around them
    /// ([`super::market_interval_selectors`]) — the only scenario that changes an interval — every
    /// read of every call failed in turn.
    #[test]
    fn market_interval_selectors() {
        let s = super::market_interval_selectors_swept(Sweeping::start_reads(1));
        report("reads market interval selectors", &s);
        assert_read_covered("market interval selectors", &s);
        assert_eq!((s.calls, s.swept), (9, 9));
    }

    /// The emergency stop's selectors and halted paths ([`super::emergency_stop_selectors`]) —
    /// the global status blob, the guardian, the halted pushes from both selectors with their
    /// forfeits on both bases, and a cross episode past a halted leg — every read of every call
    /// failed in turn.
    #[test]
    fn emergency_stop_selectors() {
        let s = super::emergency_stop_selectors_swept(Sweeping::start_reads(1));
        report("reads emergency stop selectors", &s);
        assert_read_covered("emergency stop selectors", &s);
        assert_eq!((s.calls, s.swept), (13, 13));
    }

    /// The custody-vault selectors ([`super::vault_custody_selectors`]) — `initVault`'s code-kind
    /// read among them — every read of every call failed in turn.
    #[test]
    fn vault_custody_selectors() {
        let s = super::vault_custody_selectors_swept(Sweeping::start_reads(1));
        report("reads vault custody selectors", &s);
        assert_read_covered("vault custody selectors", &s);
        assert_eq!((s.calls, s.swept), (7, 7));
    }

    /// The freeze round's fee selectors ([`super::freeze_fee_selectors`]) — the `Market` and
    /// `frcp` reads, and a match crediting a separate fee recipient — every read of every call
    /// failed in turn.
    #[test]
    fn freeze_fee_selectors() {
        let s = super::freeze_fee_selectors_swept(Sweeping::start_reads(1));
        report("reads freeze fee selectors", &s);
        assert_read_covered("freeze fee selectors", &s);
        assert_eq!((s.calls, s.swept), (FREEZE_FEE_CALLS, FREEZE_FEE_CALLS));
    }

    /// v44 V4's selectors and placement check ([`super::v44_min_notional_selectors`]) — the
    /// `Market` reads of the setter, the getter and every placement — every read of every call
    /// failed in turn.
    #[test]
    fn v44_min_notional_selectors() {
        let s = super::v44_min_notional_selectors_swept(Sweeping::start_reads(1));
        report("reads v44 min notional selectors", &s);
        assert_read_covered("v44 min notional selectors", &s);
        assert_eq!((s.calls, s.swept), (V44_MIN_NOTIONAL_CALLS, V44_MIN_NOTIONAL_CALLS));
    }

    /// v44 V5a's cancel-all selectors ([`super::v44_cancel_all_selectors`]) — the order lists,
    /// levels, records and the replay guard — every read of every call failed in turn.
    #[test]
    fn v44_cancel_all_selectors() {
        let s = super::v44_cancel_all_selectors_swept(Sweeping::start_reads(1));
        report("reads v44 cancel-all selectors", &s);
        assert_read_covered("v44 cancel-all selectors", &s);
        assert_eq!((s.calls, s.swept), (V44_CANCEL_ALL_CALLS, V44_CANCEL_ALL_CALLS));
    }

    /// v47's TP/SL on an entry ([`super::v47_tpsl_selectors`]) — the entry lists behind the caps,
    /// the owners' conditional lists and records a match reads when a position ends, the trigger
    /// levels a leg joins and leaves — every read of every call failed in turn.
    #[test]
    fn v47_tpsl_selectors() {
        let s = super::v47_tpsl_selectors_swept(Sweeping::start_reads(1));
        report("reads v47 TP/SL selectors", &s);
        assert_read_covered("v47 TP/SL selectors", &s);
        assert_eq!((s.calls, s.swept), (V47_TPSL_CALLS, V47_TPSL_CALLS));
    }

    /// v47's `modifyOrder` ([`super::v47_modify_order`]) — the target, its level and its owner's
    /// lists, then every read of its placement, with the order taken out — every read of every call
    /// failed in turn.
    #[test]
    fn v47_modify_order() {
        let s = super::v47_modify_order_swept(Sweeping::start_reads(1));
        report("reads v47 modifyOrder", &s);
        assert_read_covered("v47 modifyOrder", &s);
        assert_eq!((s.calls, s.swept), (V47_MODIFY_ORDER_CALLS, V47_MODIFY_ORDER_CALLS));
    }

    /// The end of a position with every kind of conditional bound to it
    /// ([`super::v47_position_end`]) — the owners' conditional lists and records, the queues, links,
    /// directory, meta and price lists its trailing stops leave — every read of every call failed in
    /// turn.
    #[test]
    fn v47_position_end() {
        let s = super::v47_position_end_swept(Sweeping::start_reads(1));
        report("reads v47 position end", &s);
        assert_read_covered("v47 position end", &s);
        assert_eq!((s.calls, s.swept), (V47_POSITION_END_CALLS, V47_POSITION_END_CALLS));
    }

    /// v44 V5b's market-wide cancel ([`super::v44_market_cancel_selectors`]) — the market and
    /// status reads of its refusals, the book, the trigger index, the trailing meta and the basis
    /// blobs — every read of every call failed in turn.
    #[test]
    fn v44_market_cancel_selectors() {
        let s = super::v44_market_cancel_selectors_swept(Sweeping::start_reads(1));
        report("reads v44 market cancel selectors", &s);
        assert_read_covered("v44 market cancel selectors", &s);
        assert_eq!((s.calls, s.swept), (V44_MARKET_CANCEL_CALLS, V44_MARKET_CANCEL_CALLS));
    }

    /// The freeze round's limit and OI selectors ([`super::freeze_limit_selectors`]) — the `wdlm`
    /// and `pvlt` reads of the limit's check and of a deposit's record, the `mhot` read of the
    /// getter — every read of every call failed in turn.
    #[test]
    fn freeze_limit_selectors() {
        let s = super::freeze_limit_selectors_swept(Sweeping::start_reads(1));
        report("reads freeze limit selectors", &s);
        assert_read_covered("freeze limit selectors", &s);
        assert_eq!((s.calls, s.swept), (FREEZE_LIMIT_CALLS, FREEZE_LIMIT_CALLS));
    }

    /// The vault-change and two-step-admin selectors ([`super::vault_change_selectors`]) — the
    /// proposal's and the execution's code-kind reads, the pause's pending-change read among them —
    /// every read of every call failed in turn.
    #[test]
    fn vault_change_selectors() {
        let s = super::vault_change_selectors_swept(Sweeping::start_reads(1));
        report("reads vault change selectors", &s);
        assert_read_covered("vault change selectors", &s);
        assert_eq!((s.calls, s.swept), (16, 16));
    }

    /// The insurance-fund selectors ([`super::insurance_fund_selectors`]) — the fund, the pending
    /// withdrawal and the admin's account reads — every read of every call failed in turn.
    #[test]
    fn insurance_fund_selectors() {
        let s = super::insurance_fund_selectors_swept(Sweeping::start_reads(1));
        report("reads insurance fund selectors", &s);
        assert_read_covered("insurance fund selectors", &s);
        assert_eq!((s.calls, s.swept), (INSURANCE_FUND_CALLS, INSURANCE_FUND_CALLS));
    }

    /// The strided fixture scenarios with EVERY call read-swept (release CI, under
    /// `PERP_FAULT_SWEEP_FULL=1`, like `full::*`).
    mod full {
        use super::*;

        fn full(name: &str, export: fn()) {
            if !full_mode() {
                eprintln!("read sweep full {name}: skipped (set PERP_FAULT_SWEEP_FULL=1)");
                return;
            }
            let s = fixture_reads(name, export, 1);
            assert_eq!(s.swept, s.calls, "{name}: every call is swept");
        }

        #[test]
        #[ignore = "full read sweep: PERP_FAULT_SWEEP_FULL=1, release"]
        fn mixed_random() {
            full("mixed_random", fx::fixture_export_mixed_random);
        }
        #[test]
        #[ignore = "full read sweep: PERP_FAULT_SWEEP_FULL=1, release"]
        fn isolated_random() {
            full("isolated_random", fx::fixture_export_isolated_random);
        }
        #[test]
        #[ignore = "full read sweep: PERP_FAULT_SWEEP_FULL=1, release"]
        fn isolated_random_m2() {
            full("isolated_random_m2", fx::fixture_export_isolated_random_m2);
        }
        #[test]
        #[ignore = "full read sweep: PERP_FAULT_SWEEP_FULL=1, release"]
        fn cross_scenes() {
            full("cross_scenes", fx::fixture_export_cross_scenes);
        }
        #[test]
        #[ignore = "full read sweep: PERP_FAULT_SWEEP_FULL=1, release"]
        fn cross_episodes() {
            full("cross_episodes", fx::fixture_export_cross_episodes);
        }
        #[test]
        #[ignore = "full read sweep: PERP_FAULT_SWEEP_FULL=1, release"]
        fn cross_adl_window() {
            full("cross_adl_window", fx::fixture_export_cross_adl_window);
        }
        #[test]
        #[ignore = "full read sweep: PERP_FAULT_SWEEP_FULL=1, release"]
        fn cancel_all() {
            full("cancel_all", fx::fixture_export_cancel_all);
        }
        #[test]
        #[ignore = "full read sweep: PERP_FAULT_SWEEP_FULL=1, release"]
        fn market_cancel() {
            full("market_cancel", fx::fixture_export_market_cancel);
        }
        #[test]
        #[ignore = "full read sweep: PERP_FAULT_SWEEP_FULL=1, release"]
        fn trigger_budget() {
            full("trigger_budget", fx::fixture_export_trigger_budget);
        }
        #[test]
        #[ignore = "full read sweep: PERP_FAULT_SWEEP_FULL=1, release"]
        fn flip_fee() {
            full("flip_fee", fx::fixture_export_flip_fee);
        }
        #[test]
        #[ignore = "full read sweep: PERP_FAULT_SWEEP_FULL=1, release"]
        fn v46_round() {
            full("v46_round", fx::fixture_export_v46_round);
        }
        #[test]
        #[ignore = "full read sweep: PERP_FAULT_SWEEP_FULL=1, release"]
        fn modify_order() {
            full("modify_order", fx::fixture_export_modify_order);
        }
        #[test]
        #[ignore = "full read sweep: PERP_FAULT_SWEEP_FULL=1, release"]
        fn position_end() {
            full("position_end", fx::fixture_export_position_end);
        }
        #[test]
        #[ignore = "full read sweep: PERP_FAULT_SWEEP_FULL=1, release"]
        fn position_end_budget() {
            full("position_end_budget", fx::fixture_export_position_end_budget);
        }
        #[test]
        #[ignore = "full read sweep: PERP_FAULT_SWEEP_FULL=1, release"]
        fn attached_tpsl() {
            full("attached_tpsl", fx::fixture_export_attached_tpsl);
        }
        #[test]
        #[ignore = "full read sweep: PERP_FAULT_SWEEP_FULL=1, release"]
        fn attached_quantity() {
            full("attached_quantity", fx::fixture_export_attached_quantity);
        }
        #[test]
        #[ignore = "full read sweep: PERP_FAULT_SWEEP_FULL=1, release"]
        fn attached_legs() {
            full("attached_legs", fx::fixture_export_attached_legs);
        }
        #[test]
        #[ignore = "full read sweep: PERP_FAULT_SWEEP_FULL=1, release"]
        fn batch_push() {
            full("batch_push", fx::fixture_export_batch_push);
        }
        #[test]
        #[ignore = "full read sweep: PERP_FAULT_SWEEP_FULL=1, release"]
        fn same_second() {
            full("same_second", fx::fixture_export_same_second);
        }
    }
}

// ── The signed selectors outside the golden scenarios ───────────────────────────────────────

/// `batchPlaceOrdersSigned`, `batchCancelOrdersSigned`, `setMarginTypeSigned`,
/// `transferToPerpSigned` / `transferFromPerpSigned`, `placeAlgoOrderSigned` and
/// `cancelAlgoOrderSigned` — the seven signed selectors the golden scenarios do not send — each
/// swept in full on the standalone host, every call. (The `same_second` fixture sends all ten, but
/// its default sweep is strided; this stays their every-call write and read sweep.) The clock jumps
/// six seen buckets between two blocks, so the next signed call's best-effort GC has a seen-log
/// page to collect and faults land inside it too. (The log's other shapes — partial pages, two-page
/// GCs, readiness caching, full-page rolls — are swept by [`seen_log_shapes`], and a long drain by
/// `same_second`.)
#[test]
fn remaining_signed_selectors() {
    let s = remaining_signed_selectors_swept(Sweeping::start(1));
    report("remaining signed selectors", &s);
    assert_covered("remaining signed selectors", &s);
    assert_eq!((s.calls, s.swept), (7, 7));
    // Every one of the seven burned its signature before it could fail.
    assert!(s.kept_burn >= 7, "{s:?}");
    assert!(s.absorbed.signed_gc > 0, "no fault landed in the seen-log GC: {s:?}");
    assert!(s.fatal_mid_batch > 0, "no Fatal landed inside a signed batch: {s:?}");
    assert!(s.reject_mid_batch > 0, "no Reject reverted a signed batch whole: {s:?}");
}

/// The scenario of [`remaining_signed_selectors`] under `sweeping` (the write or the READ
/// failpoint); returns its totals. The real calls run un-armed and must all succeed.
fn remaining_signed_selectors_swept(sweeping: Sweeping) -> Stats {
    use super::undo_backstop::{item, world, ALICE, BOB, GAS, MARKET_ID, PRICE};
    use crate::account::signing::{put, write_signed_header};
    use crate::storage;
    use ed25519_dalek::{Signer, SigningKey};
    use primitives::{keccak256, FixedBytes};
    use IPerpDex::*;

    const RECV: u64 = 60;
    let sk = SigningKey::from_bytes(&[0x5a; 32]);
    let mut h = world();
    storage::save_api_key(
        &mut h,
        ALICE,
        0,
        crate::types::ApiKey::legacy(sk.verifying_key().to_bytes(), 0),
    )
    .unwrap();
    storage::save_mark_price(&mut h, MARKET_ID, PRICE).unwrap();
    h.end_block();
    let chain = h.chain_id;

    let _tripwire = crate::trading::tests::lock_tripwire_counter();
    // One transaction: swept on copies, then run for real (a relayer, not the signer, sends it).
    let send = |h: &mut InMemoryHost, input: &[u8]| -> PerpOutput {
        maybe_sweep(h, BOB, input, GAS);
        let out = run_perp_dex_call(input, GAS, BOB, U256::ZERO, false, h)
            .unwrap_or_else(|e| panic!("hard failure {e:?}"));
        assert!(!out.reverted, "reverted: {}", revert_reason(&out));
        h.commit_tx();
        out
    };
    let transfer = |prefix: &[u8], amount: u64, ts: u64| -> Vec<u8> {
        let mut msg = vec![0u8; prefix.len() + 8 + 20 + 8 + 8 + 8 + 1];
        let mut c = write_signed_header(&mut msg, prefix, chain);
        c = put(&mut msg, c, ALICE.as_slice());
        c = put(&mut msg, c, &amount.to_be_bytes());
        c = put(&mut msg, c, &ts.to_be_bytes());
        c = put(&mut msg, c, &RECV.to_be_bytes());
        c = put(&mut msg, c, &[0]);
        assert_eq!(c, msg.len());
        sk.sign(&msg).to_bytes().to_vec()
    };

    // Block 1: the two transfers.
    let t0 = h.now;
    let sig = transfer(b"perpdex_v1_xfer_to", 1_000, t0);
    send(
        &mut h,
        &transferToPerpSignedCall {
            account: ALICE,
            amount: 1_000,
            timestamp: t0,
            recvWindow: RECV,
            keyId: 0,
            signature: sig.into(),
        }
        .abi_encode(),
    );
    let sig = transfer(b"perpdex_v1_xfer_from", 500, t0);
    send(
        &mut h,
        &transferFromPerpSignedCall {
            account: ALICE,
            amount: 500,
            timestamp: t0,
            recvWindow: RECV,
            keyId: 0,
            signature: sig.into(),
        }
        .abi_encode(),
    );
    // Six seen buckets later: block 1's seen-log page is the one the next signed call's GC drops.
    h.end_block();
    h.now = t0 + crate::storage::SEEN_RETENTION_BUCKETS * crate::storage::SEEN_BUCKET_WIDTH_SECS;
    let t1 = h.now;
    // v46 C: the mark re-stamped at the new clock (the orders below would meet a stale price).
    storage::save_mark_price(&mut h, MARKET_ID, PRICE).unwrap();

    // setMarginTypeSigned: ALICE goes ISOLATED on the market (flat, no orders there yet).
    let mut msg = [0u8; 75];
    let mut c = write_signed_header(&mut msg, b"perpdex_v1_margintype", chain);
    c = put(&mut msg, c, ALICE.as_slice());
    c = put(&mut msg, c, &MARKET_ID.to_be_bytes());
    c = put(&mut msg, c, &[1]);
    c = put(&mut msg, c, &t1.to_be_bytes());
    c = put(&mut msg, c, &RECV.to_be_bytes());
    c = put(&mut msg, c, &[0]);
    assert_eq!(c, msg.len());
    send(
        &mut h,
        &setMarginTypeSignedCall {
            account: ALICE,
            marketId: MARKET_ID,
            marginType: 1,
            timestamp: t1,
            recvWindow: RECV,
            keyId: 0,
            signature: sk.sign(&msg).to_bytes().to_vec().into(),
        }
        .abi_encode(),
    );

    // batchPlaceOrdersSigned: one item crosses BOB's ask, one rests.
    let items = vec![item(0, PRICE, 1), item(0, PRICE - 200, 1)];
    let msg = crate::trading::batch_place_message(chain, ALICE, 0, t1, RECV, &items);
    let sig = sk.sign(&msg).to_bytes();
    send(
        &mut h,
        &batchPlaceOrdersSignedCall {
            account: ALICE,
            keyId: 0,
            timestamp: t1,
            recvWindow: RECV,
            orders: items,
            signature: sig.to_vec().into(),
        }
        .abi_encode(),
    );
    let resting = {
        let mut buf = [0u8; 68];
        buf[..64].copy_from_slice(&sig);
        buf[64..].copy_from_slice(&1u32.to_be_bytes());
        FixedBytes(keccak256(buf).0)
    };

    // batchCancelOrdersSigned: the resting one.
    let ids = vec![resting];
    let msg = crate::trading::batch_cancel_message(chain, ALICE, 0, t1, RECV, &ids);
    let out = send(
        &mut h,
        &batchCancelOrdersSignedCall {
            account: ALICE,
            keyId: 0,
            timestamp: t1,
            recvWindow: RECV,
            orderIds: ids,
            signature: sk.sign(&msg).to_bytes().to_vec().into(),
        }
        .abi_encode(),
    );
    assert!(!out.bytes.is_empty());

    // placeAlgoOrderSigned: a reduce-only SELL STOP_MARKET under the mark, on ALICE's new long.
    let trigger = PRICE - 1_000;
    let mut msg = [0u8; 114];
    let mut c = write_signed_header(&mut msg, b"perpdex_v1_algo", chain);
    c = put(&mut msg, c, ALICE.as_slice());
    c = put(&mut msg, c, &[0]); // algoType CONDITIONAL
    c = put(&mut msg, c, &MARKET_ID.to_be_bytes());
    c = put(&mut msg, c, &[1, crate::types::AlgoOrderType::StopMarket as u8]);
    c = put(&mut msg, c, &trigger.to_be_bytes());
    c = put(&mut msg, c, &0u64.to_be_bytes());
    c = put(&mut msg, c, &1u64.to_be_bytes());
    c = put(&mut msg, c, &[0, 0]); // tif, workingType MARK_PRICE
    c = put(&mut msg, c, &[0u8; 16]);
    c = put(&mut msg, c, &[1]); // reduce-only
    c = put(&mut msg, c, &t1.to_be_bytes());
    c = put(&mut msg, c, &RECV.to_be_bytes());
    c = put(&mut msg, c, &[0]);
    assert_eq!(c, msg.len());
    let sig = sk.sign(&msg).to_bytes();
    send(
        &mut h,
        &placeAlgoOrderSignedCall {
            account: ALICE,
            algoType: 0,
            marketId: MARKET_ID,
            side: 1,
            orderType: crate::types::AlgoOrderType::StopMarket as u8,
            triggerPrice: trigger,
            price: 0,
            quantity: 1,
            tif: 0,
            workingType: 0,
            clientAlgoId: FixedBytes::default(),
            flags: 1,
            timestamp: t1,
            recvWindow: RECV,
            keyId: 0,
            signature: sig.to_vec().into(),
        }
        .abi_encode(),
    );
    let algo_id = keccak256(sig).0;

    // cancelAlgoOrderSigned.
    let mut msg = [0u8; 106];
    let mut c = write_signed_header(&mut msg, b"perpdex_v1_algocancel", chain);
    c = put(&mut msg, c, ALICE.as_slice());
    c = put(&mut msg, c, &algo_id);
    c = put(&mut msg, c, &MARKET_ID.to_be_bytes());
    c = put(&mut msg, c, &t1.to_be_bytes());
    c = put(&mut msg, c, &RECV.to_be_bytes());
    c = put(&mut msg, c, &[0]);
    assert_eq!(c, msg.len());
    send(
        &mut h,
        &cancelAlgoOrderSignedCall {
            account: ALICE,
            algoId: FixedBytes(algo_id),
            marketId: MARKET_ID,
            timestamp: t1,
            recvWindow: RECV,
            keyId: 0,
            signature: sk.sign(&msg).to_bytes().to_vec().into(),
        }
        .abi_encode(),
    );

    let s = sweeping.finish();
    assert!(storage::load_position(&mut h, ALICE, MARKET_ID).unwrap().amount == 1);
    s
}

// ── The seen log's shapes (TS-1) ─────────────────────────────────────────────────────────────

/// The seen log's write shapes under the sweep (P9): five `setLeverageSigned` calls, each swept in
/// full, whose burns and GCs land on every shape the log has — a roll on a new bucket (S1, S3, S4)
/// and on a full page (S5), an append (S2), a GC that exhausts its K_e budget inside a page
/// (`head_pos`, S1), one that continues there (S5), one that visits two pages (S2–S5: a page
/// delete then the next head), and one that caches a head page's readiness (`head_ready`, S2, S3,
/// S5). Every hooked GC write is absorbed by contract (`signed_gc`): 9 + 7 + 5 + 10 + 7 = 38. The
/// real calls run un-armed; the scenario pins the meta after each, so the shapes are proven
/// reached on the real path.
#[test]
fn seen_log_shapes() {
    let s = seen_log_shapes_swept(Sweeping::start(1));
    report("seen log shapes", &s);
    assert_covered("seen log shapes", &s);
    assert_eq!((s.calls, s.swept), (5, 5));
    assert!(s.kept_burn >= 5, "a call did not keep its burn through a rollback: {s:?}");
    assert_eq!(s.absorbed.signed_gc, 38, "the GC writes swept: {s:?}");
}

/// The scenario of [`seen_log_shapes`] under `sweeping` (the write or the READ failpoint); returns
/// its totals. The seen log is shaped between the swept calls through the storage API (dummy
/// burns at the block clock, extra GC passes), which is not swept.
fn seen_log_shapes_swept(sweeping: Sweeping) -> Stats {
    use super::undo_backstop::{world, ALICE, BOB, GAS, MARKET_ID};
    use crate::account::signing::{put, write_signed_header};
    use crate::storage::{self, seen_log::{load_meta, SeenLogMeta}};
    use ed25519_dalek::{Signer, SigningKey};
    use IPerpDex::setLeverageSignedCall;

    const W: u64 = crate::storage::SEEN_BUCKET_WIDTH_SECS;
    let t0 = 1_700_000_010 - 1_700_000_010 % W;
    let b0 = t0 / W;
    let sk = SigningKey::from_bytes(&[0x5b; 32]);
    let mut h = world();
    storage::save_api_key(
        &mut h,
        ALICE,
        0,
        crate::types::ApiKey::legacy(sk.verifying_key().to_bytes(), 0),
    )
    .unwrap();
    h.end_block();
    let chain = h.chain_id;
    let mut dummies = 0u64;
    // `n` burns of unrelated signatures at the block clock, outside any swept call.
    let mut burn = |h: &mut InMemoryHost, n: u64| {
        for _ in 0..n {
            dummies += 1;
            let s = primitives::keccak256((0x5eed_u64 << 32 | dummies).to_be_bytes()).0;
            let now = h.now;
            storage::mark_signature_seen(h, &s, now).unwrap();
            h.commit_tx();
        }
        h.end_block();
    };
    let meta = |h: &mut InMemoryHost| load_meta(h).unwrap();
    let m = |head, next, tail, head_ready, head_pos| SeenLogMeta {
        head,
        next,
        tail_bucket: b0 + tail,
        head_ready: if head_ready == 0 { 0 } else { b0 + head_ready },
        head_pos,
    };

    let _tripwire = crate::trading::tests::lock_tripwire_counter();
    let mut calls = 0u64;
    // One signed call, swept on copies and then run for real (a relayer sends it), its own block.
    let mut send = |h: &mut InMemoryHost| {
        calls += 1;
        let (ts, leverage, recv) = (h.now, 2 + calls % 2, 60 + calls);
        // v46 C: the mark is kept fresh at each call's clock (every other call RAISES the
        // leverage, which a stale price refuses); the scenario's subject is the seen log.
        let mark = storage::load_mark_price(h, MARKET_ID).unwrap();
        storage::save_mark_price(h, MARKET_ID, mark).unwrap();
        let mut msg = [0u8; 80];
        let mut c = write_signed_header(&mut msg, b"perpdex_v1_leverage", chain);
        c = put(&mut msg, c, ALICE.as_slice());
        c = put(&mut msg, c, &MARKET_ID.to_be_bytes());
        c = put(&mut msg, c, &leverage.to_be_bytes());
        c = put(&mut msg, c, &ts.to_be_bytes());
        c = put(&mut msg, c, &recv.to_be_bytes());
        c = put(&mut msg, c, &[0]);
        assert_eq!(c, msg.len());
        let input = setLeverageSignedCall {
            account: ALICE,
            marketId: MARKET_ID,
            leverage,
            timestamp: ts,
            recvWindow: recv,
            keyId: 0,
            signature: sk.sign(&msg).to_bytes().to_vec().into(),
        }
        .abi_encode();
        maybe_sweep(h, BOB, &input, GAS);
        let out = run_perp_dex_call(&input, GAS, BOB, U256::ZERO, false, h)
            .unwrap_or_else(|e| panic!("hard failure {e:?}"));
        assert!(!out.reverted, "reverted: {}", revert_reason(&out));
        h.commit_tx();
        h.end_block();
    };

    // Bucket b0: pages 0 (32) and 1 (5); bucket b0 + 1: page 2 (3).
    h.now = t0;
    burn(&mut h, 37);
    h.now = t0 + W;
    burn(&mut h, 3);
    assert_eq!(meta(&mut h), m(0, 3, 1, 0, 0));

    // S1, bucket b0 + 6: a roll on a new bucket (page 3); the GC takes K_e of page 0 (head_pos).
    h.now = (b0 + 6) * W;
    send(&mut h);
    assert_eq!(meta(&mut h), m(0, 4, 6, 0, 8));
    for _ in 0..3 {
        storage::gc_seen_buckets(&mut h).unwrap();
        h.commit_tx();
    }
    h.end_block();
    assert_eq!(meta(&mut h), m(1, 4, 6, 0, 0), "page 0 collected");
    // S2: an append (page 3); the GC collects page 1 (5) and caches page 2's readiness (b0 + 7).
    send(&mut h);
    assert_eq!(meta(&mut h), m(2, 4, 6, 7, 0));
    // S3, bucket b0 + 7: a roll (page 4); the GC collects page 2 (3) and caches page 3's (b0 + 12).
    h.now = (b0 + 7) * W;
    send(&mut h);
    assert_eq!(meta(&mut h), m(3, 5, 7, 12, 0));
    burn(&mut h, 10); // page 4: 11 entries
    // S4, bucket b0 + 13: a roll (page 5); the GC collects page 3 (2), then 6 of page 4 (head_pos).
    h.now = (b0 + 13) * W;
    send(&mut h);
    assert_eq!(meta(&mut h), m(4, 6, 13, 0, 6));
    burn(&mut h, 31); // page 5 full
    // S5: a roll on a full page (page 6); the GC finishes page 4 (5) and caches page 5's (b0 + 19).
    send(&mut h);
    assert_eq!(meta(&mut h), m(5, 7, 13, 19, 0));

    sweeping.finish()
}

// ── The admin index selectors the scenarios do not reach ─────────────────────────────────────

/// `setBasisMode` and `updateIndexPriceFromBook` — the two state-changing selectors no other
/// sweep scenario sends — each swept in full on the standalone host, together with the
/// book-to-feed handover of `updateIndexPrice` (the ramp anchor) that only a book-driven stretch
/// reaches: the index-mode state (`from_book`, the EWMA accumulator, the ramp) and the EWMA basis
/// a switched market keeps must roll back with everything else.
#[test]
fn index_mode_selectors() {
    let s = index_mode_selectors_swept(Sweeping::start(1));
    report("index mode selectors", &s);
    assert_covered("index mode selectors", &s);
    assert_eq!((s.calls, s.swept), (4, 4));
}

/// The scenario of [`index_mode_selectors`] under `sweeping` (the write or the READ failpoint);
/// returns its totals. `sweeping` starts before the feed's first price, which is not swept.
fn index_mode_selectors_swept(sweeping: Sweeping) -> Stats {
    use super::undo_backstop::{world, ADMIN, GAS, MARKET_ID, PRICE};
    use crate::storage;
    use IPerpDex::*;

    let mut h = world();
    let interval =
        storage::load_market_ref(&mut h, MARKET_ID).unwrap().unwrap().price_update_interval;
    let _tripwire = crate::trading::tests::lock_tripwire_counter();
    // One transaction (swept on copies first when `sweep`), then one block per price interval.
    let send = |h: &mut InMemoryHost, input: &[u8], sweep: bool| {
        if sweep {
            maybe_sweep(h, ADMIN, input, GAS);
        }
        let out = run_perp_dex_call(input, GAS, ADMIN, U256::ZERO, false, h)
            .unwrap_or_else(|e| panic!("hard failure {e:?}"));
        assert!(!out.reverted, "reverted: {}", revert_reason(&out));
        h.commit_tx();
        h.end_block();
        h.now += interval;
    };
    let external = |h: &InMemoryHost, price: u64| {
        updateIndexPriceCall { marketId: MARKET_ID, indexPrice: price, timestamp: h.now }
            .abi_encode()
    };
    let from_book = updateIndexPriceFromBookCall { marketId: MARKET_ID }.abi_encode();

    // The feed's first price (not swept: the fixtures sweep this path).
    let first = external(&h, PRICE);
    send(&mut h, &first, false);

    send(
        &mut h,
        &setBasisModeCall { marketId: MARKET_ID, mode: crate::types::BASIS_MODE_EWMA }.abi_encode(),
        true,
    );
    // The feed goes away: the book drives the index (the first step switches the mode over).
    send(&mut h, &from_book, true);
    send(&mut h, &from_book, true);
    assert!(storage::load_index_mode_state(&mut h, MARKET_ID).unwrap().from_book);
    // The feed is back: the handover anchors a ramp where the book left the index.
    let back = external(&h, PRICE + 1_000);
    send(&mut h, &back, true);
    let s = sweeping.finish();
    let mode = storage::load_index_mode_state(&mut h, MARKET_ID).unwrap();
    assert!(!mode.from_book && mode.ramp_from != 0, "no ramp was anchored: {mode:?}");
    assert_eq!(
        storage::load_market_ref(&mut h, MARKET_ID).unwrap().unwrap().basis_mode,
        crate::types::BASIS_MODE_EWMA
    );
    s
}

// ── updateMarket's funding-clock writes (SIDE-1) ─────────────────────────────────────────────

/// `updateMarket` moving the funding clock (SIDE-1) — D3's resize (two writes: the Market and the
/// funding state), D4's forfeit (three: the accumulator deleted too), D5's fresh start with a
/// settled rate to zero (two) and a P-only change (one) — with the oracle pushes around them (an
/// epoch's sample, the resized epoch's boundary settle, a push with funding off, the fresh epoch's
/// start, the first push on the new grid), each swept in full on the standalone host. A `Reject`
/// after the Market write must revert the whole call exactly, a `Fatal` discard exactly; no golden
/// or fixture changes an interval, so no other scenario reaches these writes.
#[test]
fn market_interval_selectors() {
    let s = market_interval_selectors_swept(Sweeping::start(1));
    report("market interval selectors", &s);
    assert_covered("market interval selectors", &s);
    assert_eq!((s.calls, s.swept), (9, 9));
}

/// The scenario of [`market_interval_selectors`] under `sweeping` (the write or the READ
/// failpoint); returns its totals. Funding is switched on and the first epoch started before the
/// first swept call (not swept: the fixtures sweep a plain push).
fn market_interval_selectors_swept(sweeping: Sweeping) -> Stats {
    use super::undo_backstop::{world, ADMIN, GAS, MARKET_ID, PRICE};
    use crate::storage;
    use IPerpDex::*;

    let mut h = world();
    let market = storage::load_market_ref(&mut h, MARKET_ID).unwrap().unwrap();
    let update = |p: u64, f: u64| {
        updateMarketCall {
            marketId: MARKET_ID,
            tickSize: market.tick_size,
            stepSize: market.step_size,
            minQuantity: market.min_quantity,
            maxQuantity: market.max_quantity,
            maxPrice: market.max_price,
            priceUpdateInterval: p,
            fundingInterval: f,
            interestRate: 100,
            liquidationFeeRateBps: market.liquidation_fee_rate_bps,
            priceBandBps: market.price_band_bps,
        }
        .abi_encode()
    };
    let _tripwire = crate::trading::tests::lock_tripwire_counter();
    // One transaction (swept on copies first when `sweep`), its own block; returns its writes.
    let send = |h: &mut InMemoryHost, input: &[u8], sweep: bool| -> u64 {
        if sweep {
            maybe_sweep(h, ADMIN, input, GAS);
        }
        let writes = h.perp_write_count();
        let out = run_perp_dex_call(input, GAS, ADMIN, U256::ZERO, false, h)
            .unwrap_or_else(|e| panic!("hard failure {e:?}"));
        assert!(!out.reverted, "reverted: {}", revert_reason(&out));
        let writes = h.perp_write_count() - writes;
        h.commit_tx();
        h.end_block();
        writes
    };
    let push = |h: &mut InMemoryHost, at: u64| {
        h.now = at;
        let input =
            updateIndexPriceCall { marketId: MARKET_ID, indexPrice: PRICE, timestamp: at }.abi_encode();
        send(h, &input, true);
    };
    let clock = |h: &mut InMemoryHost| {
        let f = storage::load_funding_state(h, MARKET_ID).unwrap();
        let a = storage::load_premium_accumulator(h, MARKET_ID).unwrap();
        (f.last_funding_rate, f.next_funding_ts, a.sample_count, a.epoch_start_ts)
    };

    let t0 = h.now; // 1_700_000_000; its 15 s window is t0 − 5
    let e0 = t0 - 5;
    // Not swept: funding on (interest 100, mark = index, so each epoch settles rate 100), and the
    // first epoch started.
    assert_eq!(send(&mut h, &update(15, 60), false), 1);
    h.now = t0;
    let first = updateIndexPriceCall { marketId: MARKET_ID, indexPrice: PRICE, timestamp: t0 }
        .abi_encode();
    send(&mut h, &first, false);
    assert_eq!(clock(&mut h), (0, e0 + 60, 1, e0));

    push(&mut h, t0 + 15);
    // D3: the running epoch resized to 120 s.
    assert_eq!(send(&mut h, &update(15, 120), true), 2);
    assert_eq!(clock(&mut h), (0, e0 + 120, 2, e0));
    // The resized boundary: settled (rate 100) with the slots between forward-filled.
    push(&mut h, t0 + 120);
    assert_eq!(clock(&mut h), (100, e0 + 240, 1, e0 + 120));
    // D4: OFF forfeits the epoch — the funding state and the accumulator delete.
    assert_eq!(send(&mut h, &update(15, 0), true), 3);
    assert_eq!(clock(&mut h), (100, 0, 0, 0));
    push(&mut h, t0 + 135);
    // D5: ON zeroes the settled rate; the clock is already clear.
    assert_eq!(send(&mut h, &update(15, 60), true), 2);
    assert_eq!(clock(&mut h), (0, 0, 0, 0));
    push(&mut h, t0 + 150);
    assert_eq!(clock(&mut h), (0, e0 + 150 + 60, 1, e0 + 150));
    // P alone: the Market.
    assert_eq!(send(&mut h, &update(10, 60), true), 1);
    push(&mut h, t0 + 160);
    assert_eq!(clock(&mut h), (0, e0 + 210, 3, e0 + 150), "t0 + 150 forward-filled, t0 + 160");

    sweeping.finish()
}

// ── The custody vault's writes ───────────────────────────────────────────────────────────────

/// The custody-vault selectors, each swept in full on the standalone host (no golden or fixture
/// call reaches `initVault`'s refusal-free path twice, nor `internalTransfer`'s vault read):
/// `initVault` (the one `valt` write, after the admin gate and the code-kind read), the getter,
/// `vaultDeposit` to two accounts and `vaultWithdraw` (each the ledger, then the withdrawal
/// limit's `wdlm` record — freeze-round spec §10 H1), an `internalTransfer` (it reads the vault to
/// refuse it as recipient), and a `vaultWithdraw` refused write-free by the withdrawal pause. A
/// `Reject` after any write must revert the whole call exactly, a `Fatal` discard exactly.
#[test]
fn vault_custody_selectors() {
    let s = vault_custody_selectors_swept(Sweeping::start(1));
    report("vault custody selectors", &s);
    assert_covered("vault custody selectors", &s);
    assert_eq!((s.calls, s.swept), (7, 7));
}

/// The scenario of [`vault_custody_selectors`] under `sweeping` (the write or the READ failpoint);
/// returns its totals. The world (a market, ALICE and BOB funded, BOB's two orders resting, the
/// test vault's code deployed but NO vault set) is built before the first swept call.
fn vault_custody_selectors_swept(sweeping: Sweeping) -> Stats {
    use super::test_vault::{vault_deposit_input, vault_withdraw_input, TEST_VAULT};
    use super::undo_backstop::{world_before_vault, ADMIN, ALICE, BOB, GAS};
    use crate::storage;
    use IPerpDex::*;

    let mut h = world_before_vault();
    let _tripwire = crate::trading::tests::lock_tripwire_counter();
    // One transaction (swept on copies first), its own block; returns its writes, or `None` for a
    // refusal (`expect` its reason).
    let send = |h: &mut InMemoryHost, caller: Address, input: &[u8], expect: Option<&str>| {
        maybe_sweep(h, caller, input, GAS);
        let writes = h.perp_write_count();
        let out = run_perp_dex_call(input, GAS, caller, U256::ZERO, false, h)
            .unwrap_or_else(|e| panic!("hard failure {e:?}"));
        match expect {
            None => assert!(!out.reverted, "reverted: {}", revert_reason(&out)),
            Some(want) => assert_eq!(revert_reason(&out), want),
        }
        let writes = h.perp_write_count() - writes;
        h.commit_tx();
        h.end_block();
        writes
    };

    assert_eq!(send(&mut h, ADMIN, &initVaultCall { vault: TEST_VAULT }.abi_encode(), None), 1);
    assert_eq!(storage::load_vault(&mut h).unwrap(), TEST_VAULT);
    assert_eq!(send(&mut h, ALICE, &getVaultAddressCall {}.abi_encode(), None), 0);
    send(&mut h, TEST_VAULT, &vault_deposit_input(ALICE, 7_000_000u64), None);
    send(&mut h, TEST_VAULT, &vault_deposit_input(BOB, 3_000_000u64), None);
    send(&mut h, TEST_VAULT, &vault_withdraw_input(ALICE, 2_000_000u64), None);
    let transfer = internalTransferCall { to: BOB, fromWallet: 0, toWallet: 0, amount: 1_000_000 };
    send(&mut h, ALICE, &transfer.abi_encode(), None);
    // The pause refuses the withdrawal write-free (the pause itself is set unswept).
    storage::save_global_trading_state(
        &mut h,
        &crate::types::GlobalTradingState { withdrawals_paused: true, ..Default::default() },
    )
    .unwrap();
    h.commit_tx();
    h.end_block();
    let paused = Some("vaultWithdraw: withdrawals are paused");
    assert_eq!(send(&mut h, TEST_VAULT, &vault_withdraw_input(ALICE, 1u64), paused), 0);
    let s = sweeping.finish();
    let spot: U256 = storage::load_account(&mut h, ALICE).unwrap().usdc_balance.clone().into();
    // `world_before_vault` deposited nothing: 7 − 2 (withdrawn) − 1 (transferred).
    assert_eq!(spot, U256::from(4_000_000u64));
    s
}

// ── The freeze round's fee selectors (S1: market default fee rates, the fee recipient) ─────────

/// Calls in [`freeze_fee_selectors_swept`].
const FREEZE_FEE_CALLS: u64 = 9;

/// The freeze round's D1 / D5 selectors, each swept in full on the standalone host (the goldens
/// reach the setters too — the isolated one's Phase 11, the cross one's Phase 0 — but not every
/// path below): `setMarketFeeRates` (the one `Market` write, after the role gate),
/// its two getters, `setFeeRecipient` (the one `frcp` write, after the vault reads of its address
/// check), its getter, a `setFeeRecipient` refused write-free (this precompile), a maker resting at
/// the market's maker rate, a match crediting BOTH fees to the separate recipient (the maker fee as
/// the registry's pending credit, the taker's net fee in `finalize_apply`), and the clear (`frcp`
/// deleted). A `Reject` after any write must revert the whole call exactly, a `Fatal` discard
/// exactly.
#[test]
fn freeze_fee_selectors() {
    let s = freeze_fee_selectors_swept(Sweeping::start(1));
    report("freeze fee selectors", &s);
    assert_covered("freeze fee selectors", &s);
    assert_eq!((s.calls, s.swept), (FREEZE_FEE_CALLS, FREEZE_FEE_CALLS));
}

/// The scenario of [`freeze_fee_selectors`] under `sweeping` (the write or the READ failpoint);
/// returns its totals. The world is [`super::undo_backstop::world`]'s (a market at no default
/// rates, ALICE and BOB funded, BOB's ask at `PRICE` and bid at `PRICE − 100` resting).
fn freeze_fee_selectors_swept(sweeping: Sweeping) -> Stats {
    use super::undo_backstop::{world, ADMIN, ALICE, BOB, GAS, MARKET_ID, PRICE};
    use crate::storage;
    use IPerpDex::*;
    const SINK: Address = primitives::address!("5151515151515151515151515151515151515151");

    let mut h = world();
    let _tripwire = crate::trading::tests::lock_tripwire_counter();
    let mut calls = 0;
    // One transaction (swept on copies first), its own block; returns its writes.
    let mut send = |h: &mut InMemoryHost, caller: Address, input: &[u8], expect: Option<&str>| {
        calls += 1;
        maybe_sweep(h, caller, input, GAS);
        let writes = h.perp_write_count();
        let out = run_perp_dex_call(input, GAS, caller, U256::ZERO, false, h)
            .unwrap_or_else(|e| panic!("hard failure {e:?}"));
        match expect {
            None => assert!(!out.reverted, "reverted: {}", revert_reason(&out)),
            Some(want) => assert_eq!(revert_reason(&out), want),
        }
        let writes = h.perp_write_count() - writes;
        h.commit_tx();
        h.end_block();
        writes
    };

    let rates = setMarketFeeRatesCall { marketId: MARKET_ID, makerFeePpm: 200, takerFeePpm: 500 };
    assert_eq!(send(&mut h, ADMIN, &rates.abi_encode(), None), 1);
    let get = getMarketFeeRatesCall { marketId: MARKET_ID };
    assert_eq!(send(&mut h, ALICE, &get.abi_encode(), None), 0);
    let get = getEffectiveFeeRatesCall { user: ALICE, marketId: MARKET_ID };
    assert_eq!(send(&mut h, ALICE, &get.abi_encode(), None), 0);
    assert_eq!(send(&mut h, ADMIN, &setFeeRecipientCall { recipient: SINK }.abi_encode(), None), 1);
    assert_eq!(send(&mut h, ALICE, &getFeeRecipientCall {}.abi_encode(), None), 0);
    let bad = setFeeRecipientCall { recipient: crate::PERP_DEX_ADDRESS }.abi_encode();
    let refused = Some("setFeeRecipient: invalid recipient address");
    assert_eq!(send(&mut h, ADMIN, &bad, refused), 0);
    // ALICE rests the best bid at the market's maker rate; BOB's market sell takes it.
    let bid = placeOrderCall {
        marketId: MARKET_ID,
        side: 0,
        price: PRICE - 50,
        quantity: 1_000,
        orderType: 0,
        tif: 0,
        clientOrderId: primitives::FixedBytes::default(),
        flags: 0,
    };
    send(&mut h, ALICE, &bid.abi_encode(), None);
    let sell = placeOrderCall { side: 1, price: 0, orderType: 1, ..bid };
    send(&mut h, BOB, &sell.abi_encode(), None);
    let fees = storage::load_account(&mut h, SINK).unwrap().perp_wallet_balance;
    let clear = setFeeRecipientCall { recipient: Address::ZERO }.abi_encode();
    assert_eq!(send(&mut h, ADMIN, &clear, None), 1);
    let s = sweeping.finish();
    assert_eq!(calls, FREEZE_FEE_CALLS);
    // `n = 49_950 · 1_000 · 1e6 / (1e2 · 1e5)` = 4_995_000: the taker's 500 ppm and the maker's 200.
    assert_eq!(fees, 2_497 + 999, "both fees reached the separate recipient");
    assert_eq!(storage::load_fee_recipient(&mut h).unwrap(), ADMIN, "cleared: the admin again");
    s
}

// ── v44 V4: the minimum order notional ──────────────────────────────────────────────────────────

/// Calls in [`v44_min_notional_selectors_swept`].
const V44_MIN_NOTIONAL_CALLS: u64 = 8;

/// v44 V4's selectors and its placement check, each swept in full on the standalone host (the
/// isolated golden reaches the setter too, in Phase 1, but not every path below):
/// `setMarketMinNotional` (the one `Market` write, after the role gate), a refused one (over the
/// cap), the getter, a plain order below the minimum (refused write-free), a market buy valued at
/// the mark that fills, a batch whose first item is refused with reason 37 while the second rests,
/// a reduce-only market sell below the minimum that fills (exempt), and the minimum set back to 0.
/// A `Reject` after any write must revert the whole call exactly, a `Fatal` discard exactly.
#[test]
fn v44_min_notional_selectors() {
    let s = v44_min_notional_selectors_swept(Sweeping::start(1));
    report("v44 min notional selectors", &s);
    assert_covered("v44 min notional selectors", &s);
    assert_eq!((s.calls, s.swept), (V44_MIN_NOTIONAL_CALLS, V44_MIN_NOTIONAL_CALLS));
}

/// The scenario of [`v44_min_notional_selectors`] under `sweeping` (the write or the READ
/// failpoint); returns its totals. The world is [`super::undo_backstop::world`]'s (base 5 / price
/// 2 decimals, so 1_000 steps at `PRICE` are $5 and 100 are $0.50; BOB's ask of 3 at `PRICE` and
/// bid of 2 at `PRICE − 100` resting), with the mark set to `PRICE` (the world never ticks).
fn v44_min_notional_selectors_swept(sweeping: Sweeping) -> Stats {
    use super::undo_backstop::{item, world, ADMIN, ALICE, GAS, MARKET_ID, PRICE};
    use crate::storage;
    use IPerpDex::*;

    let mut h = world();
    storage::save_mark_price(&mut h, MARKET_ID, PRICE).unwrap();
    h.commit_tx();
    h.end_block();
    let _tripwire = crate::trading::tests::lock_tripwire_counter();
    let mut calls = 0;
    // One transaction (swept on copies first), its own block; returns its writes.
    let mut send = |h: &mut InMemoryHost, caller: Address, input: &[u8], expect: Option<&str>| {
        calls += 1;
        maybe_sweep(h, caller, input, GAS);
        let writes = h.perp_write_count();
        let out = run_perp_dex_call(input, GAS, caller, U256::ZERO, false, h)
            .unwrap_or_else(|e| panic!("hard failure {e:?}"));
        match expect {
            None => assert!(!out.reverted, "reverted: {}", revert_reason(&out)),
            Some(want) => assert_eq!(revert_reason(&out), want),
        }
        let writes = h.perp_write_count() - writes;
        h.commit_tx();
        h.end_block();
        writes
    };
    let order = |side: u8, price: u64, qty: u64, order_type: u8, flags: u8| placeOrderCall {
        marketId: MARKET_ID,
        side,
        price,
        quantity: qty,
        orderType: order_type,
        tif: 0,
        clientOrderId: primitives::FixedBytes::default(),
        flags,
    };
    const E_MIN: &str = "placeOrder: notional below minimum";

    // $1 minimum.
    let set = setMarketMinNotionalCall { marketId: MARKET_ID, minNotional: 1_000_000 };
    assert_eq!(send(&mut h, ADMIN, &set.abi_encode(), None), 1);
    let over = setMarketMinNotionalCall { marketId: MARKET_ID, minNotional: u64::MAX };
    let refused = Some("setMarketMinNotional: minNotional exceeds 100000 USDC");
    assert_eq!(send(&mut h, ADMIN, &over.abi_encode(), refused), 0);
    let get = getMarketMinNotionalCall { marketId: MARKET_ID };
    assert_eq!(send(&mut h, ALICE, &get.abi_encode(), None), 0);
    // $0.50 sell: refused before any write.
    let small = order(1, PRICE + 50, 100, 0, 0);
    assert_eq!(send(&mut h, ALICE, &small.abi_encode(), Some(E_MIN)), 0);
    // A $5 market buy, valued at the mark, takes BOB's ask of 3.
    send(&mut h, ALICE, &order(0, 0, 1_000, 1, 0).abi_encode(), None);
    assert_eq!(storage::load_position(&mut h, ALICE, MARKET_ID).unwrap().amount, 3);
    // A batch: the $0.50 item is refused (37), the $5 item rests.
    let items = vec![item(1, PRICE + 50, 100), item(1, PRICE + 50, 1_000)];
    send(&mut h, ALICE, &batchPlaceOrdersCall { orders: items }.abi_encode(), None);
    // Reduce-only: a $0.01 market sell closes 2 of ALICE's 3 into BOB's bid.
    send(&mut h, ALICE, &order(1, 0, 2, 1, 0b01).abi_encode(), None);
    assert_eq!(storage::load_position(&mut h, ALICE, MARKET_ID).unwrap().amount, 1);
    let clear = setMarketMinNotionalCall { marketId: MARKET_ID, minNotional: 0 };
    assert_eq!(send(&mut h, ADMIN, &clear.abi_encode(), None), 1);
    let s = sweeping.finish();
    assert_eq!(calls, V44_MIN_NOTIONAL_CALLS);
    assert_eq!(storage::load_market(&mut h, MARKET_ID).unwrap().unwrap().min_notional, 0);
    s
}

// ── v44 V5a: the user cancel-all ───────────────────────────────────────────────────────────────

/// Calls in [`v44_cancel_all_selectors_swept`].
const V44_CANCEL_ALL_CALLS: u64 = 8;

/// v44 V5a's selectors, each swept in full on the standalone host: BOB arms a reduce-only stop
/// (his world ask and bid rest already), `cancelAllOrders` cancels all three (book both sides and
/// the conditional, one walk), a repeat finds nothing and writes nothing, an unknown market is
/// refused write-free; ALICE rests a bid, and `cancelAllOrdersSigned` (relayed by BOB) cancels it
/// after the sticky burn, then an unknown market is refused AFTER its burn (the burn kept through
/// the rollback) and a resend of the first signature is a duplicate. A `Reject` after any write
/// must revert the whole call exactly — the cancel-all is one walk with no per-item checkpoint —
/// and a `Fatal` discard exactly.
#[test]
fn v44_cancel_all_selectors() {
    let s = v44_cancel_all_selectors_swept(Sweeping::start(1));
    report("v44 cancel-all selectors", &s);
    assert_covered("v44 cancel-all selectors", &s);
    assert_eq!((s.calls, s.swept), (V44_CANCEL_ALL_CALLS, V44_CANCEL_ALL_CALLS));
    assert!(s.kept_burn > 0, "no signed cancel-all kept its burn through a rollback: {s:?}");
}

/// The scenario of [`v44_cancel_all_selectors`] under `sweeping` (the write or the READ
/// failpoint); returns its totals. The world is [`super::undo_backstop::world`]'s (BOB's ask of 3
/// at `PRICE` and bid of 2 at `PRICE − 100` resting), with the mark set to `PRICE` and an API key
/// for ALICE.
fn v44_cancel_all_selectors_swept(sweeping: Sweeping) -> Stats {
    use super::undo_backstop::{world, ALICE, BOB, GAS, MARKET_ID, PRICE};
    use crate::account::signing::{put, write_signed_header};
    use crate::storage;
    use ed25519_dalek::{Signer, SigningKey};
    use IPerpDex::*;

    const RECV: u64 = 60;
    let sk = SigningKey::from_bytes(&[0x7c; 32]);
    let mut h = world();
    storage::save_mark_price(&mut h, MARKET_ID, PRICE).unwrap();
    let key = crate::types::ApiKey::legacy(sk.verifying_key().to_bytes(), 0);
    storage::save_api_key(&mut h, ALICE, 0, key).unwrap();
    h.commit_tx();
    h.end_block();
    let (chain, now) = (h.chain_id, h.now);
    let _tripwire = crate::trading::tests::lock_tripwire_counter();
    let mut calls = 0;
    // One transaction (swept on copies first), its own block; returns its writes and output.
    let mut send = |h: &mut InMemoryHost, caller: Address, input: &[u8], expect: Option<&str>| {
        calls += 1;
        maybe_sweep(h, caller, input, GAS);
        let writes = h.perp_write_count();
        let out = run_perp_dex_call(input, GAS, caller, U256::ZERO, false, h)
            .unwrap_or_else(|e| panic!("hard failure {e:?}"));
        match expect {
            None => assert!(!out.reverted, "reverted: {}", revert_reason(&out)),
            Some(want) => assert_eq!(revert_reason(&out), want),
        }
        let writes = h.perp_write_count() - writes;
        h.commit_tx();
        h.end_block();
        (writes, out)
    };
    let counts = |out: &PerpOutput| {
        let r = cancelAllOrdersCall::abi_decode_returns(&out.bytes).unwrap();
        (r.cancelledOrders, r.cancelledAlgoOrders)
    };
    let signed = |market_id: u64, recv: u64| {
        let mut msg = [0u8; 75];
        let mut c = write_signed_header(&mut msg, b"perpdex_v1_mass_cancel", chain);
        c = put(&mut msg, c, ALICE.as_slice());
        c = put(&mut msg, c, &market_id.to_be_bytes());
        c = put(&mut msg, c, &now.to_be_bytes());
        c = put(&mut msg, c, &recv.to_be_bytes());
        c = put(&mut msg, c, &[0]);
        assert_eq!(c, 75);
        cancelAllOrdersSignedCall {
            account: ALICE,
            marketId: market_id,
            timestamp: now,
            recvWindow: recv,
            keyId: 0,
            signature: sk.sign(&msg).to_bytes().to_vec().into(),
        }
        .abi_encode()
    };
    let cancel_all = cancelAllOrdersCall { marketId: MARKET_ID }.abi_encode();

    // BOB: a reduce-only BUY stop far above the mark, next to his two resting orders.
    let stop = placeAlgoOrderCall {
        algoType: 0,
        marketId: MARKET_ID,
        side: 0,
        orderType: crate::types::AlgoOrderType::StopMarket as u8,
        triggerPrice: PRICE + 1_000,
        price: 0,
        quantity: 1,
        tif: 0,
        workingType: 0,
        clientAlgoId: primitives::FixedBytes::default(),
        flags: 1,
    };
    send(&mut h, BOB, &stop.abi_encode(), None);
    let (_, out) = send(&mut h, BOB, &cancel_all, None);
    assert_eq!(counts(&out), (2, 1));
    let (writes, out) = send(&mut h, BOB, &cancel_all, None);
    assert_eq!((counts(&out), writes), ((0, 0), 0), "nothing left: nothing written");
    let unknown = cancelAllOrdersCall { marketId: 99 }.abi_encode();
    let (writes, _) = send(&mut h, BOB, &unknown, Some("cancelAllOrders: unknown market"));
    assert_eq!(writes, 0);
    // ALICE's bid, cancelled by her signed cancel-all (relayed by BOB).
    let bid = placeOrderCall {
        marketId: MARKET_ID,
        side: 0,
        price: PRICE - 200,
        quantity: 1_000,
        orderType: 0,
        tif: 0,
        clientOrderId: primitives::FixedBytes::default(),
        flags: 0,
    };
    send(&mut h, ALICE, &bid.abi_encode(), None);
    let first = signed(MARKET_ID, RECV);
    let (_, out) = send(&mut h, BOB, &first, None);
    assert_eq!(counts(&out), (1, 0));
    send(&mut h, BOB, &signed(99, RECV), Some("cancelAllOrdersSigned: unknown market"));
    let dup = Some("cancelAllOrdersSigned: duplicate signature (already submitted)");
    send(&mut h, BOB, &first, dup);
    let s = sweeping.finish();
    assert_eq!(calls, V44_CANCEL_ALL_CALLS);
    for u in [ALICE, BOB] {
        assert!(!storage::has_open_orders(&mut h, u, MARKET_ID).unwrap(), "{u}");
    }
    assert!(storage::load_bid_prices(&mut h, MARKET_ID).unwrap().is_empty());
    assert!(storage::load_ask_prices(&mut h, MARKET_ID).unwrap().is_empty());
    s
}

// ── v47: TP/SL attached to an entry ────────────────────────────────────────────────────────────

/// Calls in [`v47_tpsl_selectors_swept`].
const V47_TPSL_CALLS: u64 = 14;

/// Every write TP/SL adds, swept in full on the standalone host: legs armed by the entry's own
/// call, by its cancel and inside another user's match; a partial maker fill's one order save; the
/// signed placement, accepted and refused after its burn; a drain whose fires cancel two siblings
/// and cut a third; the close that cancels a leg; and the cancel-all that drops an entry's
/// triggers. A `Reject` after any write must revert the whole call exactly, or, inside a fire, skip
/// that fire with its sibling as it was; a `Fatal` discards exactly.
#[test]
fn v47_tpsl_selectors() {
    let s = v47_tpsl_selectors_swept(Sweeping::start(1));
    report("v47 TP/SL selectors", &s);
    assert_covered("v47 TP/SL selectors", &s);
    assert_eq!((s.calls, s.swept), (V47_TPSL_CALLS, V47_TPSL_CALLS));
    assert!(s.kept_burn > 0, "no signed placement kept its burn through a rollback: {s:?}");
    assert!(s.absorbed.fire_skip > 0, "no fault landed inside a leg's fire: {s:?}");
}

/// The scenario of [`v47_tpsl_selectors`] under `sweeping` (the write or the READ failpoint);
/// returns its totals. The world is [`super::undo_backstop::world`]'s (BOB's ask of 3 at `PRICE`
/// and bid of 2 at `PRICE − 100` resting), with the mark set to `PRICE` and an API key for ALICE.
fn v47_tpsl_selectors_swept(sweeping: Sweeping) -> Stats {
    use super::undo_backstop::{world, ALICE, BOB, GAS, MARKET_ID, PRICE};
    use crate::account::signing::{put, write_signed_header};
    use crate::storage;
    use ed25519_dalek::{Signer, SigningKey};
    use primitives::FixedBytes;
    use IPerpDex::*;

    const TP: u64 = PRICE + 1_000;
    const SL: u64 = PRICE - 1_000;
    /// Under the stop-loss, so that a fired stop meets it last.
    const LOW: u64 = PRICE - 10_000;
    let sk = SigningKey::from_bytes(&[0x7e; 32]);
    let mut h = world();
    storage::save_mark_price(&mut h, MARKET_ID, PRICE).unwrap();
    let key = crate::types::ApiKey::legacy(sk.verifying_key().to_bytes(), 0);
    storage::save_api_key(&mut h, ALICE, 0, key).unwrap();
    h.commit_tx();
    h.end_block();
    let (chain, now) = (h.chain_id, h.now);
    let _tripwire = crate::trading::tests::lock_tripwire_counter();
    let mut calls = 0;
    // One transaction (swept on copies first), its own block; returns its output.
    let mut send = |h: &mut InMemoryHost, caller: Address, input: &[u8], expect: Option<&str>| {
        calls += 1;
        maybe_sweep(h, caller, input, GAS);
        let out = run_perp_dex_call(input, GAS, caller, U256::ZERO, false, h)
            .unwrap_or_else(|e| panic!("hard failure {e:?}"));
        match expect {
            None => assert!(!out.reverted, "reverted: {}", revert_reason(&out)),
            Some(want) => assert_eq!(revert_reason(&out), want),
        }
        h.commit_tx();
        h.end_block();
        out
    };
    // `price == 0` is a market order.
    let entry = |side: u8, price: u64, quantity: u64, tp: u64, sl: u64| {
        placeOrderWithTpslCall {
            marketId: MARKET_ID,
            side,
            price,
            quantity,
            orderType: u8::from(price == 0),
            tif: 0,
            clientOrderId: FixedBytes::default(),
            flags: 0,
            tpTriggerPrice: tp,
            slTriggerPrice: sl,
        }
        .abi_encode()
    };
    let plain = |side: u8, price: u64, quantity: u64| {
        placeOrderCall {
            marketId: MARKET_ID,
            side,
            price,
            quantity,
            orderType: u8::from(price == 0),
            tif: 0,
            clientOrderId: FixedBytes::default(),
            flags: 0,
        }
        .abi_encode()
    };
    let signed = |sl: u64, recv: u64| {
        let mut msg = [0u8; 126];
        let mut c = write_signed_header(&mut msg, b"perpdex_v1_tpsl_order", chain);
        c = put(&mut msg, c, ALICE.as_slice());
        c = put(&mut msg, c, &MARKET_ID.to_be_bytes());
        c = put(&mut msg, c, &[0]);
        c = put(&mut msg, c, &LOW.to_be_bytes());
        c = put(&mut msg, c, &3u64.to_be_bytes());
        c = put(&mut msg, c, &[0, 0]);
        c = put(&mut msg, c, &[0; 16]);
        c = put(&mut msg, c, &TP.to_be_bytes());
        c = put(&mut msg, c, &sl.to_be_bytes());
        c = put(&mut msg, c, &now.to_be_bytes());
        c = put(&mut msg, c, &recv.to_be_bytes());
        c = put(&mut msg, c, &[0, 0]);
        assert_eq!(c, msg.len());
        placeOrderWithTpslSignedCall {
            account: ALICE,
            marketId: MARKET_ID,
            side: 0,
            price: LOW,
            quantity: 3,
            orderType: 0,
            tif: 0,
            clientOrderId: FixedBytes::default(),
            tpTriggerPrice: TP,
            slTriggerPrice: sl,
            timestamp: now,
            recvWindow: recv,
            keyId: 0,
            flags: 0,
            signature: sk.sign(&msg).to_bytes().to_vec().into(),
        }
        .abi_encode()
    };
    // ALICE's conditional orders as `(trigger, quantity)`, in list order.
    let legs = |h: &mut InMemoryHost| -> Vec<(u64, u64)> {
        let ids = storage::load_user_algo_orders(h, ALICE, MARKET_ID).unwrap();
        ids.iter()
            .map(|id| storage::load_order(h, id).unwrap().unwrap())
            .map(|o| (o.trigger_price, o.quantity))
            .collect()
    };

    // Armed by the entry's own fill, then by a cancel of what rests after a partial one.
    send(&mut h, ALICE, &entry(0, 0, 2, TP, SL), None);
    let out = send(&mut h, ALICE, &entry(0, PRICE, 5, TP, SL), None);
    let id = placeOrderWithTpslCall::abi_decode_returns(&out.bytes).unwrap();
    let cancel = cancelOrderCall { orderId: id, marketId: MARKET_ID }.abi_encode();
    send(&mut h, ALICE, &cancel, None);
    assert_eq!(legs(&mut h), [(TP, 2), (SL, 2), (TP, 1), (SL, 1)]);
    // Armed inside BOB's match, one partial fill before.
    send(&mut h, ALICE, &entry(0, PRICE - 50, 2, TP, SL), None);
    send(&mut h, BOB, &plain(1, 0, 1), None);
    send(&mut h, BOB, &plain(1, 0, 1), None);
    assert_eq!(legs(&mut h)[4..], [(TP, 2), (SL, 2)]);
    // Signed, relayed by BOB: accepted, and refused after the burn.
    send(&mut h, BOB, &signed(LOW - 1_000, 60), None);
    let wrong = Some("placeOrderWithTpsl: stop-loss trigger must be below the order price");
    send(&mut h, BOB, &signed(LOW, 59), wrong);
    // BOB bids for four of the five. The three stops fire: the first two close all they protect,
    // the third one of two, and then meets ALICE's signed entry (self-trade prevention).
    send(&mut h, BOB, &plain(0, SL, 2), None);
    storage::save_mark_price(&mut h, MARKET_ID, SL).unwrap();
    storage::save_deferred_work(&mut h, MARKET_ID, true).unwrap();
    h.commit_tx();
    h.end_block();
    let drain = drainDeferredWorkCall { marketId: MARKET_ID }.abi_encode();
    send(&mut h, BOB, &drain, None);
    assert_eq!(legs(&mut h), [(TP, 1)]);
    // A resting entry; the position's last contract closed; the cancel-all.
    send(&mut h, ALICE, &entry(0, LOW, 1, TP, 0), None);
    send(&mut h, BOB, &plain(0, SL, 1), None);
    send(&mut h, ALICE, &plain(1, 0, 1), None);
    assert_eq!(legs(&mut h), []);
    let all = cancelAllOrdersCall { marketId: MARKET_ID }.abi_encode();
    send(&mut h, ALICE, &all, None);
    let s = sweeping.finish();
    assert_eq!(calls, V47_TPSL_CALLS);
    assert_eq!(storage::load_position(&mut h, ALICE, MARKET_ID).unwrap().amount, 0);
    assert!(!storage::has_open_orders(&mut h, ALICE, MARKET_ID).unwrap());
    assert!(storage::load_algo_up_prices(&mut h, MARKET_ID).unwrap().is_empty());
    assert!(storage::load_algo_down_prices(&mut h, MARKET_ID).unwrap().is_empty());
    s
}

// ── v47: a position ends ───────────────────────────────────────────────────────────────────────

/// Calls in [`v47_position_end_swept`].
const V47_POSITION_END_CALLS: u64 = 18;

/// Every write of the pass that ends conditionals with their position, swept in full on the
/// standalone host. Both sides of one match end, each with a closePosition stop, a trailing stop
/// that trails and two that wait at prices of their own: records, owner lists and logs, then the
/// links, buckets, directories, levels and price lists of both sides and the one meta, then the
/// fixed index. The same four of ALICE's again, with a stop that fires in a drain and closes. A
/// `Reject` after any write must revert the whole match exactly, or, inside the drain, skip the fire
/// with the four as they were; a `Fatal` discards exactly.
#[test]
fn v47_position_end() {
    let s = v47_position_end_swept(Sweeping::start(1));
    report("v47 position end", &s);
    assert_covered("v47 position end", &s);
    assert_eq!((s.calls, s.swept), (V47_POSITION_END_CALLS, V47_POSITION_END_CALLS));
    assert!(s.absorbed.fire_skip > 0, "no fault landed inside the fire: {s:?}");
}

/// The scenario of [`v47_position_end`] under `sweeping` (the write or the READ failpoint); returns
/// its totals. The world is [`super::undo_backstop::world`]'s (BOB's ask of 3 at `PRICE` and bid of
/// 2 at `PRICE − 100` resting), with the mark set to `PRICE`.
fn v47_position_end_swept(sweeping: Sweeping) -> Stats {
    use super::undo_backstop::{world, ALICE, BOB, GAS, MARKET_ID, PRICE};
    use crate::storage;
    use crate::trading::algo::trailing;
    use crate::types::AlgoOrderType;
    use primitives::FixedBytes;
    use IPerpDex::*;

    /// Where ALICE's last stop fires.
    const STOP: u64 = PRICE - 500;
    let mut h = world();
    storage::save_mark_price(&mut h, MARKET_ID, PRICE).unwrap();
    h.commit_tx();
    h.end_block();
    let _tripwire = crate::trading::tests::lock_tripwire_counter();
    let mut calls = 0;
    // One transaction (swept on copies first), its own block.
    let mut send = |h: &mut InMemoryHost, caller: Address, input: &[u8]| {
        calls += 1;
        maybe_sweep(h, caller, input, GAS);
        let out = run_perp_dex_call(input, GAS, caller, U256::ZERO, false, h)
            .unwrap_or_else(|e| panic!("hard failure {e:?}"));
        assert!(!out.reverted, "reverted: {}", revert_reason(&out));
        h.commit_tx();
        h.end_block();
    };
    // `price == 0` is a market order.
    let plain = |side: u8, price: u64, quantity: u64| {
        placeOrderCall {
            marketId: MARKET_ID,
            side,
            price,
            quantity,
            orderType: u8::from(price == 0),
            tif: 0,
            clientOrderId: FixedBytes::default(),
            flags: 0,
        }
        .abi_encode()
    };
    let algo = |kind: AlgoOrderType, side: u8, trigger: u64, price: u64, quantity: u64, flags: u8| {
        placeAlgoOrderCall {
            algoType: 0,
            marketId: MARKET_ID,
            side,
            orderType: kind as u8,
            triggerPrice: trigger,
            price,
            quantity,
            tif: 0,
            workingType: 0,
            clientAlgoId: FixedBytes::default(),
            flags,
        }
        .abi_encode()
    };
    // The four of an account that closes on `side`; a 10 % callback, so none of them fires here.
    let bound = |side: u8| {
        let p = |k: i64| (PRICE as i64 + if side == 1 { k } else { -k }) as u64;
        let trail = |at: u64| algo(AlgoOrderType::TrailingStopMarket, side, at, 1_000, 1, 0b01);
        [
            algo(AlgoOrderType::StopMarket, side, p(-2_000), 0, 0, 0b10),
            trail(0),
            trail(p(1_000)),
            trail(p(1_100)),
        ]
    };
    let live = |h: &mut InMemoryHost, u: Address| {
        storage::load_user_algo_orders(h, u, MARKET_ID).unwrap().len()
    };

    // ALICE buys 2 of BOB's ask, so she is long 2 and he is short 2.
    send(&mut h, ALICE, &plain(0, 0, 2));
    for (u, side) in [(ALICE, 1), (BOB, 0)] {
        for input in bound(side) {
            send(&mut h, u, &input);
        }
    }
    assert_eq!((live(&mut h, ALICE), live(&mut h, BOB)), (4, 4));
    // She sells into his bid of 2: both are flat, and all eight are gone.
    send(&mut h, ALICE, &plain(1, 0, 2));
    assert_eq!((live(&mut h, ALICE), live(&mut h, BOB)), (0, 0));
    assert!(trailing::is_empty(&mut h, MARKET_ID).unwrap());
    // Again for ALICE, whose stop for 1 fires in a drain.
    send(&mut h, ALICE, &plain(0, 0, 1));
    for input in bound(1) {
        send(&mut h, ALICE, &input);
    }
    send(&mut h, ALICE, &algo(AlgoOrderType::StopMarket, 1, STOP, 0, 1, 0b01));
    send(&mut h, BOB, &plain(0, STOP, 1));
    storage::save_mark_price(&mut h, MARKET_ID, STOP).unwrap();
    storage::save_deferred_work(&mut h, MARKET_ID, true).unwrap();
    h.commit_tx();
    h.end_block();
    send(&mut h, BOB, &drainDeferredWorkCall { marketId: MARKET_ID }.abi_encode());
    let s = sweeping.finish();
    assert_eq!(calls, V47_POSITION_END_CALLS);
    assert_eq!(storage::load_position(&mut h, ALICE, MARKET_ID).unwrap().amount, 0);
    assert_eq!(live(&mut h, ALICE), 0);
    assert!(trailing::is_empty(&mut h, MARKET_ID).unwrap());
    assert!(storage::load_algo_up_prices(&mut h, MARKET_ID).unwrap().is_empty());
    assert!(storage::load_algo_down_prices(&mut h, MARKET_ID).unwrap().is_empty());
    s
}

// ── v47: modifyOrder ───────────────────────────────────────────────────────────────────────────

/// Calls in [`v47_modify_order_swept`].
const V47_MODIFY_ORDER_CALLS: u64 = 16;

/// Every write of `modifyOrder`, swept in full on the standalone host: TP/SL changed in place; a
/// move within the queue, one that crosses and one that fills the order, each with the order taken
/// out first; the end of an order, which arms its legs; refusals after the order was taken out; and
/// the signed form, accepted and refused. A `Reject` after any write must revert the whole call
/// exactly — the order in its place again, whether the fault hit it on the way out or in — and a
/// `Fatal` discards exactly. The undo backstop's witness counts every one of those rejects and none
/// of the refusals.
#[test]
fn v47_modify_order() {
    let s = v47_modify_order_swept(Sweeping::start(1));
    report("v47 modifyOrder", &s);
    assert_covered("v47 modifyOrder", &s);
    assert_eq!((s.calls, s.swept), (V47_MODIFY_ORDER_CALLS, V47_MODIFY_ORDER_CALLS));
    assert!(s.kept_burn > 0, "no signed modify kept its burn through a rollback: {s:?}");
}

/// The scenario of [`v47_modify_order`] under `sweeping` (the write or the READ failpoint); returns
/// its totals. The world is [`super::undo_backstop::world`]'s (BOB's ask of 3 at `PRICE` and bid of
/// 2 at `PRICE − 100` resting), with the mark set to `PRICE` and an API key for ALICE.
fn v47_modify_order_swept(sweeping: Sweeping) -> Stats {
    use super::undo_backstop::{world, ALICE, BOB, GAS, MARKET_ID, PRICE};
    use crate::account::signing::{put, write_signed_header};
    use crate::storage;
    use ed25519_dalek::{Signer, SigningKey};
    use primitives::FixedBytes;
    use IPerpDex::*;

    const TP: u64 = PRICE + 1_000;
    const SL: u64 = PRICE - 1_000;
    let sk = SigningKey::from_bytes(&[0x7e; 32]);
    let mut h = world();
    storage::save_mark_price(&mut h, MARKET_ID, PRICE).unwrap();
    let key = crate::types::ApiKey::legacy(sk.verifying_key().to_bytes(), 0);
    storage::save_api_key(&mut h, ALICE, 0, key).unwrap();
    h.commit_tx();
    h.end_block();
    let (chain, now) = (h.chain_id, h.now);
    let _tripwire = crate::trading::tests::lock_tripwire_counter();
    let mut calls = 0;
    // One transaction (swept on copies first), its own block; returns its output.
    let mut send = |h: &mut InMemoryHost, caller: Address, input: &[u8], expect: Option<&str>| {
        calls += 1;
        maybe_sweep(h, caller, input, GAS);
        let is_modify = [modifyOrderCall::SELECTOR, modifyOrderSignedCall::SELECTOR]
            .contains(&effective_selector(input));
        if is_modify {
            assert_witnessed(h, caller, input, GAS);
        }
        let counted = crate::call::last_perp_write_then_revert().0;
        let out = run_perp_dex_call(input, GAS, caller, U256::ZERO, false, h)
            .unwrap_or_else(|e| panic!("hard failure {e:?}"));
        match expect {
            None => assert!(!out.reverted, "reverted: {}", revert_reason(&out)),
            Some(want) => assert_eq!(revert_reason(&out), want),
        }
        assert_eq!(crate::call::last_perp_write_then_revert().0, counted, "a refusal was counted");
        h.commit_tx();
        h.end_block();
        out
    };
    // ALICE's bid with TP/SL.
    let entry = |price: u64, quantity: u64| {
        placeOrderWithTpslCall {
            marketId: MARKET_ID,
            side: 0,
            price,
            quantity,
            orderType: 0,
            tif: 0,
            clientOrderId: FixedBytes::default(),
            flags: 0,
            tpTriggerPrice: TP,
            slTriggerPrice: SL,
        }
        .abi_encode()
    };
    // `price == 0` is a market order.
    let sell = |price: u64, quantity: u64| {
        placeOrderCall {
            marketId: MARKET_ID,
            side: 1,
            price,
            quantity,
            orderType: u8::from(price == 0),
            tif: 0,
            clientOrderId: FixedBytes::default(),
            flags: 0,
        }
        .abi_encode()
    };
    let out = send(&mut h, ALICE, &entry(PRICE - 50, 5), None);
    let id = placeOrderWithTpslCall::abi_decode_returns(&out.bytes).unwrap();
    let modify = |price: u64, total: u64, mode: u8, tp: u64, sl: u64| modifyOrderCall {
        orderId: id,
        price,
        totalQuantity: total,
        tpslMode: mode,
        tpTriggerPrice: tp,
        slTriggerPrice: sl,
    };
    let signed = |m: modifyOrderCall| {
        let mut msg = [0u8; 134];
        let mut c = write_signed_header(&mut msg, b"perpdex_v1_single_modify", chain);
        c = put(&mut msg, c, ALICE.as_slice());
        c = put(&mut msg, c, m.orderId.as_slice());
        c = put(&mut msg, c, &m.price.to_be_bytes());
        c = put(&mut msg, c, &m.totalQuantity.to_be_bytes());
        c = put(&mut msg, c, &[m.tpslMode]);
        c = put(&mut msg, c, &m.tpTriggerPrice.to_be_bytes());
        c = put(&mut msg, c, &m.slTriggerPrice.to_be_bytes());
        c = put(&mut msg, c, &now.to_be_bytes());
        c = put(&mut msg, c, &60u64.to_be_bytes());
        c = put(&mut msg, c, &[0]);
        assert_eq!(c, msg.len());
        modifyOrderSignedCall {
            account: ALICE,
            orderId: m.orderId,
            price: m.price,
            totalQuantity: m.totalQuantity,
            tpslMode: m.tpslMode,
            tpTriggerPrice: m.tpTriggerPrice,
            slTriggerPrice: m.slTriggerPrice,
            timestamp: now,
            recvWindow: 60,
            keyId: 0,
            signature: sk.sign(&msg).to_bytes().to_vec().into(),
        }
        .abi_encode()
    };

    send(&mut h, BOB, &sell(0, 2), None);
    // In place: one trigger less on the entry, then both again.
    send(&mut h, ALICE, &modify(PRICE - 50, 5, 1, 0, 0).abi_encode(), None);
    send(&mut h, ALICE, &modify(PRICE - 50, 5, 1, TP, 0).abi_encode(), None);
    // Behind BOB's bid, and refused from there: a price of 0, and a take-profit under the price.
    send(&mut h, ALICE, &modify(PRICE - 100, 6, 2, 0, SL - 100).abi_encode(), None);
    let zero = Some("placeOrder: limit order price must be > 0");
    send(&mut h, ALICE, &modify(0, 6, 0, 0, 0).abi_encode(), zero);
    let above = Some("placeOrderWithTpsl: take-profit trigger must be above the order price");
    send(&mut h, BOB, &signed(modify(TP, 6, 0, 0, 0)), above);
    // Signed, relayed by BOB: across his ask of 3, and one rests.
    send(&mut h, BOB, &signed(modify(PRICE, 6, 0, 0, 0)), None);
    let o = storage::load_order(&mut h, &id.0).unwrap().unwrap();
    assert_eq!((o.filled, o.quantity, o.attached.opened), (5, 6, 5));
    // Its end: the legs for all it opened, with a new stop-loss. An order that ends has no price.
    send(&mut h, ALICE, &modify(0, 5, 2, 0, SL).abi_encode(), None);
    // Another one, moved, filled in part and ended by a signed call; and one its move fills.
    let another = |h: &mut InMemoryHost, send: &mut dyn FnMut(&mut _, _, &[u8], _) -> PerpOutput| {
        let out = send(h, ALICE, &entry(PRICE - 200, 4), None);
        let id = placeOrderWithTpslCall::abi_decode_returns(&out.bytes).unwrap();
        move |price, total| modifyOrderCall { orderId: id, ..modify(price, total, 0, 0, 0) }
    };
    let second = another(&mut h, &mut send);
    send(&mut h, ALICE, &second(PRICE - 100, 4).abi_encode(), None);
    send(&mut h, BOB, &sell(PRICE - 100, 1), None);
    send(&mut h, BOB, &signed(second(PRICE, 1)), None);
    let third = another(&mut h, &mut send);
    send(&mut h, BOB, &sell(PRICE, 4), None);
    send(&mut h, ALICE, &third(PRICE, 4).abi_encode(), None);
    let s = sweeping.finish();
    assert_eq!(calls, V47_MODIFY_ORDER_CALLS);
    let mut legs = Vec::new();
    for leg in storage::load_user_algo_orders(&mut h, ALICE, MARKET_ID).unwrap() {
        let o = storage::load_order(&mut h, &leg).unwrap().unwrap();
        legs.push((o.trigger_price, o.quantity));
    }
    assert_eq!(legs, [(TP, 5), (SL, 5), (TP, 1), (SL, 1), (TP, 4), (SL, 4)]);
    s
}

/// The undo backstop's witness on one call (`call::record_backstop_rollback`), which must be told of
/// nothing but a refusal: a `Reject` after EACH of the call's writes is counted, whether it hits
/// `modifyOrder` while the order is taken out, in its placement or after it. (A sticky write is not
/// counted, as ever.)
fn assert_witnessed(h: &InMemoryHost, caller: Address, input: &[u8], gas: u64) {
    let _allow = crate::call::allow_backstop();
    let before = crate::call::last_perp_write_then_revert();
    let count = || crate::call::last_perp_write_then_revert().0;
    for k in 1.. {
        let mut trial = h.cloned();
        let (w0, s0, n0) =
            (trial.perp_write_count(), trial.perp_sticky_write_count(), count());
        let out = {
            let _armed = fault::arm(k, FaultKind::Reject);
            run_perp_dex_call(input, gas, caller, U256::ZERO, false, &mut trial).unwrap()
        };
        if !fault::take_tripped() {
            break;
        }
        let wrote = trial.perp_write_count() - w0 > trial.perp_sticky_write_count() - s0;
        if out.reverted {
            assert_eq!(count() - n0, u64::from(wrote), "write {k}: {}", revert_reason(&out));
        } else {
            assert!(!wrote || is_signed(effective_selector(input)), "write {k} was absorbed");
        }
    }
    use core::sync::atomic::Ordering::Relaxed;
    crate::call::PERP_WRITE_THEN_REVERT_COUNT.store(before.0, Relaxed);
    crate::call::LAST_WRITE_THEN_REVERT_SELECTOR.store(before.1, Relaxed);
}

// ── v44 V5b: the market-wide cancel ────────────────────────────────────────────────────────────

/// Calls in [`v44_market_cancel_selectors_swept`].
const V44_MARKET_CANCEL_CALLS: u64 = 9;

/// v44 V5b's selector, swept in full on the standalone host: BOB arms a reduce-only stop next to
/// his world ask and bid; ALICE lifts 1 of his ask, so BOB is short 1 and arms an ACTIVE and a
/// PENDING trailing BUY; `cancelMarketOrders` is refused on the open market (not halted) and from
/// a trader (the role), both write-free; the admin halts the market; `cancelMarketOrders` cancels
/// all five — the book walk, the trigger-level drain, the trailing drain (`trailing::drain_head`'s
/// queue and link unlinks, the meta, the pending level, price and `pend_front` writes), the summary
/// event, the `done` probe and the basis reset in one call — and a repeat finds the market done
/// and writes nothing. A `Reject` after any write must revert the whole call exactly (no per-item
/// checkpoint, Q45), a `Fatal` discard exactly.
#[test]
fn v44_market_cancel_selectors() {
    let s = v44_market_cancel_selectors_swept(Sweeping::start(1));
    report("v44 market cancel selectors", &s);
    assert_covered("v44 market cancel selectors", &s);
    assert_eq!((s.calls, s.swept), (V44_MARKET_CANCEL_CALLS, V44_MARKET_CANCEL_CALLS));
}

/// The scenario of [`v44_market_cancel_selectors`] under `sweeping` (the write or the READ
/// failpoint); returns its totals. The world is [`super::undo_backstop::world`]'s (BOB's ask of 3
/// at `PRICE` and bid of 2 at `PRICE − 100` resting), with the mark set to `PRICE`.
fn v44_market_cancel_selectors_swept(sweeping: Sweeping) -> Stats {
    use super::undo_backstop::{world, ADMIN, ALICE, BOB, GAS, MARKET_ID, PRICE};
    use crate::storage;
    use IPerpDex::*;

    let mut h = world();
    storage::save_mark_price(&mut h, MARKET_ID, PRICE).unwrap();
    h.commit_tx();
    h.end_block();
    let _tripwire = crate::trading::tests::lock_tripwire_counter();
    let mut calls = 0;
    // One transaction (swept on copies first), its own block; returns its writes and output.
    let mut send = |h: &mut InMemoryHost, caller: Address, input: &[u8], expect: Option<&str>| {
        calls += 1;
        maybe_sweep(h, caller, input, GAS);
        let writes = h.perp_write_count();
        let out = run_perp_dex_call(input, GAS, caller, U256::ZERO, false, h)
            .unwrap_or_else(|e| panic!("hard failure {e:?}"));
        match expect {
            None => assert!(!out.reverted, "reverted: {}", revert_reason(&out)),
            Some(want) => assert_eq!(revert_reason(&out), want),
        }
        let writes = h.perp_write_count() - writes;
        h.commit_tx();
        h.end_block();
        (writes, out)
    };
    let result = |out: &PerpOutput| {
        let r = cancelMarketOrdersCall::abi_decode_returns(&out.bytes).unwrap();
        (r.cancelledOrders, r.cancelledAlgoOrders, r.done)
    };
    let cancel = cancelMarketOrdersCall { marketId: MARKET_ID }.abi_encode();

    let stop = placeAlgoOrderCall {
        algoType: 0,
        marketId: MARKET_ID,
        side: 0,
        orderType: crate::types::AlgoOrderType::StopMarket as u8,
        triggerPrice: PRICE + 1_000,
        price: 0,
        quantity: 1,
        tif: 0,
        workingType: 0,
        clientAlgoId: primitives::FixedBytes::default(),
        flags: 1,
    };
    send(&mut h, BOB, &stop.abi_encode(), None);
    let lift = placeOrderCall {
        marketId: MARKET_ID,
        side: 0,
        price: PRICE,
        quantity: 1,
        orderType: 0,
        tif: 0,
        clientOrderId: primitives::FixedBytes::default(),
        flags: 0,
    };
    send(&mut h, ALICE, &lift.abi_encode(), None);
    // Callback 1% (`price` carries the callback bps): active now, and pending until the mark falls
    // to `PRICE − 1_000`.
    for trigger in [0, PRICE - 1_000] {
        let trail = placeAlgoOrderCall {
            orderType: crate::types::AlgoOrderType::TrailingStopMarket as u8,
            triggerPrice: trigger,
            price: 100,
            ..stop.clone()
        };
        send(&mut h, BOB, &trail.abi_encode(), None);
    }
    assert!(!crate::trading::algo::trailing::is_empty(&mut h, MARKET_ID).unwrap());
    let (writes, _) =
        send(&mut h, ADMIN, &cancel, Some("cancelMarketOrders: market is not halted"));
    assert_eq!(writes, 0);
    let role = Some("not authorised: caller is not admin or guardian");
    let (writes, _) = send(&mut h, ALICE, &cancel, role);
    assert_eq!(writes, 0);
    let halt = setMarketStatusCall { marketId: MARKET_ID, status: 2 };
    send(&mut h, ADMIN, &halt.abi_encode(), None);
    let (_, out) = send(&mut h, ADMIN, &cancel, None);
    assert_eq!(result(&out), (2, 3, true));
    assert!(crate::trading::algo::trailing::is_empty(&mut h, MARKET_ID).unwrap());
    let (writes, out) = send(&mut h, ADMIN, &cancel, None);
    assert_eq!((result(&out), writes), ((0, 0, true), 0), "done: a repeat writes nothing");
    let s = sweeping.finish();
    assert_eq!(calls, V44_MARKET_CANCEL_CALLS);
    assert!(!storage::has_open_orders(&mut h, BOB, MARKET_ID).unwrap());
    s
}

// ── The freeze round's limit and OI selectors (S2: the withdrawal limit, open interest) ─────────

/// Calls in [`freeze_limit_selectors_swept`].
const FREEZE_LIMIT_CALLS: u64 = 14;

/// The freeze round's D2 / D3 selectors, each swept in full on the standalone host:
/// `setWithdrawalLimit` (the one `wdlm` write), its getter, `getOpenInterest`, a `vaultWithdraw`
/// the limit admits (the ledger AND the window's record), one it refuses write-free, a trade whose
/// fills move the open interest (`save_position`'s `mhot` write — the new hooked write a
/// liquidation attempt meets too), the getter again, a `proposeVaultChange` and, under its
/// exemption (spec Q18: the window only tightens), a `vaultWithdraw` past the limit recorded
/// because the deposit's surplus covers it, a `vaultDeposit` NOT recorded (the `pvlt` read decides
/// it), a withdrawal recorded only as far as the remaining surplus covers it, and one with no
/// surplus left, UNRECORDED; then the getter in the exemption, and the limit lifted again. A
/// `Reject` after any write must revert the whole call exactly, a `Fatal` discard exactly.
#[test]
fn freeze_limit_selectors() {
    let s = freeze_limit_selectors_swept(Sweeping::start(1));
    report("freeze limit selectors", &s);
    assert_covered("freeze limit selectors", &s);
    assert_eq!((s.calls, s.swept), (FREEZE_LIMIT_CALLS, FREEZE_LIMIT_CALLS));
}

/// The scenario of [`freeze_limit_selectors`] under `sweeping` (the write or the READ failpoint);
/// returns its totals. The world is [`super::undo_backstop::world`]'s (the test vault set, ALICE
/// holding 1 USDC of spot — a deposit, recorded in the window this same hour, so the limit's net
/// outflow (spec §10 H1) stays 0 here and the refusal below is one withdrawal past the limit —
/// BOB's ask at `PRICE` resting).
fn freeze_limit_selectors_swept(sweeping: Sweeping) -> Stats {
    use super::test_vault::{
        vault_deposit_input, vault_withdraw_input, TEST_VAULT, TEST_VAULT_CODE,
    };
    use super::undo_backstop::{world, ADMIN, ALICE, GAS, MARKET_ID, PRICE};
    use crate::storage;
    use IPerpDex::*;
    const NEW_VAULT: Address = primitives::address!("5afe00000000000000000000000000000000beef");
    const LIMIT_REFUSAL: &str =
        "vaultWithdraw: exceeds the global 24h withdrawal limit, try again later";

    let mut h = world();
    h.set_code(NEW_VAULT, TEST_VAULT_CODE.to_vec());
    let _tripwire = crate::trading::tests::lock_tripwire_counter();
    let mut calls = 0;
    // One transaction (swept on copies first), its own block; returns its writes.
    let mut send = |h: &mut InMemoryHost, caller: Address, input: &[u8], expect: Option<&str>| {
        calls += 1;
        maybe_sweep(h, caller, input, GAS);
        let writes = h.perp_write_count();
        let out = run_perp_dex_call(input, GAS, caller, U256::ZERO, false, h)
            .unwrap_or_else(|e| panic!("hard failure {e:?}"));
        match expect {
            None => assert!(!out.reverted, "reverted: {}", revert_reason(&out)),
            Some(want) => assert_eq!(revert_reason(&out), want),
        }
        let writes = h.perp_write_count() - writes;
        h.commit_tx();
        h.end_block();
        writes
    };
    let wdlm = perp_core::keys::withdrawal_limit_key();

    let set = |limit| setWithdrawalLimitCall { limit }.abi_encode();
    assert_eq!(send(&mut h, ADMIN, &set(250_000), None), 1);
    assert_eq!(send(&mut h, ALICE, &getWithdrawalLimitCall {}.abi_encode(), None), 0);
    let oi = getOpenInterestCall { marketId: MARKET_ID }.abi_encode();
    assert_eq!(send(&mut h, ALICE, &oi, None), 0);
    // Admitted: the ledger and the record.
    let recorded = send(&mut h, TEST_VAULT, &vault_withdraw_input(ALICE, 200_000u64), None);
    assert!(h.committed.contains_key(&wdlm), "the window's record");
    // Refused by the limit (one withdrawal past it, the deposit's surplus notwithstanding): nothing
    // written.
    let refused = Some(LIMIT_REFUSAL);
    assert_eq!(send(&mut h, TEST_VAULT, &vault_withdraw_input(ALICE, 300_000u64), refused), 0);
    // A trade: ALICE takes one of BOB's asks — the open interest moves with her long.
    let buy = placeOrderCall {
        marketId: MARKET_ID,
        side: 0,
        price: PRICE,
        quantity: 1,
        orderType: 0,
        tif: 1,
        clientOrderId: primitives::FixedBytes::default(),
        flags: 0,
    };
    send(&mut h, ALICE, &buy.abi_encode(), None);
    assert_eq!(send(&mut h, ALICE, &oi, None), 0);
    // The exemption: a pending change lets the refused amount through — recorded, since the
    // deposit's surplus (0.8) covers it, so the credit cannot be spent again afterwards.
    let propose = proposeVaultChangeCall { newVault: NEW_VAULT }.abi_encode();
    send(&mut h, ADMIN, &propose, None);
    let covered = send(&mut h, TEST_VAULT, &vault_withdraw_input(ALICE, 300_000u64), None);
    assert_eq!(covered, recorded, "the surplus-covered part is recorded");
    // A deposit during the exemption is NOT recorded: the ledger's write alone.
    let deposit = send(&mut h, TEST_VAULT, &vault_deposit_input(ALICE, 2_000_000u64), None);
    assert_eq!(deposit + 1, recorded, "an exempted deposit writes no record");
    // 1 past a surplus of 0.5: the 0.5 recorded; then 0.5 with none left: unrecorded — one write
    // fewer, the record unmoved.
    let partial = send(&mut h, TEST_VAULT, &vault_withdraw_input(ALICE, 1_000_000u64), None);
    assert_eq!(partial, recorded);
    let record = h.committed.get(&wdlm).map(|(b, _)| b.clone()).expect("the window's record");
    let bare = send(&mut h, TEST_VAULT, &vault_withdraw_input(ALICE, 500_000u64), None);
    assert_eq!(bare + 1, recorded, "a withdrawal past the surplus writes no record");
    assert_eq!(h.committed.get(&wdlm).map(|(b, _)| b.clone()), Some(record));
    assert_eq!(send(&mut h, ALICE, &getWithdrawalLimitCall {}.abi_encode(), None), 0);
    assert_eq!(send(&mut h, ADMIN, &set(u128::MAX), None), 1);
    let s = sweeping.finish();
    assert_eq!(calls, FREEZE_LIMIT_CALLS);
    assert_eq!(storage::load_open_interest(&mut h, MARKET_ID).unwrap(), 1, "ALICE's long");
    let spot: U256 = storage::load_account(&mut h, ALICE).unwrap().usdc_balance.clone().into();
    assert_eq!(spot, U256::from(1_000_000u64), "1 USDC − 0.2 − 0.3 + 2 − 1 − 0.5 (exempted)");
    let w = storage::load_withdrawal_window(&mut h).unwrap();
    let recorded = (w.limit, w.withdrawn(h.now), w.deposited(h.now), w.used(h.now));
    assert_eq!(
        recorded,
        (u128::MAX, 1_000_000, 1_000_000, 0),
        "the admitted 0.2 and the 0.8 of surplus the exempt ones used up; not the exempt deposit"
    );
    s
}

// ── The vault change and the two-step admin ──────────────────────────────────────────────────

/// The vault-change and two-step-admin selectors — none of which a golden or a fixture reaches
/// past the admin handover — each swept in full on the standalone host: a proposal (the `pvlt`
/// write after the code-kind read), the getter, a REPLACING proposal (the old change read and
/// cancelled), a cancel and an empty cancel (no write), the withdrawal pause cancelling a pending
/// change (two writes: `gsts` and `pvlt`), an execution refused write-free while paused, the
/// resume, a fresh proposal, an execution refused write-free before its 72 hours, the execution
/// itself (the code-kind read, then `valt` and `pvlt`), and the handover (`transferAdmin`,
/// `getPendingAdmin`, `acceptAdmin`: `padm`, then `admn` and `padm`). A `Reject` after any write
/// must revert the whole call exactly, a `Fatal` discard exactly.
#[test]
fn vault_change_selectors() {
    let s = vault_change_selectors_swept(Sweeping::start(1));
    report("vault change selectors", &s);
    assert_covered("vault change selectors", &s);
    assert_eq!((s.calls, s.swept), (16, 16));
}

/// The scenario of [`vault_change_selectors`] under `sweeping` (the write or the READ failpoint);
/// returns its totals. The world (a market, ALICE and BOB funded, BOB's two orders resting, the
/// test vault's and the two candidate vaults' code deployed, NO vault set) is built before the
/// first swept call.
fn vault_change_selectors_swept(sweeping: Sweeping) -> Stats {
    use super::test_vault::{TEST_VAULT, TEST_VAULT_CODE};
    use super::undo_backstop::{world_before_vault, ADMIN, GAS};
    use crate::{storage, types::ADMIN_DELAY_SECS};
    use IPerpDex::*;

    const NEW_VAULT: Address = primitives::address!("5afe00000000000000000000000000000000beef");
    const OTHER_VAULT: Address = primitives::address!("5afe00000000000000000000000000000000f00d");
    const NEW_ADMIN: Address = primitives::address!("6666666666666666666666666666666666666666");

    let mut h = world_before_vault();
    h.set_code(NEW_VAULT, TEST_VAULT_CODE.to_vec());
    h.set_code(OTHER_VAULT, TEST_VAULT_CODE.to_vec());
    let _tripwire = crate::trading::tests::lock_tripwire_counter();
    // One transaction (swept on copies first), its own block; returns its writes, or `None` for a
    // refusal (`expect` its reason).
    let send = |h: &mut InMemoryHost, caller: Address, input: &[u8], expect: Option<&str>| {
        maybe_sweep(h, caller, input, GAS);
        let writes = h.perp_write_count();
        let out = run_perp_dex_call(input, GAS, caller, U256::ZERO, false, h)
            .unwrap_or_else(|e| panic!("hard failure {e:?}"));
        match expect {
            None => assert!(!out.reverted, "reverted: {}", revert_reason(&out)),
            Some(want) => assert_eq!(revert_reason(&out), want),
        }
        let writes = h.perp_write_count() - writes;
        h.commit_tx();
        h.end_block();
        writes
    };
    let propose = |v: Address| proposeVaultChangeCall { newVault: v }.abi_encode();
    let pause = |paused: bool| setWithdrawalsPausedCall { paused }.abi_encode();
    let execute = executeVaultChangeCall {}.abi_encode();

    assert_eq!(send(&mut h, ADMIN, &initVaultCall { vault: TEST_VAULT }.abi_encode(), None), 1);
    assert_eq!(send(&mut h, ADMIN, &propose(NEW_VAULT), None), 1);
    assert_eq!(send(&mut h, ADMIN, &getPendingVaultChangeCall {}.abi_encode(), None), 0);
    assert_eq!(send(&mut h, ADMIN, &propose(OTHER_VAULT), None), 1);
    assert_eq!(send(&mut h, ADMIN, &cancelVaultChangeCall {}.abi_encode(), None), 1);
    assert_eq!(send(&mut h, ADMIN, &cancelVaultChangeCall {}.abi_encode(), None), 0);
    assert_eq!(send(&mut h, ADMIN, &propose(NEW_VAULT), None), 1);
    assert_eq!(send(&mut h, ADMIN, &pause(true), None), 2);
    assert_eq!(storage::load_pending_vault_change(&mut h).unwrap(), None);
    let paused = Some("executeVaultChange: withdrawals are paused");
    assert_eq!(send(&mut h, TEST_VAULT, &execute, paused), 0);
    assert_eq!(send(&mut h, ADMIN, &pause(false), None), 1);
    assert_eq!(send(&mut h, ADMIN, &propose(NEW_VAULT), None), 1);
    let early = Some("executeVaultChange: the 72-hour delay has not passed");
    assert_eq!(send(&mut h, TEST_VAULT, &execute, early), 0);
    h.now += ADMIN_DELAY_SECS;
    assert_eq!(send(&mut h, TEST_VAULT, &execute, None), 2);
    assert_eq!(storage::load_vault(&mut h).unwrap(), NEW_VAULT);
    let nominate = transferAdminCall { newAdmin: NEW_ADMIN }.abi_encode();
    assert_eq!(send(&mut h, ADMIN, &nominate, None), 1);
    assert_eq!(send(&mut h, ADMIN, &getPendingAdminCall {}.abi_encode(), None), 0);
    assert_eq!(send(&mut h, NEW_ADMIN, &acceptAdminCall {}.abi_encode(), None), 2);
    let s = sweeping.finish();
    assert_eq!(storage::load_admin(&mut h).unwrap(), NEW_ADMIN);
    assert_eq!(storage::load_pending_admin(&mut h).unwrap(), None);
    assert_eq!(storage::load_pending_vault_change(&mut h).unwrap(), None);
    s
}

// ── The insurance fund: the signed fund and the 72-hour withdrawal ─────────────────────────────

/// The swept calls of [`insurance_fund_selectors`].
const INSURANCE_FUND_CALLS: u64 = 12;

/// The insurance-fund selectors (vault spec §8 "故障扫描", v0.4) — none of which a golden or a
/// fixture reaches with a NEGATIVE fund or a matured withdrawal — each swept in full on the
/// standalone host: `depositInsuranceFund` into a fund below zero (it fills the hole: the admin's
/// account and `infd`), a fresh proposal (`pifw`), the getter, a REPLACING proposal (the old one
/// read and cancelled), a cancel and an empty cancel (no write), a fresh proposal, an execution
/// refused write-free before its 72 hours, the execution itself (`infd`, `pifw` and the admin's
/// account), a proposal past the fund refused write-free, the getter on nothing pending, and a
/// deposit on a positive fund. A `Reject` after any write must revert the whole call exactly, a
/// `Fatal` discard exactly.
#[test]
fn insurance_fund_selectors() {
    let s = insurance_fund_selectors_swept(Sweeping::start(1));
    report("insurance fund selectors", &s);
    assert_covered("insurance fund selectors", &s);
    assert_eq!((s.calls, s.swept), (INSURANCE_FUND_CALLS, INSURANCE_FUND_CALLS));
}

/// The scenario of [`insurance_fund_selectors`] under `sweeping` (the write or the READ
/// failpoint); returns its totals. The world (a market, ALICE and BOB funded, BOB's two orders
/// resting, the test vault set, the admin's perp wallet funded and the fund at −$5) is built
/// before the first swept call.
fn insurance_fund_selectors_swept(sweeping: Sweeping) -> Stats {
    use super::undo_backstop::{world, ADMIN, GAS};
    use crate::{storage, types::ADMIN_DELAY_SECS};
    use IPerpDex::*;

    let mut h = world();
    storage::mutate_account(&mut h, ADMIN, |a| a.perp_wallet_balance = 100_000_000).unwrap();
    storage::save_insurance_fund(&mut h, -5_000_000).unwrap();
    h.commit_tx();
    h.end_block();
    let _tripwire = crate::trading::tests::lock_tripwire_counter();
    // One transaction (swept on copies first), its own block; returns its writes (`expect`: the
    // refusal's reason).
    let send = |h: &mut InMemoryHost, input: &[u8], expect: Option<&str>| {
        maybe_sweep(h, ADMIN, input, GAS);
        let writes = h.perp_write_count();
        let out = run_perp_dex_call(input, GAS, ADMIN, U256::ZERO, false, h)
            .unwrap_or_else(|e| panic!("hard failure {e:?}"));
        match expect {
            None => assert!(!out.reverted, "reverted: {}", revert_reason(&out)),
            Some(want) => assert_eq!(revert_reason(&out), want),
        }
        let writes = h.perp_write_count() - writes;
        h.commit_tx();
        h.end_block();
        writes
    };
    let deposit = |amount| depositInsuranceFundCall { amount }.abi_encode();
    let propose = |amount| proposeInsuranceFundWithdrawalCall { amount }.abi_encode();
    let cancel = cancelInsuranceFundWithdrawalCall {}.abi_encode();
    let execute = executeInsuranceFundWithdrawalCall {}.abi_encode();
    let pending = getPendingInsuranceFundWithdrawalCall {}.abi_encode();

    assert_eq!(send(&mut h, &deposit(10_000_000), None), 2);
    assert_eq!(storage::load_insurance_fund(&mut h).unwrap(), 5_000_000, "the hole filled first");
    assert_eq!(send(&mut h, &propose(1_000_000), None), 1);
    assert_eq!(send(&mut h, &pending, None), 0);
    assert_eq!(send(&mut h, &propose(2_000_000), None), 1);
    assert_eq!(send(&mut h, &cancel, None), 1);
    assert_eq!(send(&mut h, &cancel, None), 0);
    assert_eq!(send(&mut h, &propose(3_000_000), None), 1);
    let early = Some("executeInsuranceFundWithdrawal: the 72-hour delay has not passed");
    assert_eq!(send(&mut h, &execute, early), 0);
    h.now += ADMIN_DELAY_SECS;
    assert_eq!(send(&mut h, &execute, None), 3);
    assert_eq!(storage::load_insurance_fund(&mut h).unwrap(), 2_000_000);
    let past = Some("proposeInsuranceFundWithdrawal: amount exceeds fund balance");
    assert_eq!(send(&mut h, &propose(2_000_001), past), 0);
    assert_eq!(send(&mut h, &pending, None), 0);
    assert_eq!(send(&mut h, &deposit(1_000_000), None), 2);
    let s = sweeping.finish();
    assert_eq!(storage::load_insurance_fund(&mut h).unwrap(), 3_000_000);
    assert_eq!(storage::load_pending_if_withdrawal(&mut h).unwrap(), None);
    let admin = storage::load_account(&mut h, ADMIN).unwrap().perp_wallet_balance;
    assert_eq!(admin, 100_000_000 - 10_000_000 + 3_000_000 - 1_000_000);
    s
}

// ── The emergency stop's writes ──────────────────────────────────────────────────────────────

/// The emergency stop's selectors and the HALTED paths they open — none of which a golden or a
/// fixture reaches — each swept in full on the standalone host: `setGuardianAddress`;
/// `setGlobalStatus(2)`; a first HALTED `updateIndexPrice` on a funding-ON market with a running
/// epoch and a non-empty accumulator (the D4 forfeit writes the funding state and deletes the
/// accumulator, beside the index, its window-basis history and the index-mode state), a second
/// halted push (the index side alone) and a halted `updateIndexPriceFromBook` (the stored index
/// re-recorded, the mode state not rewritten); `setWithdrawalsPaused` both ways;
/// `setGlobalStatus(0)` (the global blob DELETED); `setMarketStatus` both ways, between them a
/// first halted push on the EWMA basis (the forfeit again, no history write, the basis stepped but
/// not stored); and a cross episode started by market 1's tick that SKIPS halted market 2's leg
/// (market 2's own status thrown first). A `Reject` after any of their writes must revert the
/// whole call exactly, a `Fatal` discard exactly, and the episode's faults be absorbed as the
/// candidate's exact skip.
#[test]
fn emergency_stop_selectors() {
    let s = emergency_stop_selectors_swept(Sweeping::start(1));
    report("emergency stop selectors", &s);
    assert_covered("emergency stop selectors", &s);
    assert_eq!((s.calls, s.swept), (13, 13));
    assert!(s.fatal_in_item.liquidation > 0, "no fault landed inside the episode: {s:?}");
}

/// The scenario of [`emergency_stop_selectors`] under `sweeping` (the write or the READ
/// failpoint); returns its totals. The fixture — funding on market 1, a second market, ALICE's
/// cross longs in both, the first prices — is set up before the first swept call (not swept: the
/// fixtures sweep plain pushes and placements), and so is each normal push between the halts.
fn emergency_stop_selectors_swept(sweeping: Sweeping) -> Stats {
    use super::undo_backstop::{world, ADMIN, ALICE, BOB, GAS, MARKET_ID, PRICE};
    use crate::storage;
    use crate::types::{PremiumIndexAccumulator, BASIS_MODE_EWMA};
    use IPerpDex::*;

    const GUARDIAN: Address = Address::repeat_byte(0x9a);
    const M2: u64 = 2;
    const HALTED: u8 = crate::types::TRADING_STATUS_HALTED;

    let mut h = world();
    let market = storage::load_market_ref(&mut h, MARKET_ID).unwrap().unwrap();
    let mut second = (*market).clone();
    second.market_id = M2;
    storage::save_market(&mut h, &second).unwrap();
    h.commit_tx();
    h.end_block();

    let _tripwire = crate::trading::tests::lock_tripwire_counter();
    // One transaction (swept on copies first when `sweep`), its own block; returns its writes.
    let send = |h: &mut InMemoryHost, caller: Address, input: &[u8], sweep: bool| -> u64 {
        if sweep {
            maybe_sweep(h, caller, input, GAS);
        }
        let writes = h.perp_write_count();
        let out = run_perp_dex_call(input, GAS, caller, U256::ZERO, false, h)
            .unwrap_or_else(|e| panic!("hard failure {e:?}"));
        assert!(!out.reverted, "reverted: {}", revert_reason(&out));
        let writes = h.perp_write_count() - writes;
        h.commit_tx();
        h.end_block();
        writes
    };
    // An oracle push on `m` one price interval later (the clock moves with it).
    let push = |h: &mut InMemoryHost, m: u64, price: u64, sweep: bool| -> u64 {
        h.now += 15;
        let input =
            updateIndexPriceCall { marketId: m, indexPrice: price, timestamp: h.now }.abi_encode();
        send(h, ADMIN, &input, sweep)
    };
    let order = |m: u64, side: u8, qty: u64| {
        placeOrderCall {
            marketId: m,
            side,
            price: PRICE,
            quantity: qty,
            orderType: 0,
            tif: 0,
            clientOrderId: Default::default(),
            flags: 0,
        }
        .abi_encode()
    };
    let clock = |h: &mut InMemoryHost| {
        let f = storage::load_funding_state(h, MARKET_ID).unwrap();
        let a = storage::load_premium_accumulator(h, MARKET_ID).unwrap();
        (f.next_funding_ts, a == PremiumIndexAccumulator::default())
    };
    let set_market = |m: u64, status: u8| setMarketStatusCall { marketId: m, status }.abi_encode();
    let set_global = |status: u8| setGlobalStatusCall { status }.abi_encode();

    // ── Not swept: funding on market 1 (60 s epochs), both markets priced, ALICE long 3 in each
    // (CROSSED, the default) against BOB, whose other order (the bid) is cancelled so no book is
    // left to absorb a liquidation close; a second push of market 1 (two samples in its epoch).
    let funding_on = updateMarketCall {
        marketId: MARKET_ID,
        tickSize: market.tick_size,
        stepSize: market.step_size,
        minQuantity: market.min_quantity,
        maxQuantity: market.max_quantity,
        maxPrice: market.max_price,
        priceUpdateInterval: market.price_update_interval,
        fundingInterval: 60,
        interestRate: 0,
        liquidationFeeRateBps: market.liquidation_fee_rate_bps,
        priceBandBps: market.price_band_bps,
    }
    .abi_encode();
    send(&mut h, ADMIN, &funding_on, false);
    push(&mut h, MARKET_ID, PRICE, false);
    push(&mut h, M2, PRICE, false);
    send(&mut h, ALICE, &order(MARKET_ID, 0, 3), false);
    let bid = storage::load_buy_orders(&mut h, BOB, MARKET_ID).unwrap()[0].order_id;
    let cancel = cancelOrderCall { orderId: bid.into(), marketId: MARKET_ID }.abi_encode();
    send(&mut h, BOB, &cancel, false);
    send(&mut h, BOB, &order(M2, 1, 3), false);
    send(&mut h, ALICE, &order(M2, 0, 3), false);
    for m in [MARKET_ID, M2] {
        assert_eq!(storage::load_position(&mut h, ALICE, m).unwrap().amount, 3, "market {m}");
    }
    push(&mut h, MARKET_ID, PRICE, false);
    let (next, empty) = clock(&mut h);
    assert!(next != 0 && !empty, "an epoch runs with samples");

    // ── The switches, and the GLOBAL halt on the window basis ──
    let guardian = setGuardianAddressCall { guardian: GUARDIAN }.abi_encode();
    assert_eq!(send(&mut h, ADMIN, &guardian, true), 1);
    assert_eq!(send(&mut h, GUARDIAN, &set_global(HALTED), true), 1);
    // The first halted push: the index, its history, the mode, the forfeit (funding + the
    // accumulator deleted).
    assert_eq!(push(&mut h, MARKET_ID, PRICE + 1_000, true), 5);
    assert_eq!(clock(&mut h), (0, true), "the epoch forfeited");
    let s = storage::load_index_price_state(&mut h, MARKET_ID).unwrap();
    assert_eq!((s.index_price, s.mark_lag), (PRICE + 1_000, 15), "the index moved, the mark not");
    // A second one: the index side alone.
    assert_eq!(push(&mut h, MARKET_ID, PRICE + 2_000, true), 3);
    // The book selector: the STORED index re-recorded (its history), the mode not rewritten.
    h.now += 15;
    let from_book = updateIndexPriceFromBookCall { marketId: MARKET_ID }.abi_encode();
    assert_eq!(send(&mut h, ADMIN, &from_book, true), 2);
    let s = storage::load_index_price_state(&mut h, MARKET_ID).unwrap();
    assert_eq!((s.index_price, s.mark_lag), (PRICE + 2_000, 45));
    let pause = |paused: bool| setWithdrawalsPausedCall { paused }.abi_encode();
    assert_eq!(send(&mut h, GUARDIAN, &pause(true), true), 1);
    assert_eq!(send(&mut h, GUARDIAN, &pause(false), true), 1);
    assert_eq!(send(&mut h, GUARDIAN, &set_global(0), true), 1);
    assert!(
        storage::load_blob(&mut h, perp_core::keys::global_status_key()).unwrap().is_empty(),
        "the global blob is deleted"
    );

    // ── Market 1's OWN halt on the EWMA basis (a fresh epoch running again first, not swept) ──
    push(&mut h, MARKET_ID, PRICE, false);
    assert!(!clock(&mut h).1, "a fresh epoch with its first sample");
    let ewma = setBasisModeCall { marketId: MARKET_ID, mode: BASIS_MODE_EWMA }.abi_encode();
    send(&mut h, ADMIN, &ewma, false);
    assert_eq!(send(&mut h, GUARDIAN, &set_market(MARKET_ID, HALTED), true), 1);
    // The index, the mode, the forfeit — no history (EWMA basis), the basis not stored.
    assert_eq!(push(&mut h, MARKET_ID, PRICE, true), 4);
    assert_eq!(clock(&mut h), (0, true), "the epoch forfeited");
    assert_eq!(send(&mut h, ADMIN, &set_market(MARKET_ID, 0), true), 1);

    // ── A cross episode that skips a HALTED leg ──
    // Not swept: both markets priced again (market 2's mark fresh, so ONLY its halt — not the
    // stale-mark guard — can skip its leg below), ALICE's wallet cut to $0.005 (healthy at $500
    // marks).
    push(&mut h, MARKET_ID, PRICE, false);
    push(&mut h, M2, PRICE, false);
    storage::mutate_account(&mut h, ALICE, |a| a.perp_wallet_balance = 5_000).unwrap();
    h.commit_tx();
    h.end_block();
    send(&mut h, GUARDIAN, &set_market(M2, HALTED), true);
    let m2 = storage::load_index_price_state(&mut h, M2).unwrap();
    assert!(h.now + 15 - m2.mark_ts() < 45, "market 2's mark is fresh at the episode: not stale");
    // Market 1 halves: ALICE is below cross maintenance; the episode closes market 1 (ADL against
    // BOB, at the mark — market 2's leg is unpriced) and skips halted market 2.
    push(&mut h, MARKET_ID, PRICE / 2, true);
    let s = sweeping.finish();
    assert_eq!(storage::load_position(&mut h, ALICE, MARKET_ID).unwrap().amount, 0);
    assert_eq!(storage::load_position(&mut h, ALICE, M2).unwrap().amount, 3, "the halted leg");
    assert!(storage::load_account(&mut h, ALICE).unwrap().in_liquidation(), "the episode waits");
    s
}
