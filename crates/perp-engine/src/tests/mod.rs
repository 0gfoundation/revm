//! Whole-engine suites, not owned by one subject module: the cross-margin P2 spec (accounting,
//! settlement, gates, liquidation and ADL against a model), the cross golden commitment pin, and
//! the perpdex-perf fixture exporter.

/// The independent cross-margin P2 spec suite (`SPEC_cross_margin.md` P2 ground rules, report §3.2
/// model): every surface against a model, every gate to the unit, cross liquidation and ADL.
#[cfg(test)]
mod cross_accounting_spec;

/// The shared TEST custody vault (spec Q21): every suite funds accounts through `vaultDeposit`
/// from one fixed vault address.
#[cfg(test)]
pub(crate) mod test_vault;

/// The open-interest property (freeze-round spec D3): stored OI == Σ long == Σ short, shared by
/// every suite that checks it after its calls.
#[cfg(test)]
pub(crate) mod oi_check;

/// The cross golden scenario (cross P3, R8): the commitment pin and business snapshot of cross
/// margin as it ships, beside the isolated `trading::tests::golden`.
#[cfg(test)]
mod cross_golden;

/// The hardfork baseline: a long seeded scenario pinned block by block (commitment and receipts),
/// recorded from the engine whose rules a later fork must keep reproducing.
#[cfg(test)]
mod fork_baseline;

/// The launch selector table, frozen as text, and the rule that production code reads it only
/// through the fork gate.
#[cfg(test)]
pub(crate) mod fork_table;

/// Chains that cross a fork: the whole baseline scenario switched to the test fork at many times,
/// and the inactive selector against an unknown one.
#[cfg(all(test, feature = "test-fork"))]
mod fork_cross;

/// Real-engine event fixtures for the perpdex-perf harness: scenarios driven through the call
/// entry point on an `InMemoryHost`, recorded as receipts plus getter reads (`#[ignore]`d tool).
#[cfg(test)]
mod fixture_export;

/// v47: a price level lists exactly its live orders. Every path that takes an order out of the book,
/// its rollback and faults, and a level that breaks the rule.
#[cfg(test)]
mod level_fifo;

/// The tx-framed perf harness behind the T3 undo-log A/B gate (`perf_tx_*`): every call framed
/// like the revm handler runs it (checkpoint, call, commit/revert, `commit_tx`), block boundaries
/// over a committed store.
#[cfg(test)]
pub(crate) mod tx_frame;

/// `InMemoryHost`'s rollback (checkpoints and tx boundaries on every tier, like the journal), and
/// the call shell's undo backstop on it: every host fault of a call, as a `Reject` and as a
/// `Fatal`, rolls the call back exactly (ERC-20 leg and batch working set included), and the
/// transaction continues identically.
#[cfg(test)]
mod undo_backstop;

/// T2 RS11: a rest that overtakes reduce-only orders is refused pre-write when its transient
/// pre-eviction aggregate sum overflows (a clean revert; a per-item reject in a batch).
#[cfg(test)]
mod rest_transient_sum;

/// Every `PerpError::Fatal` producer is allowlisted (T4 P0): a new one is a new way to fail the
/// block, so it is a reviewed decision.
#[cfg(test)]
mod fatal_scan;

/// Every arithmetic-overflow reject names its site through `perp_overflow` (T2 E2): a scan of the
/// non-test sources, reading past inline test modules.
#[cfg(test)]
mod overflow_scan;

/// T4 on the standalone host: a liquidation candidate's pre-checkpoint failure — a storage error
/// is `Fatal` (never a skip), a decode error a skip without a flag — and only a candidate that will
/// write opens a checkpoint.
#[cfg(test)]
mod sweep_skip;

/// The fault sweeps (`fault-inject` feature): a failpoint after every perp write of every call of
/// both golden scenarios, the fixture scenarios and the remaining signed selectors — each fault
/// rolled back exactly (`Reject` → a clean revert, `Fatal` → a discarded transaction), and each
/// scenario still ending at its pinned values.
#[cfg(all(test, feature = "fault-inject"))]
pub(crate) mod fault_sweep;

/// v46 C (`docs/perpdex-v46-spec.md` §7.2, the test-churn note): saves `market` as a LIVE fixture
/// market — its mark window ([`crate::types::Market::mark_ts`]) stamped with the block time, as if
/// its oracle had pushed in this block — so the stale-price guard sees a fresh price until the
/// clock moves `5 × priceUpdateInterval` past it (`storage::save_mark_price` re-stamps). A fixture
/// that models a market its oracle never priced saves its literal as is (`mark_ts: 0`).
#[cfg(test)]
pub(crate) fn save_live_market<H: crate::host::PerpHost>(
    ctx: &mut H,
    market: &crate::types::Market,
) -> Result<(), crate::PerpError> {
    let now = ctx.timestamp();
    crate::storage::save_market(ctx, &crate::types::Market { mark_ts: now, ..market.clone() })
}
