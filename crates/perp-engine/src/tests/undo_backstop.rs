//! The call shell's undo backstop on the standalone host ([`InMemoryHost`]).
//!
//! A host-level failpoint ([`Faulty`]) fails the `n`-th fallible host access of ONE call — a byte
//! or decoded cold read, or a code-kind read (`initVault`) — for every `n` the call reaches, once
//! as a `Reject` and once as a `Fatal`. Whatever the call had written by then, the outcome must be
//! exact:
//!
//! * a `Reject` → a reverted call, and the host (the block's whole perp delta on both tiers, the
//!   log stream, the batch working set) is exactly what it was;
//! * a `Fatal` → `Err(Fatal)` (never swallowed — no `Fatal` is ever absorbed, T4 P0), the host
//!   exactly what it was even before the transaction is discarded, and still after `discard_tx`;
//! * in both cases the transaction CONTINUES identically: the same call, un-armed, on the trial
//!   host and on an untouched copy gives the same output, logs and state.
//!
//! Batch selectors may also absorb an injected `Reject` — but only as a write-clean per-item
//! `Rejected` (a fault at a read BEFORE the item's first write), so `Ok(!reverted)` is accepted
//! there and only there, with exactly the status records that contract gives
//! ([`assert_batch_absorbed`]). One after the item's first write reverts the whole call (T4).
//!
//! The InMemoryHost unit test at the top pins the host's own checkpoint semantics (every tier,
//! nesting, sticky writes, the tx boundaries) without the engine.

use std::sync::Arc;

use alloy_sol_types::SolCall;
use context_interface::journaled_state::PerpBlob;
use perp_core::{error::perp_err, typed_store::TypedPerpStore};
use primitives::{address, Address, FixedBytes, Log, B256, U256};

use crate::{
    host::{CodeKind, InMemoryHost, MemCheckpoint, PerpHost},
    interface::IPerpDex::{
        asSubAccountCall, batchPlaceOrdersCall, createSubAccountCall, initVaultCall,
        placeOrderCall, PlaceItem,
    },
    run_perp_dex_call, storage,
    tests::test_vault::{
        set_test_vault_code, vault_deposit_input, vault_withdraw_input, TEST_VAULT,
    },
    types::{AccountUpdateReason, MarginTiers, Market},
    PerpError, PerpOutput,
};

pub(super) const ADMIN: Address = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
pub(super) const ALICE: Address = address!("2000000000000000000000000000000000000001");
pub(super) const BOB: Address = address!("2000000000000000000000000000000000000002");
pub(super) const MARKET_ID: u64 = 1;
pub(super) const PRICE: u64 = 50_000;
pub(super) const GAS: u64 = 30_000_000;

fn k(n: u8) -> B256 {
    B256::repeat_byte(n)
}

// ── InMemoryHost's own checkpoint semantics ─────────────────────────────────────────────────────

#[test]
fn in_memory_host_checkpoints_roll_back_every_tier() {
    use context_interface::journaled_state::PerpStore;

    let mut h = InMemoryHost::new(1);
    h.perp_store(k(1), vec![1]);
    h.live().note_account_to_settle(ALICE, 1);
    h.commit_tx();
    let delta_before = h.clone().end_block();

    let outer = h.checkpoint();
    h.perp_store(k(1), vec![2]);
    h.perp_store(k(2), vec![2]);
    h.log(Log::default());
    let inner = h.checkpoint();
    h.perp_store_sticky(k(3), vec![3]);
    h.perp_store(k(4), vec![4]);
    h.live().note_account_to_settle(BOB, 2);
    h.log(Log::default());
    h.checkpoint_revert(inner);
    assert_eq!(h.overlay.get(&k(3)), Some(&[3u8][..]), "the sticky write survives");
    assert_eq!(h.overlay.get(&k(4)), None);
    assert_eq!(h.logs.len(), 1);
    h.checkpoint_revert(outer);
    assert_eq!(h.overlay.get(&k(1)), Some(&[1u8][..]));
    assert_eq!(h.overlay.get(&k(2)), None, "a key new since the checkpoint falls through again");
    assert_eq!(h.overlay.get(&k(3)), Some(&[3u8][..]), "… and across the outer revert too");
    assert!(h.logs.is_empty());
    let writes = h.perp_write_count();

    // discard_tx drops the sticky write too, and is idempotent.
    h.discard_tx();
    h.discard_tx();
    assert_eq!(h.overlay.get(&k(3)), None);
    let mut c = h.clone();
    assert_eq!(c.end_block(), delta_before, "nothing of the discarded tx is left");
    assert_eq!(h.perp_undo_len(), 0);
    assert_eq!(h.perp_write_count(), writes, "rollbacks never decrement the write count");

    // commit_tx keeps a tx's writes out of reach of a later discard.
    h.perp_store_sticky(k(5), vec![5]);
    h.live().note_account_to_settle(BOB, 3);
    h.commit_tx();
    h.discard_tx();
    assert_eq!(h.overlay.get(&k(5)), Some(&[5u8][..]));
    assert_eq!(PerpStore::undo_len(&h.live), 0);
}

/// `discard_tx` alone undoes the whole transaction on every tier: here nothing was reverted
/// first, and the writes sit in a COMMITTED frame plus outside any frame — the shape a call that
/// succeeded leaves when the handler then fails the transaction (a post-execution error).
#[test]
fn in_memory_host_discard_tx_undoes_committed_frames_on_every_tier() {
    let mut h = InMemoryHost::new(1);
    fund(&mut h, ALICE, 1_000);
    h.perp_store(k(1), vec![1]);
    h.log(Log::default());
    h.commit_tx();
    let delta_before = h.clone().end_block();
    let logs_before = h.logs.clone();
    let alice_before = storage::load_account(&mut h, ALICE).unwrap();

    let cp = h.checkpoint();
    fund(&mut h, ALICE, 500);
    fund(&mut h, BOB, 7);
    h.perp_store(k(1), vec![2]);
    h.perp_store(k(2), vec![2]);
    h.log(Log::default());
    h.checkpoint_commit();
    let _ = cp;
    fund(&mut h, ALICE, 1);
    h.log(Log::default());
    assert!(h.perp_undo_len() > 0);

    h.discard_tx();
    assert_eq!(h.clone().end_block(), delta_before, "a typed or byte write of the tx is left");
    assert_eq!(h.logs, logs_before, "a log of the tx is left");
    assert_eq!(storage::load_account(&mut h, ALICE).unwrap(), alice_before);
    assert_eq!(storage::load_account(&mut h, BOB).unwrap().perp_wallet_balance, 0);
    assert_eq!(h.perp_undo_len(), 0);
}

/// A checkpoint opens a typed-store epoch: a key written BEFORE it in the same transaction and
/// again after it is recorded again, so a revert to the checkpoint gives back the first write
/// (without the new epoch the second write would be deduplicated against the first's record and
/// survive the revert).
#[test]
fn in_memory_host_checkpoint_restores_a_key_written_on_both_sides() {
    let mut h = InMemoryHost::new(1);
    h.commit_tx();
    fund(&mut h, ALICE, 1_000);
    let first = storage::load_account(&mut h, ALICE).unwrap();
    let cp = h.checkpoint();
    fund(&mut h, ALICE, 500);
    assert_ne!(storage::load_account(&mut h, ALICE).unwrap(), first);
    h.checkpoint_revert(cp);
    assert_eq!(storage::load_account(&mut h, ALICE).unwrap(), first);
}

// ── The failpoint host ──────────────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Reject,
    Fatal,
}

/// What the call had done when the failpoint fired.
#[derive(Clone, Copy, Debug)]
struct Trip {
    /// A batch working set was attached.
    attached: bool,
    /// The call had written perp state.
    wrote: bool,
}

/// An [`InMemoryHost`] whose `at`-th fallible host access fails with `kind` — every access, or
/// only those of one key ([`Faulty::only`]). It also counts the checkpoints opened on it.
pub(super) struct Faulty {
    pub(super) inner: InMemoryHost,
    arm: Option<(u64, Kind)>,
    /// `Some(key)`: only the byte / decoded reads of `key` count (and can fail).
    only_key: Option<B256>,
    hits: u64,
    writes_at_arm: u64,
    trip: Option<Trip>,
    /// `checkpoint()` calls so far.
    pub(super) checkpoints: u64,
}

impl Faulty {
    pub(super) fn new(inner: InMemoryHost, at: u64, kind: Kind) -> Self {
        let writes_at_arm = inner.perp_write_count();
        Self {
            inner,
            arm: Some((at, kind)),
            only_key: None,
            hits: 0,
            writes_at_arm,
            trip: None,
            checkpoints: 0,
        }
    }

    /// Never fails; counts checkpoints.
    pub(super) fn passive(inner: InMemoryHost) -> Self {
        let mut f = Self::new(inner, 1, Kind::Reject);
        f.arm = None;
        f
    }

    /// Only `key`'s reads count toward `at` (and fail).
    pub(super) fn only(mut self, key: B256) -> Self {
        self.only_key = Some(key);
        self
    }

    /// The failpoint fired.
    pub(super) fn tripped(&self) -> bool {
        self.trip.is_some()
    }

    fn hit_key(&mut self, key: Option<B256>) -> Result<(), PerpError> {
        if self.only_key.is_some() && self.only_key != key {
            return Ok(());
        }
        self.hit()
    }

    fn hit(&mut self) -> Result<(), PerpError> {
        self.hits += 1;
        match self.arm {
            Some((at, kind)) if self.hits == at => {
                self.arm = None;
                self.trip = Some(Trip {
                    attached: self.inner.live.batch_attached(),
                    wrote: self.inner.perp_write_count() != self.writes_at_arm,
                });
                Err(match kind {
                    Kind::Reject => perp_err("perpdex: fault-inject"),
                    Kind::Fatal => PerpError::Fatal("fault-inject".into()),
                })
            }
            _ => Ok(()),
        }
    }
}

impl PerpHost for Faulty {
    type Checkpoint = MemCheckpoint;

    fn live(&mut self) -> &mut TypedPerpStore {
        self.inner.live()
    }
    fn perp_load(&mut self, key: B256) -> Result<Vec<u8>, PerpError> {
        self.hit_key(Some(key))?;
        self.inner.perp_load(key)
    }
    fn perp_store(&mut self, key: B256, value: Vec<u8>) {
        self.inner.perp_store(key, value)
    }
    fn perp_store_sticky(&mut self, key: B256, value: Vec<u8>) {
        self.inner.perp_store_sticky(key, value)
    }
    fn perp_load_arc(&mut self, key: B256) -> Result<Option<Arc<PerpBlob>>, PerpError> {
        self.hit_key(Some(key))?;
        self.inner.perp_load_arc(key)
    }
    fn log(&mut self, log: Log) {
        self.inner.log(log)
    }
    fn timestamp(&self) -> u64 {
        self.inner.timestamp()
    }
    fn chain_id(&self) -> u64 {
        self.inner.chain_id()
    }
    fn code_kind(&mut self, addr: Address) -> Result<CodeKind, PerpError> {
        self.hit_key(None)?;
        self.inner.code_kind(addr)
    }
    fn checkpoint(&mut self) -> MemCheckpoint {
        self.checkpoints += 1;
        self.inner.checkpoint()
    }
    fn checkpoint_commit(&mut self) {
        self.inner.checkpoint_commit()
    }
    fn checkpoint_revert(&mut self, cp: MemCheckpoint) {
        self.inner.checkpoint_revert(cp)
    }
    fn perp_write_count(&self) -> u64 {
        self.inner.perp_write_count()
    }
    fn perp_sticky_write_count(&self) -> u64 {
        self.inner.perp_sticky_write_count()
    }
    fn perp_undo_len(&self) -> usize {
        self.inner.perp_undo_len()
    }
    fn call_depth(&self) -> usize {
        self.inner.call_depth()
    }

    fn call_target(&self) -> Option<Address> {
        self.inner.call_target()
    }
}

/// Everything a failed call must leave untouched.
#[derive(Debug, PartialEq)]
pub(super) struct Print {
    /// The block's net perp delta so far (both tiers), sorted.
    delta: Vec<(B256, Vec<u8>)>,
    logs: Vec<Log>,
    attached: bool,
}

pub(super) fn print(h: &InMemoryHost) -> Print {
    let mut delta: Vec<_> = h.clone().end_block().into_iter().map(|(k, e)| (k, e.bytes)).collect();
    delta.sort();
    Print { delta, logs: h.logs.clone(), attached: h.live.batch_attached() }
}

/// A batch's status records, `(tag, orderId, reason)` in item order (every batch selector returns
/// the one `bytes statuses` blob).
pub(super) fn batch_statuses(out: &PerpOutput) -> Vec<(u8, [u8; 32], u8)> {
    use crate::batch::BATCH_STATUS_RECORD_LEN;
    let blob = batchPlaceOrdersCall::abi_decode_returns(&out.bytes)
        .expect("a batch call returns its status blob");
    assert_eq!(blob.len() % BATCH_STATUS_RECORD_LEN, 0, "a ragged status blob");
    blob.chunks(BATCH_STATUS_RECORD_LEN)
        .map(|r| (r[0], r[1..33].try_into().unwrap(), r[33]))
        .collect()
}

/// An injected `Reject` a batch absorbed (`batch::drive_batch`), against the un-armed
/// `reference`: the only absorption the batch contract has left (T4) is a write-clean per-item
/// `Rejected` — every item before the faulted one reports exactly what it did there, and the
/// faulted one is `Rejected` with the injected error's reason (`Other`: it is in no reason table).
/// No record need differ from the reference — the faulted item may have been rejected there too,
/// with reason `Other`. (A fault after the item's first write reverts the whole call instead.)
pub(super) fn assert_batch_absorbed(what: &str, out: &PerpOutput, reference: &PerpOutput) {
    use crate::batch::{PerpBatchReason, PerpBatchTag};
    let (got, want) = (batch_statuses(out), batch_statuses(reference));
    assert_eq!(got.len(), want.len(), "{what}: the status blob lost its index alignment");
    if let Some(at) = got.iter().zip(&want).position(|(g, w)| g != w) {
        assert_eq!(
            (got[at].0, got[at].2),
            (PerpBatchTag::Rejected as u8, PerpBatchReason::Other as u8),
            "{what}: the first item off the reference is not the faulted one, rejected: {got:?}"
        );
    }
}

/// One un-armed call as its own transaction: the output and the call's logs.
pub(super) fn tx(h: &mut InMemoryHost, caller: Address, input: &[u8]) -> (PerpOutput, Vec<Log>) {
    let n = h.logs.len();
    let out = run_perp_dex_call(input, GAS, caller, U256::ZERO, false, h)
        .unwrap_or_else(|e| panic!("hard failure: {e:?}"));
    let logs = h.logs[n..].to_vec();
    h.commit_tx();
    (out, logs)
}

#[derive(Debug, Default)]
struct Stats {
    trips: u32,
    /// Trips after the call had written perp state (the backstop had work to do).
    after_writes: u32,
    /// Fatal trips with an attached batch working set that the call had already written.
    fatal_mid_batch: u32,
    /// Reject trips with an attached batch working set that reverted the WHOLE call (T4): a fault
    /// after an item's first write.
    reject_mid_batch: u32,
    /// Faults the call absorbed (a batch's write-clean per-item reject, or a read the call's
    /// result does not depend on).
    absorbed: u32,
}

/// Sweeps every host access of `caller`'s call `input` on `base`, with both kinds (module docs).
fn sweep(base: &InMemoryHost, caller: Address, input: &[u8], batch: bool) -> Stats {
    let mut base = base.clone();
    base.commit_tx();
    let pre = print(&base);
    let mut reference = base.clone();
    let (ref_out, ref_logs) = tx(&mut reference, caller, input);
    assert!(!ref_out.reverted, "the un-armed call must succeed");
    let ref_print = print(&reference);

    let mut stats = Stats::default();
    for kind in [Kind::Reject, Kind::Fatal] {
        for at in 1u64.. {
            assert!(at < 10_000, "runaway sweep");
            let mut trial = Faulty::new(base.clone(), at, kind);
            let out = run_perp_dex_call(input, GAS, caller, U256::ZERO, false, &mut trial);
            let Some(trip) = trial.trip else {
                // `at` is past the call's last host access.
                assert_eq!(trial.hits, at - 1);
                break;
            };
            stats.trips += 1;
            stats.after_writes += trip.wrote as u32;
            let mut h = trial.inner;
            let what = format!("{kind:?} at host access {at} ({trip:?})");
            match (kind, out) {
                (Kind::Reject, Ok(o)) if o.reverted => {
                    // Inside the item loop: only a fault after an item's first write reverts.
                    stats.reject_mid_batch += trip.attached as u32;
                    assert!(!h.live.batch_attached(), "{what}: the working set is still attached");
                    assert_eq!(print(&h), pre, "{what}: the reverted call left a trace");
                }
                (Kind::Reject, Ok(o)) if !o.reverted => {
                    // Absorbed — a `Reject` only: `Fatal` is caught nowhere (T4 P0), so a
                    // swallowed one lands in the unexpected-outcome arm below. A batch may absorb
                    // an injected REJECT by its own contract — a write-clean per-item reject only
                    // (`assert_batch_absorbed`). Anything else may only be a read the call's result
                    // does not depend on — today exactly one: the debug-build cross-check in
                    // `margin::view::index_account_wallet_balances` (its `Reject` guard around
                    // `index_account_scalars(..)`, compiled out in release; it re-raises a
                    // `Fatal`) — and then the call must be EXACTLY the un-armed one.
                    stats.absorbed += 1;
                    let logs = h.logs[base.logs.len()..].to_vec();
                    h.commit_tx();
                    if batch {
                        assert_batch_absorbed(&what, &o, &ref_out);
                    } else {
                        assert_eq!(o, ref_out, "{what}: an absorbed fault changed the output");
                        assert_eq!(logs, ref_logs, "{what}: an absorbed fault changed the logs");
                        assert_eq!(print(&h), ref_print, "{what}: an absorbed fault moved state");
                    }
                    continue;
                }
                (Kind::Fatal, Err(PerpError::Fatal(_))) => {
                    stats.fatal_mid_batch += (trip.attached && trip.wrote) as u32;
                    assert!(!h.live.batch_attached(), "{what}: the working set is still attached");
                    assert_eq!(print(&h), pre, "{what}: the shell's revert left a trace");
                    h.discard_tx();
                    assert_eq!(print(&h), pre, "{what}: discard_tx moved state");
                }
                (_, other) => panic!("{what}: unexpected outcome {other:?}"),
            }
            // The transaction continues identically.
            h.commit_tx();
            let (out, logs) = tx(&mut h, caller, input);
            assert_eq!(out, ref_out, "{what}: the continuation's output differs");
            assert_eq!(logs, ref_logs, "{what}: the continuation's logs differ");
            assert_eq!(print(&h), ref_print, "{what}: the continuation's state differs");
        }
    }
    stats
}

// ── The world ───────────────────────────────────────────────────────────────────────────────────

fn market() -> Market {
    Market {
        market_id: MARKET_ID,
        base_decimals: 5,
        price_decimals: 2,
        tick_size: 10,
        step_size: 1,
        min_quantity: 1,
        max_quantity: 100_000_000,
        max_price: 1_000_000_000,
        price_update_interval: 15,
        status: 0,
        funding_interval: 0,
        interest_rate: 0,
        liquidation_fee_rate_bps: 0,
        // The widest band `updateMarket` accepts (v44 V2a: ±50%; it used to be 1_000_000,
        // disabled), which the fault sweep's market selectors re-send. Every fill here is within
        // 2% of `PRICE`.
        price_band_bps: crate::math::MAX_PRICE_BAND_BPS,
        mark_price: 0,
        tiers: MarginTiers::default(),
        basis_mode: 0,
        deferred_work: 0,
        cumulative_funding_index: 0,
        maker_fee_ppm: 0,
        taker_fee_ppm: 0,
        min_notional: 0,
        mark_ts: 0,
    }
}

fn fund(h: &mut InMemoryHost, user: Address, amount: u64) {
    let mut acc = storage::load_account(h, user).unwrap();
    acc.credit_perp(amount).unwrap();
    storage::save_account(h, user, acc, AccountUpdateReason::Adjustment).unwrap();
}

fn place_input(side: u8, price: u64, qty: u64) -> Vec<u8> {
    placeOrderCall {
        marketId: MARKET_ID,
        side,
        price,
        quantity: qty,
        orderType: 0,
        tif: 0,
        clientOrderId: FixedBytes::default(),
        flags: 0,
    }
    .abi_encode()
}

pub(super) fn item(side: u8, price: u64, qty: u64) -> PlaceItem {
    PlaceItem {
        marketId: MARKET_ID,
        side,
        price,
        quantity: qty,
        orderType: 0,
        tif: 0,
        clientOrderId: FixedBytes::default(),
        flags: 0,
    }
}

/// A market with a resting BOB ask at `PRICE` and a BOB bid below it, ALICE and BOB funded in
/// their perp wallets — no custody vault yet, the block still open.
fn world_base() -> InMemoryHost {
    let mut h = InMemoryHost::new(1_700_000_000);
    storage::save_admin(&mut h, ADMIN).unwrap();
    // Oracle-only price pushes (v44 V2b): the admin is this fixture's oracle too.
    storage::save_oracle(&mut h, ADMIN).unwrap();
    crate::tests::save_live_market(&mut h, &market()).unwrap();
    fund(&mut h, ALICE, 1_000_000_000_000);
    fund(&mut h, BOB, 1_000_000_000_000);
    h.commit_tx();
    let (o, _) = tx(&mut h, BOB, &place_input(1, PRICE, 3));
    assert!(!o.reverted);
    let (o, _) = tx(&mut h, BOB, &place_input(0, PRICE - 100, 2));
    assert!(!o.reverted);
    h
}

/// [`world_base`] with the block ended and NO custody vault set (the test vault's code deployed,
/// so `initVault(TEST_VAULT)` can run) — for sweeping `initVault` itself.
pub(super) fn world_before_vault() -> InMemoryHost {
    let mut h = world_base();
    set_test_vault_code(&mut h);
    h.end_block();
    h
}

/// [`world_base`], the test vault set by the admin's `initVault` and a 1 USDC vault deposit to
/// ALICE's spot balance, and the block ended — so the calls under test start from cold reads, the
/// way a block's first touches do.
pub(super) fn world() -> InMemoryHost {
    let mut h = world_base();
    set_test_vault_code(&mut h);
    let (o, _) = tx(&mut h, ADMIN, &initVaultCall { vault: TEST_VAULT }.abi_encode());
    assert!(!o.reverted);
    let (o, _) = tx(&mut h, TEST_VAULT, &vault_deposit_input(ALICE, 1_000_000u64));
    assert!(!o.reverted);
    h.end_block();
    h
}

// ── The sweeps ──────────────────────────────────────────────────────────────────────────────────

/// Runs `f` with the strict backstop check opted out and the process-wide backstop counter
/// serialised (a fault after a write ticks it — inside a batch item too, which reverts the whole
/// call since T4 — while other tests assert exact deltas of it).
fn swept<R>(f: impl FnOnce() -> R) -> R {
    let _tripwire = crate::trading::tests::lock_tripwire_counter();
    let _allow = crate::call::allow_backstop();
    f()
}

/// The custody calls roll back from every host fault. (The engine moves no token any more: the
/// old ERC-20-leg rollback test is gone; that the VAULT's revert undoes the engine's ledger write
/// is an end-to-end property of the real revm handler, covered by ee-tests.)
#[test]
fn vault_deposit_and_withdraw_roll_back_from_every_host_fault() {
    let base = world();
    let d = swept(|| sweep(&base, TEST_VAULT, &vault_deposit_input(ALICE, 7_000u64), false));
    let w = swept(|| sweep(&base, TEST_VAULT, &vault_withdraw_input(ALICE, 5_000u64), false));
    println!("vaultDeposit {d:?}\nvaultWithdraw {w:?}");
    assert!(d.trips > 0 && w.trips > 0, "vaultDeposit {d:?}, vaultWithdraw {w:?}");
    // The reads after their writes are the debug build's cross-checks: none in release.
    if cfg!(debug_assertions) {
        assert!(d.after_writes + w.after_writes > 0, "vaultDeposit {d:?}, vaultWithdraw {w:?}");
    }
}

/// `initVault` rolls back from every host fault — its code-kind read included (a fault there is a
/// storage error: `Fatal`, never a "not a contract" revert).
#[test]
fn init_vault_rolls_back_from_every_host_fault() {
    let base = world_before_vault();
    let s = swept(|| sweep(&base, ADMIN, &initVaultCall { vault: TEST_VAULT }.abi_encode(), false));
    println!("initVault {s:?}");
    assert!(s.trips > 0, "initVault {s:?}");
}

/// The vault change and the two-step admin roll back from every host fault: a fresh and a
/// REPLACING proposal (its code-kind read included), a cancel, the withdrawal pause cancelling a
/// pending change (`gsts` and `pvlt` written), the matured execution (`valt` and `pvlt`), the
/// nomination and the accept (`admn` and `padm`).
#[test]
fn the_vault_change_and_the_admin_handover_roll_back_from_every_host_fault() {
    use crate::interface::IPerpDex::{
        acceptAdminCall, cancelVaultChangeCall, executeVaultChangeCall, proposeVaultChangeCall,
        setWithdrawalsPausedCall, transferAdminCall,
    };
    const NEW_VAULT: Address = address!("5afe00000000000000000000000000000000beef");
    const OTHER_VAULT: Address = address!("5afe00000000000000000000000000000000f00d");
    const NEW_ADMIN: Address = address!("6666666666666666666666666666666666666666");
    let propose = |v: Address| proposeVaultChangeCall { newVault: v }.abi_encode();

    let mut base = world();
    base.set_code(NEW_VAULT, crate::tests::test_vault::TEST_VAULT_CODE.to_vec());
    base.set_code(OTHER_VAULT, crate::tests::test_vault::TEST_VAULT_CODE.to_vec());
    let fresh = swept(|| sweep(&base, ADMIN, &propose(NEW_VAULT), false));
    let (o, _) = tx(&mut base, ADMIN, &propose(NEW_VAULT));
    assert!(!o.reverted);
    base.end_block();
    let replacing = swept(|| sweep(&base, ADMIN, &propose(OTHER_VAULT), false));
    let cancel = swept(|| sweep(&base, ADMIN, &cancelVaultChangeCall {}.abi_encode(), false));
    let pause = setWithdrawalsPausedCall { paused: true }.abi_encode();
    let pause = swept(|| sweep(&base, ADMIN, &pause, false));
    base.now += crate::types::ADMIN_DELAY_SECS;
    let execute = executeVaultChangeCall {}.abi_encode();
    let execute = swept(|| sweep(&base, TEST_VAULT, &execute, false));
    let nominate = transferAdminCall { newAdmin: NEW_ADMIN }.abi_encode();
    let nominate_s = swept(|| sweep(&base, ADMIN, &nominate, false));
    let (o, _) = tx(&mut base, ADMIN, &nominate);
    assert!(!o.reverted);
    base.end_block();
    let accept = swept(|| sweep(&base, NEW_ADMIN, &acceptAdminCall {}.abi_encode(), false));
    let all = [
        ("propose", &fresh),
        ("propose (replacing)", &replacing),
        ("cancel", &cancel),
        ("pause (cancelling)", &pause),
        ("execute", &execute),
        ("transferAdmin", &nominate_s),
        ("acceptAdmin", &accept),
    ];
    for (name, s) in all {
        println!("{name} {s:?}");
        assert!(s.trips > 0, "{name} {s:?}");
        // Validate-then-apply: every host read (the code kind among them) precedes the first
        // write, so no fault here ever lands after one. (The write failpoint's trips after each
        // write are `fault_sweep::vault_change_selectors`'.)
        assert_eq!(s.after_writes, 0, "{name}: a host read after a write: {s:?}");
    }
}

/// The insurance-fund withdrawal rolls back from every host fault: a fresh and a REPLACING
/// proposal and a cancel — each with every host read before its first write (validate-then-apply,
/// vault spec §12.3) — the matured execution (`infd`, `pifw` and the admin's account; the only
/// reads after its writes are the end-of-call snapshot drain's, as on every call that moves a
/// wallet), and the deposit into a NEGATIVE fund (it also reads the fund after the admin wallet's
/// write, as it always did: the addition cannot fail, Q23).
#[test]
fn the_insurance_fund_withdrawal_rolls_back_from_every_host_fault() {
    use crate::interface::IPerpDex::{
        cancelInsuranceFundWithdrawalCall, depositInsuranceFundCall,
        executeInsuranceFundWithdrawalCall, proposeInsuranceFundWithdrawalCall,
    };
    let propose = |amount| proposeInsuranceFundWithdrawalCall { amount }.abi_encode();

    let mut base = world();
    storage::mutate_account(&mut base, ADMIN, |a| a.perp_wallet_balance = 100_000_000).unwrap();
    storage::save_insurance_fund(&mut base, -5_000_000).unwrap();
    base.commit_tx();
    base.end_block();
    let deposit = depositInsuranceFundCall { amount: 10_000_000 }.abi_encode();
    let deposit_s = swept(|| sweep(&base, ADMIN, &deposit, false));
    let (o, _) = tx(&mut base, ADMIN, &deposit);
    assert!(!o.reverted);
    base.end_block();
    let fresh = swept(|| sweep(&base, ADMIN, &propose(1_000_000), false));
    let (o, _) = tx(&mut base, ADMIN, &propose(1_000_000));
    assert!(!o.reverted);
    base.end_block();
    let replacing = swept(|| sweep(&base, ADMIN, &propose(2_000_000), false));
    let cancel = cancelInsuranceFundWithdrawalCall {}.abi_encode();
    let cancel = swept(|| sweep(&base, ADMIN, &cancel, false));
    base.now += crate::types::ADMIN_DELAY_SECS;
    let execute = executeInsuranceFundWithdrawalCall {}.abi_encode();
    let execute = swept(|| sweep(&base, ADMIN, &execute, false));
    println!("deposit (negative fund) {deposit_s:?}\nexecute {execute:?}");
    assert!(deposit_s.trips > 0 && execute.trips > 0, "deposit {deposit_s:?}, execute {execute:?}");
    // (No `after_writes` claim on the execution: the reads after its writes are the debug build's
    // cross-checks, so the count differs between profiles. Its trips are swept either way.)
    for (name, s) in
        [("propose", &fresh), ("propose (replacing)", &replacing), ("cancel", &cancel)]
    {
        println!("{name} {s:?}");
        assert!(s.trips > 0, "{name} {s:?}");
        assert_eq!(s.after_writes, 0, "{name}: a host read after a write: {s:?}");
    }
}

/// **v44 V5a: a fault anywhere in a cancel-all rolls the whole call back** (spec §7.2 V5a item 8,
/// Q45's rule for the user's cancel-all too: one walk, no per-item checkpoint). BOB holds his world
/// ask and bid and a reduce-only stop; every host access of his `cancelAllOrders` is failed in
/// turn, as a `Reject` and as a `Fatal` — including the ones MID-LOOP, after the walk has already
/// deleted orders, decremented levels and logged — and each leaves the host exactly as before, the
/// call then running identically.
#[test]
fn a_cancel_all_rolls_back_from_every_host_fault() {
    use crate::interface::IPerpDex::{cancelAllOrdersCall, placeAlgoOrderCall};
    let mut base = world();
    storage::save_mark_price(&mut base, MARKET_ID, PRICE).unwrap();
    base.commit_tx();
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
        clientAlgoId: FixedBytes::default(),
        flags: 1,
    };
    let (o, _) = tx(&mut base, BOB, &stop.abi_encode());
    assert!(!o.reverted);
    base.end_block();
    let input = cancelAllOrdersCall { marketId: MARKET_ID }.abi_encode();
    let s = swept(|| sweep(&base, BOB, &input, false));
    println!("cancelAllOrders {s:?}");
    assert!(s.after_writes > 0, "no fault landed mid-walk, after a write: {s:?}");
}

/// **v44 V5b: a fault anywhere in a market-wide cancel rolls the whole call back** (spec §7.2 V5b
/// item 9, Q45: no per-item checkpoint — a fault here is an engine bug the operator must see, and
/// the call is idempotent on a halted market). The market halted with BOB's world ask and bid and a
/// reduce-only stop of his — and, in the second world, BOB short 1 (ALICE lifted 1 of his ask)
/// with an ACTIVE and a PENDING trailing BUY, so the trailing leg's own reads after the book and
/// fixed legs' writes (`trailing::drain_head`: the meta, the directory and bucket queue, the
/// links, the pending prices and level) are failed too. Every host access of the admin's
/// `cancelMarketOrders` — the book walk, the trigger-level drain, the trailing drain, the `done`
/// probe and the basis reset — is failed in turn, as a `Reject` and as a `Fatal`, and each leaves
/// the host exactly as before.
#[test]
fn a_market_cancel_rolls_back_from_every_host_fault() {
    use crate::interface::IPerpDex::{cancelMarketOrdersCall, placeAlgoOrderCall};
    use crate::types::AlgoOrderType;
    let conditional = |kind: AlgoOrderType, trigger: u64, price: u64| placeAlgoOrderCall {
        algoType: 0,
        marketId: MARKET_ID,
        side: 0,
        orderType: kind as u8,
        triggerPrice: trigger,
        price,
        quantity: 1,
        tif: 0,
        workingType: 0,
        clientAlgoId: FixedBytes::default(),
        flags: 1,
    };
    let input = cancelMarketOrdersCall { marketId: MARKET_ID }.abi_encode();
    let mut after_writes = Vec::new();
    for with_trailing in [false, true] {
        let mut base = world();
        storage::save_mark_price(&mut base, MARKET_ID, PRICE).unwrap();
        base.commit_tx();
        let stop = conditional(AlgoOrderType::StopMarket, PRICE + 1_000, 0);
        let (o, _) = tx(&mut base, BOB, &stop.abi_encode());
        assert!(!o.reverted);
        if with_trailing {
            let (o, _) = tx(&mut base, ALICE, &place_input(0, PRICE, 1));
            assert!(!o.reverted);
            // Callback 1% (`price` carries the callback bps); active now, and pending until the
            // mark falls to `PRICE − 1_000`.
            for trigger in [0, PRICE - 1_000] {
                let trail = conditional(AlgoOrderType::TrailingStopMarket, trigger, 100);
                let (o, _) = tx(&mut base, BOB, &trail.abi_encode());
                assert!(!o.reverted, "{:?}", o);
            }
            assert!(!crate::trading::algo::trailing::is_empty(&mut base, MARKET_ID).unwrap());
        }
        let mut m = storage::load_market(&mut base, MARKET_ID).unwrap().unwrap();
        m.status = crate::types::TRADING_STATUS_HALTED;
        storage::save_market(&mut base, &m).unwrap();
        base.end_block();

        // The un-armed call drains every order, the trailing ones included.
        let mut reference = base.clone();
        let (o, _) = tx(&mut reference, ADMIN, &input);
        let r = cancelMarketOrdersCall::abi_decode_returns(&o.bytes).unwrap();
        let algo = if with_trailing { 3 } else { 1 };
        assert_eq!((r.cancelledOrders, r.cancelledAlgoOrders, r.done), (2, algo, true));
        assert!(crate::trading::algo::trailing::is_empty(&mut reference, MARKET_ID).unwrap());

        let s = swept(|| sweep(&base, ADMIN, &input, false));
        println!("cancelMarketOrders (trailing: {with_trailing}) {s:?}");
        assert!(s.after_writes > 0, "no fault landed mid-walk, after a write: {s:?}");
        after_writes.push(s.after_writes);
    }
    assert!(
        after_writes[1] > after_writes[0],
        "the trailing leg added no access failed after a write: {after_writes:?}"
    );
}

/// **v47: a fault anywhere in a match that settles other people's TP/SL rolls the whole call
/// back.** ALICE is long 2 with a pair of legs, and rests a SELL entry of 5 with TP/SL. BOB's buy
/// fills it: ALICE flips, so his call cancels her old legs, says what became of the entry and
/// creates the new ones. Every host access of it is failed in turn.
#[test]
fn a_match_that_settles_attached_tpsl_rolls_back_from_every_host_fault() {
    use crate::interface::IPerpDex::placeOrderWithTpslCall;
    let entry = |side: u8, price: u64, qty: u64, tp: u64, sl: u64| {
        placeOrderWithTpslCall {
            marketId: MARKET_ID,
            side,
            price,
            quantity: qty,
            orderType: 0,
            tif: 0,
            clientOrderId: FixedBytes::default(),
            flags: 0,
            tpTriggerPrice: tp,
            slTriggerPrice: sl,
        }
        .abi_encode()
    };
    let mut base = world();
    storage::save_mark_price(&mut base, MARKET_ID, PRICE).unwrap();
    base.commit_tx();
    let (tp, sl) = (PRICE + 1_000, PRICE - 1_000);
    for input in [entry(0, PRICE, 2, tp, sl), entry(1, PRICE - 50, 5, sl, tp)] {
        let (o, _) = tx(&mut base, ALICE, &input);
        assert!(!o.reverted);
    }
    base.end_block();
    let before = storage::load_user_algo_orders(&mut base.clone(), ALICE, MARKET_ID).unwrap();
    let input = place_input(0, PRICE - 50, 5);
    let mut reference = base.clone();
    let (o, _) = tx(&mut reference, BOB, &input);
    assert!(!o.reverted);
    let after = storage::load_user_algo_orders(&mut reference, ALICE, MARKET_ID).unwrap();
    assert_eq!((before.len(), after.len()), (2, 2));
    assert!(before.iter().all(|id| !after.contains(id)), "the old pair for a new one");
    let s = swept(|| sweep(&base, BOB, &input, false));
    println!("a match with TP/SL {s:?}");
    assert!(s.after_writes > 0, "no fault after a write: {s:?}");
}

#[test]
fn a_crossing_placement_rolls_back_from_every_host_fault() {
    let base = world();
    let s = swept(|| sweep(&base, ALICE, &place_input(0, PRICE, 2), false));
    println!("placeOrder {s:?}");
    assert!(s.after_writes > 0, "no fault after a write: {s:?}");
}

#[test]
fn a_fatal_mid_batch_detaches_the_working_set_and_rolls_back() {
    let base = world();
    let input = batchPlaceOrdersCall {
        orders: vec![item(0, PRICE - 200, 1), item(0, PRICE, 2), item(1, PRICE + 100, 1)],
    }
    .abi_encode();
    let s = swept(|| sweep(&base, ALICE, &input, true));
    println!("batchPlaceOrders {s:?}");
    assert!(s.fatal_mid_batch > 0, "no Fatal landed inside a written batch: {s:?}");
    assert!(s.reject_mid_batch > 0, "no Reject reverted a written batch whole: {s:?}");
}

#[test]
fn as_sub_account_batch_place_rolls_back_like_a_direct_batch() {
    let mut base = world();
    let (out, _) = tx(&mut base, ALICE, &createSubAccountCall { name: "s1".into() }.abi_encode());
    assert!(!out.reverted);
    let sub = createSubAccountCall::abi_decode_returns(&out.bytes).unwrap();
    fund(&mut base, sub, 1_000_000_000_000);
    base.commit_tx();
    base.end_block();
    let inner = batchPlaceOrdersCall {
        orders: vec![item(0, PRICE - 200, 1), item(0, PRICE, 2), item(1, PRICE + 100, 1)],
    }
    .abi_encode();
    let input = asSubAccountCall { subAccount: sub, data: inner.into() }.abi_encode();
    let s = swept(|| sweep(&base, ALICE, &input, true));
    println!("asSubAccount(batchPlaceOrders) {s:?}");
    assert!(s.fatal_mid_batch > 0, "no Fatal landed inside a written batch: {s:?}");
    assert!(s.reject_mid_batch > 0, "no Reject reverted a written batch whole: {s:?}");
}
