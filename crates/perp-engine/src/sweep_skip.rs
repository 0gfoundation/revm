//! **Sweep skips** (T4): one faulted item never fails a SYSTEM transaction.
//!
//! The system selectors — the oracle tick (`updateIndexPrice`), `updateIndexPrices` (one tick for
//! several markets), `updateIndexPriceFromBook` and `drainDeferredWork` — run loops over items:
//! liquidation candidates, trigger fires, out-of-band expiries. Owner decisions (2026-11-25): an
//! item whose attempt fails with a non-`Fatal` error (a `PerpError::Reject` — an engine bug or an
//! arithmetic overflow, never a market refusal, which the item answers write-clean as an outcome)
//! is rolled back by its OWN checkpoint and SKIPPED; the transaction, its prices and every other
//! item stand. A `Fatal` (a node-local storage fault) is never caught: it closes the item's
//! checkpoint and propagates, and the handler discards the transaction.
//!
//! Every skip is reported twice:
//!
//! * on chain, as `SweepItemSkipped(user, marketId, itemId, kind, quarantined, reason)`, emitted
//!   by the loop AFTER the revert (so it survives, and it is the first log after the truncated
//!   range — which closes any `ACCOUNT_UPDATE` group the rolled-back writes had opened);
//! * node-locally, through [`record_sweep_skip`]: [`PERP_SWEEP_SKIP_COUNT`] and the last skip's
//!   kind, market and reason ([`last_perp_sweep_skip`], [`last_perp_sweep_skip_reason`]), which
//!   the precompile re-exports next to the undo backstop's counters.
//!
//! # The reason text is consensus data
//!
//! `reason` is the engine error's `Display`, cut by [`event_reason`] at
//! [`MAX_SKIP_REASON_BYTES`] on a UTF-8 char boundary. Unlike a revert string it lands in a
//! receipt's logs, i.e. in the receipts root, so every node must produce the SAME bytes: a
//! `Reject` message must be built from state and constants only. Formatting a std hash collection
//! (`HashMap` / `HashSet` iteration order is per-process), an address of memory, a timing or any
//! other node-local value into a `perp_err` / `perp_invariant_err` message is forbidden — see
//! `PerpError::Reject`.
//!
//! # Liquidation: probe, check, apply
//!
//! A liquidation candidate is judged in two write-free stages BEFORE its checkpoint (the probe of
//! its kind and quarantine, then the maintenance check) and only applied under its own checkpoint.
//! A fault in the APPLY stage quarantines the candidate (`PerpPosition::liq_quarantined`, or the
//! account's `LIQ_FLAG_QUARANTINED`) until what it protects closes, or until the admin's
//! `rearmLiquidation` (v46 E) clears it after a fixing release — then the next sweep judges it
//! under the normal rules, and a fault that recurs quarantines it again; at most
//! [`MAX_APPLY_FAULTS_PER_SWEEP`] such skips per sweep
//! CALL (an oracle tick, each market of a price batch, or each drain), after which the sweep stops
//! trying candidates in that call. A fault BEFORE the checkpoint is a skip without a flag, a budget
//! charge or a deferral, re-reported every pass; at most [`MAX_PRECHECK_SKIP_EVENTS_PER_SWEEP`] of
//! those emit an event per sweep call. See `risk::liquidation::run_liquidation_sweep`.
//!
//! # Trigger fires and out-of-band expiries
//!
//! A trigger fire's ITEM is its placement and re-arm (`trading::algo::fire`), after the retirement
//! writes and `AlgoOrderTriggered`. A `Reject` after the placement started writing is rolled back
//! and SPENDS the trigger: `AlgoOrderCancelled(TriggerFaulted = 12)`, then `SweepItemSkipped`
//! (kind 2) with the text; a write-clean refusal is the trigger's ordinary outcome
//! (`TriggerRejected`, 10) and no skip. An out-of-band expiry's item is one stranded order
//! (`risk::band_expiry`): a faulted one is rolled back and LEFT RESTING (kind 3), retried every
//! pass; skips cost no expiry budget but at most `EXPIRY_SKIPS_PER_SIDE` (4) per side and pass,
//! and a pass that only skipped reports no deferred work. Neither kind quarantines anything.
//!
//! # Known whole-tick failure modes (amendment A11)
//!
//! Only ITEMS are skipped. A fault in SHARED structure, outside every item, still fails the whole
//! system transaction — deterministically, on every tick, freezing that market's price feed until a
//! release fixes it (a leg-level backstop is a T4.1 candidate). Not so in a price batch
//! (`updateIndexPrices`, v47): there it fails one market's STEP — its price, its stops or its
//! liquidation sweep, each under its own checkpoint — which is rolled back, reported by
//! `IndexPriceStepSkipped` and recorded here like an item ([`SkipKind::PriceStep`] and the two
//! after it), so the market's price goes on and the other markets' steps still run
//! (`risk::run_update_index_prices`). A cross account with a leg or an order in the faulted market
//! can still meet the fault in another market's sweep, which then quarantines it, as under single
//! pushes. The faults:
//!
//! * the trigger index: its price lists and levels, and a fixed trigger's own record not decoding
//!   (`load_order` in `run_trigger_sweep`, before the item), with the stale-entry cleanup;
//! * a fire's own pre-item reads and retirement writes (the position, the capacity walk, the index
//!   removal, the user's conditional list);
//! * the trailing structure: `on_mark`'s fold, the fire walk's directory, queues, links, unlink and
//!   meta, a trailing stop's own record not decoding (`load_order` in `trailing::run_fire_sweep`,
//!   after the unlink and before the item), and the activation walk ("pending id without order"
//!   included);
//! * the out-of-band expiry's price indexes and level FIFOs (one order's own record not decoding
//!   IS that order's skip);
//! * the liquidation registry itself, and the `deferred_work` write;
//! * the settlement at the end of the call (`storage::flush_account_snapshots`: the insurance
//!   fund's record not decoding when a negative wallet is cleared). It is outside every step too,
//!   so it fails a whole price batch.
//!
//! # In the engine's own tests: STRICT
//!
//! Under `cfg(test)` [`record_sweep_skip`] PANICS unless the thread holds [`allow_sweep_skip`] —
//! the skip analogue of the undo backstop's strict check (`call::record_backstop_rollback`): no
//! ordinary test may fault inside a system item, so a fault that a skip would hide in production
//! fails the test that reaches it. The panic comes LAST, after the revert, the quarantine and the
//! event; the caller's own checkpoints (the call shell's, when the tick runs through it) are still
//! open when it fires, so a test that catches it continues on a fresh host. The opt-out is separate
//! from `call::allow_backstop()`, so a test that allows a shell rollback does not silently allow
//! skips; the fault sweeps hold both.
//!
//! Tests that read or assert [`PERP_SWEEP_SKIP_COUNT`] hold
//! `trading::tests::lock_tripwire_counter()` (it serialises both process-wide counters).

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::Mutex;

use alloy_primitives::IntoLogData;
use primitives::{Address, FixedBytes, Log};

use crate::{interface::IPerpDex, PERP_DEX_ADDRESS};

/// What a system loop skipped. 0 to 3 are `SweepItemSkipped.kind`: WIRE VALUES. 4 to 6 are the
/// steps of `updateIndexPrices`, reported on chain by `IndexPriceStepSkipped`, whose `stage` is the
/// kind less 4 ([`SkipKind::stage`]); as kinds they are node-local.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum SkipKind {
    /// An ISOLATED liquidation candidate (its position in the sweep's market). Also the kind of a
    /// candidate whose position record does not decode: it cannot be classified.
    IsolatedLiquidation = 0,
    /// A CROSSED liquidation candidate: the account, whose episode the sweep's market started.
    CrossLiquidation = 1,
    /// A trigger fire: the placement (and re-arm) of a fired conditional order.
    TriggerFire = 2,
    /// An out-of-band expiry of one stranded resting order.
    BandExpiry = 3,
    /// Stage 0 of a price batch for one market: its price.
    PriceStep = 4,
    /// Stage 1 of a price batch for one market: its band expiry and its stops.
    StopsStep = 5,
    /// Stage 2 of a price batch for one market: its liquidation sweep.
    LiquidationsStep = 6,
}

impl SkipKind {
    /// `IndexPriceStepSkipped.stage` of a price batch's step.
    pub(crate) fn stage(self) -> u8 {
        debug_assert!(self as u8 >= SkipKind::PriceStep as u8, "{self:?} is no step of a batch");
        (self as u8).saturating_sub(SkipKind::PriceStep as u8)
    }
}

/// The longest `SweepItemSkipped.reason` or `IndexPriceStepSkipped.reason`, in bytes
/// ([`event_reason`]).
pub const MAX_SKIP_REASON_BYTES: usize = 256;

/// Per `run_liquidation_sweep` call: after this many APPLY-stage skips — each one a quarantine —
/// the sweep stops attempting candidates in that call and returns (amendment A2). The untried
/// candidates are left untouched for the next sweep, and the stop reports no deferral of its own.
///
/// It bounds the blast radius of a SHARED or third-party fault — a maker every candidate's book leg
/// reaches, an ADL winner, the fee recipient, the insurance fund: every candidate that reaches it
/// would fault and be quarantined, so without a cap one bug could quarantine a whole market at
/// once. With it the worst case is this many candidates per SWEEP CALL, and each call's work stays
/// bounded too (a faulted attempt's ADL fills are restored to the shared budget).
///
/// T2's maker-side hoists ship in the same release: a maker's arithmetic fault no longer reaches
/// here at all — it cancels that maker (`MakerInsolvent`) and the book leg walks on — so the
/// shared class this cap bounds is down to the fee recipient's `admin == ZERO` vehicle (decision
/// K) and genuine bugs.
///
/// ⚠️ Per CALL, not per tick or per block: the count is a local of the sweep. An oracle tick is one
/// call, a price batch one per market, and so is every `drainDeferredWork` — so while the market's
/// `deferred_work` bit stays set by the sweep's OTHER work (a step-budget stop, an exhausted ADL
/// budget, the maker cap, or the trigger, trailing, activation or out-of-band expiry legs), each
/// drain in the same block is a fresh call and can quarantine up to this many more. The stop itself
/// never sets the bit, so a market whose only pending work is the fault is not drained again before
/// its next tick.
pub const MAX_APPLY_FAULTS_PER_SWEEP: u32 = 4;

/// Per `run_liquidation_sweep` call: at most this many PRE-CHECKPOINT skips (a candidate whose
/// probe or check failed write-free) emit `SweepItemSkipped`. Further ones are still skipped and
/// counted node-locally ([`record_sweep_skip`]), but emit nothing: such a skip is re-reported on
/// every pass, and a corrupt SHARED blob (a `FundingState`, a leg's `Market`) would otherwise emit
/// one per candidate per tick.
pub const MAX_PRECHECK_SKIP_EVENTS_PER_SWEEP: u32 = 4;

/// `reason` cut to at most [`MAX_SKIP_REASON_BYTES`] bytes, at the last UTF-8 char boundary at or
/// below the limit. Deterministic: a function of the text alone.
pub(crate) fn event_reason(reason: &str) -> String {
    if reason.len() <= MAX_SKIP_REASON_BYTES {
        return reason.to_owned();
    }
    let mut end = MAX_SKIP_REASON_BYTES;
    while !reason.is_char_boundary(end) {
        end -= 1;
    }
    reason[..end].to_owned()
}

/// The `SweepItemSkipped` log of one skip (its reason cut by [`event_reason`]).
pub(crate) fn skip_log(
    kind: SkipKind,
    user: Address,
    market_id: u64,
    item_id: [u8; 32],
    quarantined: bool,
    reason: &str,
) -> Log {
    Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::SweepItemSkipped {
            user,
            marketId: market_id,
            itemId: FixedBytes(item_id),
            kind: kind as u8,
            quarantined,
            reason: event_reason(reason),
        }
        .to_log_data(),
    }
}

/// The `IndexPriceStepSkipped` log of one step of a price batch (its reason cut by
/// [`event_reason`]).
pub(crate) fn step_skip_log(kind: SkipKind, market_id: u64, reason: &str) -> Log {
    Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::IndexPriceStepSkipped {
            marketId: market_id,
            stage: kind.stage(),
            reason: event_reason(reason),
        }
        .to_log_data(),
    }
}

// ── Node-local diagnostics ────────────────────────────────────────────────────────────────────

/// Process-wide count of skipped system-loop items and faulted price batch steps
/// ([`record_sweep_skip`]).
pub static PERP_SWEEP_SKIP_COUNT: AtomicU64 = AtomicU64::new(0);
/// The last skip's [`SkipKind`], as a number.
pub static LAST_SWEEP_SKIP_KIND: AtomicU32 = AtomicU32::new(0);
/// The market of the last skip.
pub static LAST_SWEEP_SKIP_MARKET: AtomicU64 = AtomicU64::new(0);
/// The last skip's full reason text (not cut).
static LAST_SWEEP_SKIP_REASON: Mutex<String> = Mutex::new(String::new());

/// `(count, last_kind, last_market)` of the system-loop items skipped so far in this process.
pub fn last_perp_sweep_skip() -> (u64, u8, u64) {
    (
        PERP_SWEEP_SKIP_COUNT.load(Relaxed),
        LAST_SWEEP_SKIP_KIND.load(Relaxed) as u8,
        LAST_SWEEP_SKIP_MARKET.load(Relaxed),
    )
}

/// The full reason text of the last skipped system-loop item ("" before the first).
pub fn last_perp_sweep_skip_reason() -> String {
    LAST_SWEEP_SKIP_REASON.lock().unwrap_or_else(|p| p.into_inner()).clone()
}

/// The liquidation sweep's shared locals around one skipped candidate: what they were before the
/// attempt and at the fault (before the restore). Reported to the fault sweeps
/// ([`crate::fault::note_skip`]), which check that each restore was really exercised (amendment
/// A10). All-default for the other kinds, which restore nothing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SkipLocals {
    pub(crate) adl_before: u32,
    pub(crate) adl_at_fault: u32,
    pub(crate) deferred_before: bool,
    pub(crate) deferred_at_fault: bool,
}

/// One skipped item, as [`record_sweep_skip`] records it. (Without the `fault-inject` feature
/// some fields are read by nothing but this type's `Debug`: the fault sweeps' skip log reads them.)
#[derive(Clone, Copy, Debug)]
#[cfg_attr(not(feature = "fault-inject"), allow(dead_code))]
pub(crate) struct Skip<'a> {
    pub(crate) kind: SkipKind,
    pub(crate) user: Address,
    pub(crate) market_id: u64,
    pub(crate) item_id: [u8; 32],
    /// Steps of the shared sweep budget the attempt had spent before it failed (a cross episode's
    /// steps; 0 otherwise). The item is charged `max(1, spent)` where it is charged at all.
    pub(crate) spent: u32,
    /// The skip quarantined the candidate (an APPLY-stage liquidation skip).
    pub(crate) quarantined: bool,
    /// The full error text.
    pub(crate) reason: &'a str,
    pub(crate) locals: SkipLocals,
}

/// Records one skipped item: the node-local counters, the fault sweeps' skip log (a no-op without
/// the `fault-inject` feature) — and, under `cfg(test)`, the STRICT check (module docs), LAST.
#[cold]
#[inline(never)]
pub(crate) fn record_sweep_skip(skip: &Skip<'_>) {
    LAST_SWEEP_SKIP_KIND.store(skip.kind as u32, Relaxed);
    LAST_SWEEP_SKIP_MARKET.store(skip.market_id, Relaxed);
    *LAST_SWEEP_SKIP_REASON.lock().unwrap_or_else(|p| p.into_inner()) = skip.reason.to_owned();
    PERP_SWEEP_SKIP_COUNT.fetch_add(1, Relaxed);
    crate::fault::note_skip(skip);
    #[cfg(test)]
    if !allowed::allowed() {
        panic!(
            "sweep item SKIPPED: {:?} user {} market {} (quarantined {}): {}. A system-tx sweep \
             absorbed a fault inside one item — the item was rolled back and skipped, but in the \
             engine's own tests no item may fault. Fix the PATH. A test that provokes a skip on \
             purpose holds `sweep_skip::allow_sweep_skip()`.",
            skip.kind, skip.user, skip.market_id, skip.quarantined, skip.reason
        );
    }
}

/// Test-only opt-out of the strict skip check ([`record_sweep_skip`]): while the returned guard
/// lives, a skip on THIS thread only ticks the counters instead of panicking.
#[cfg(test)]
pub(crate) fn allow_sweep_skip() -> allowed::Allowed {
    allowed::allow()
}

#[cfg(test)]
pub(crate) mod allowed {
    use core::cell::Cell;

    std::thread_local! {
        /// Live [`Allowed`] guards on this thread (nesting allowed).
        static ALLOWED: Cell<u32> = const { Cell::new(0) };
    }

    /// RAII guard of [`super::allow_sweep_skip`]; dropping it (unwinding included) re-arms the
    /// check.
    #[must_use = "the opt-out lasts only while the guard lives"]
    pub(crate) struct Allowed(());

    impl Drop for Allowed {
        fn drop(&mut self) {
            ALLOWED.with(|a| a.set(a.get() - 1));
        }
    }

    pub(super) fn allow() -> Allowed {
        ALLOWED.with(|a| a.set(a.get() + 1));
        Allowed(())
    }

    pub(super) fn allowed() -> bool {
        ALLOWED.with(|a| a.get() > 0)
    }
}

/// Restores the process-wide skip diagnostics to `saved` ([`snapshot`]) — for the fault sweeps,
/// whose trials skip on purpose but whose scenarios pin that their REAL calls never skipped.
#[cfg(test)]
pub(crate) fn restore(saved: &(u64, u8, u64, String)) {
    PERP_SWEEP_SKIP_COUNT.store(saved.0, Relaxed);
    LAST_SWEEP_SKIP_KIND.store(saved.1 as u32, Relaxed);
    LAST_SWEEP_SKIP_MARKET.store(saved.2, Relaxed);
    *LAST_SWEEP_SKIP_REASON.lock().unwrap_or_else(|p| p.into_inner()) = saved.3.clone();
}

/// The process-wide skip diagnostics, for [`restore`].
#[cfg(test)]
pub(crate) fn snapshot() -> (u64, u8, u64, String) {
    let (n, kind, market) = last_perp_sweep_skip();
    (n, kind, market, last_perp_sweep_skip_reason())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_kinds_are_pinned_wire_values() {
        assert_eq!(SkipKind::IsolatedLiquidation as u8, 0);
        assert_eq!(SkipKind::CrossLiquidation as u8, 1);
        assert_eq!(SkipKind::TriggerFire as u8, 2);
        assert_eq!(SkipKind::BandExpiry as u8, 3);
        // A step's stage on the wire is its kind less 4.
        let steps = [SkipKind::PriceStep, SkipKind::StopsStep, SkipKind::LiquidationsStep];
        assert_eq!(steps.map(|k| (k as u8, k.stage())), [(4, 0), (5, 1), (6, 2)]);
    }

    #[test]
    fn event_reason_cuts_at_a_char_boundary() {
        assert_eq!(event_reason("short"), "short");
        let exact = "a".repeat(MAX_SKIP_REASON_BYTES);
        assert_eq!(event_reason(&exact), exact);
        let long = "b".repeat(MAX_SKIP_REASON_BYTES + 10);
        assert_eq!(event_reason(&long).len(), MAX_SKIP_REASON_BYTES);
        // A 3-byte char straddling the limit: cut before it, never inside it.
        let mut s = "c".repeat(MAX_SKIP_REASON_BYTES - 1);
        s.push('€');
        assert_eq!(s.len(), MAX_SKIP_REASON_BYTES + 2);
        let cut = event_reason(&s);
        assert_eq!(cut.len(), MAX_SKIP_REASON_BYTES - 1);
        assert!(s.starts_with(&cut));
        // A 4-byte char ending exactly at the limit is kept whole.
        let mut s = "d".repeat(MAX_SKIP_REASON_BYTES - 4);
        s.push('𝄞');
        s.push('e');
        assert_eq!(event_reason(&s).len(), MAX_SKIP_REASON_BYTES);
        assert!(event_reason(&s).ends_with('𝄞'));
    }

    #[test]
    fn the_skip_log_carries_the_cut_reason() {
        use alloy_sol_types::SolEvent;
        let long = "x".repeat(400);
        let log = skip_log(SkipKind::TriggerFire, Address::repeat_byte(7), 3, [9; 32], false, &long);
        assert_eq!(log.address, PERP_DEX_ADDRESS);
        let ev = IPerpDex::SweepItemSkipped::decode_log_data(&log.data).unwrap();
        assert_eq!(
            (ev.user, ev.marketId, ev.itemId.0, ev.kind, ev.quarantined, ev.reason.len()),
            (Address::repeat_byte(7), 3, [9; 32], 2, false, MAX_SKIP_REASON_BYTES)
        );
    }

    /// A skip without the opt-out panics — LAST, after the counters moved.
    #[test]
    fn without_the_opt_out_a_sweep_skip_panics_in_tests() {
        let _lock = crate::trading::tests::lock_tripwire_counter();
        let saved = snapshot();
        let skip = Skip {
            kind: SkipKind::BandExpiry,
            user: Address::repeat_byte(1),
            market_id: 77,
            item_id: [1; 32],
            spent: 0,
            quarantined: false,
            reason: "an injected fault",
            locals: SkipLocals::default(),
        };
        let r = std::panic::catch_unwind(|| record_sweep_skip(&skip));
        let msg = r.expect_err("a strict skip panics");
        let msg = msg
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| msg.downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap();
        assert!(msg.contains("sweep item SKIPPED"), "{msg}");
        assert!(!msg.starts_with("liquidation sweep:"));
        assert_eq!(last_perp_sweep_skip(), (saved.0 + 1, 3, 77));
        assert_eq!(last_perp_sweep_skip_reason(), "an injected fault");
        // With the opt-out it only counts.
        {
            let _allow = allow_sweep_skip();
            record_sweep_skip(&skip);
        }
        assert_eq!(last_perp_sweep_skip().0, saved.0 + 2);
        restore(&saved);
        assert_eq!(snapshot(), saved);
    }
}
