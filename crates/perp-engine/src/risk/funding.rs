//! Lazy per-position funding settlement.
//!
//! A per-market cumulative funding index (`FundingState.cumulative_funding_index`)
//! accumulates `mark_price * funding_rate` at each funding-epoch boundary (see
//! `risk::run_update_index_price`). Each position records the index value at its
//! last settlement (`PerpPosition.last_funding_index`).
//!
//! Funding owed since then is `calc_funding_payment(amount, index_delta, …)` and
//! is settled **lazily**: every operation that touches a position (trade fills,
//! margin add/remove, liquidation, and each counterparty an ADL fill closes) settles
//! it on the loaded position *before* mutating it — [`settle_position_funding`], or
//! [`compute_funding_settlement`] + [`apply_funding_settlement`] where the caller can
//! still refuse — so the entire accrual is realised against the `amount` that was
//! actually held over the period.
//!
//! Rounding (review Q5, owner 2026-11-19): each position rounds its OWN payment, at its own
//! touch, toward −∞ (`calc_funding_payment`) — a payer pays the exact amount rounded UP, a
//! receiver receives it rounded DOWN, a whole-unit amount is untouched. So the two sides of an
//! epoch are NOT zero-sum to the unit: Σ paid ≥ Σ received, by less than one unit per non-exact
//! settlement, and that dust stays unattributed in USDC custody (`custody ≥ claims`, never the
//! reverse — `risk::tests::usdc_custody::funding_rounding_burns_dust_into_custody_and_never_mints`).
//! It is not credited to the insurance fund: no single settlement can tell its share. Every
//! reader of a pending amount — the account views, liquidation and ADL equity — prices it through
//! [`pending_funding_payment`] / [`pending_funding_of`], so it agrees with the settlement to the
//! unit.
//!
//! Settlement direction (matches `calc_funding_payment`'s sign): for an ISOLATED position
//! funding settles against the POSITION, never the account-global perp wallet (a CROSSED one is
//! the opposite — see the section below). The signed payment is
//! added to the position's isolated `margin`, WHOLE, in both directions: a credit
//! raises it, a charge lowers it — through zero if it has to. **`margin` may go
//! NEGATIVE.** A negative margin is a debt the position owes; nothing else pays it:
//!
//! * it lowers equity (`notional + vQuote + margin`), so the maintenance check sees it
//!   and a position that keeps paying funding is eventually liquidated, even one held
//!   up by unrealized profit;
//! * a close nets it against the realized PnL (`settlement::apply_position_fill`
//!   releases margin SIGNED, so the closed slice carries its share of the debt);
//! * a shortfall at close or liquidation goes through the ordinary bad-debt path: an
//!   ADL residual's is absorbed by opposite holders at the bankruptcy price, and only
//!   what no representable price can place (`run_adl`'s `p_b == 0` regime, the
//!   fallback tier), what lies above `maxPrice` (a long's `p_b` there fills at
//!   `maxPrice`, `adl::isolated_adl_price`) or a book close cannot pay reaches the
//!   insurance fund.
//!
//! It replaces a rule that took a charge from `margin` only down to 0 and drew the
//! remainder from the insurance fund on the spot. Past that point funding no longer
//! lowered equity, so a position solvent on unrealized profit was never liquidated,
//! the fund paid its funding every epoch, and the close paid the user the whole profit
//! without recovering any of it.
//!
//! # Width (T2)
//!
//! The payment is an `i128` and is never narrowed: `calc_funding_payment` is total on every
//! reachable state, and so are [`pending_funding_payment`] and every reader that prices it (the
//! cross folds, the liquidation verdict, ADL). A CROSSED settle always lands (the cross wallet is
//! `i128`). An ISOLATED one lands on `pos.margin`, an `i64` bounded below by [`SILO_FLOOR`]: a
//! landing outside `[SILO_FLOOR, i64::MAX]` is refused ("arithmetic overflow (funding: position
//! margin)") before any write, and where another user's call settles the holder in passing it is
//! passed over instead (a maker cancelled `MakerInsolvent`, an ADL winner skipped —
//! [`funding_settlement_fits`]).
//!
//! Three exceptions validate the FINAL silo rather than the landing:
//!
//! * the isolated LIQUIDATION's own settle ([`compute_liquidation_funding_settlement`],
//!   [`SiloOverflow::Liquidation`]) is total: a debt that would take the silo below `SILO_FLOOR`
//!   floors it there, the excess absorbed by the insurance fund as bad debt; a credit past
//!   `i64::MAX` caps it there, the excess credited to the owner's perp wallet. A funding-bankrupt
//!   position is therefore liquidated, never left unjudgeable (`risk::liquidation`);
//! * a TAKER whose fills REDUCE the position without flipping it settles in that same mode
//!   (amendment H2): so the owner can always close out, in as many steps as `maxQuantity` and the
//!   book require — the T4 quarantine's exit. A MAKER does not: one whose silo cannot land is
//!   passed over (cancelled `MakerInsolvent`) whatever its fill would do;
//! * `addPositionMargin` and `removePositionMargin` take the landing exactly and need only what
//!   they LEAVE to fit ([`compute_funding_settlement_exact`], amendment Q2).
//!
//! # A position CROSSED in force (cross margin P2)
//!
//! Everything above describes an ISOLATED position. A CROSSED one has no silo (`pos.margin == 0`,
//! asserted at `storage::save_position`), so its funding settles into the account's CROSS WALLET
//! (`perp_wallet_balance`), either sign, through zero if it must — Binance's cross model, where
//! FUNDING FEE moves `crossWalletBalance` and nothing else. Until it is settled the account fold
//! already counts it (`cWB = W + Σ_C PF`, `margin::view::cross_fold`), so settling moves no
//! account-level quantity: it only turns a pending amount into a booked one.
//!
//! Its events are Binance's B-only push (`ACCOUNT_UPDATE m=FUNDING_FEE` "without any position P
//! message", cross report F32): `FundingSettled`, then the `AccountBalanceChanged(FUNDING_FEE)`
//! header carrying the moved wallet — and NO `PositionChanged`, because no field of the position
//! row moved. A path that can settle funding on a cross position must therefore hand
//! [`compute_funding_settlement`] the account it is going to persist.
//!
//! This is what makes isolated margin actually isolated, and it is Binance's
//! measured behaviour: funding hits the position's isolated wallet directly and
//! leaves the cross/free wallet at `0E-8`. Because `margin` is exactly the term the
//! maintenance check reads, funding now MOVES the liquidation price by the verified
//! closed form `dLP = funding / (qty * (MMR - 1))`, i.e. a losing funding stream can
//! push a position into liquidation instead of being subsidised indefinitely by a
//! well-funded wallet that also backs every OTHER market's orders.
//!
//! ⚠️ That `dLP` form is a MEASURED closed form (`binance-margin-verified-model.md` §1.3: predicted
//! `3.7878012048…` vs observed `3.78780120`, error 4.8e-9 — sub-ulp) and is unaffected by §3.7's
//! "component form only" rule, which voids the FLIP-GAP closed forms (`x*` and friends), not this
//! one. It is quoted here only to explain the mechanism: nothing in this module computes an `LP`.
//! Its DENOMINATOR SIGN on a SHORT position is extrapolated, like everything short-side
//! (§6, 「空头侧符号」 — a blocking open item since docs commit `8d179c0`); no code depends on it.
//!
//! ⚠️ Letting `margin` run NEGATIVE is OUR choice, not a measured Binance behaviour. Binance's one
//! funding measurement charged 0.06% of `isolatedWallet`, nowhere near zero, and no evidence covers
//! a charge larger than the silo. What it is consistent with: the closed form is affine in `iw`
//! with no floor, so it stays linear through `iw = 0`. The clamp this replaced made `dLP/dF = 0`
//! below zero.

use alloy_primitives::IntoLogData;
use alloy_sol_types::SolCall;
use crate::host::PerpHost;
use primitives::{Address, Bytes, Log};

use crate::{
        errors::{perp_err, perp_invariant_err, perp_overflow},
    interface::IPerpDex::{
        self, drainDeferredWorkCall, getAveragePremiumIndexCall, getAveragePremiumIndexReturn,
        getFundingStateCall, getFundingStateReturn,
    },
    math::calc_funding_payment,
    storage,
    types::{AccountUpdateReason, Market, PerpPosition},
    PERP_DEX_ADDRESS,
    PerpError,
};

use super::run_deferred_sweeps;

/// A funding settlement computed in memory but NOT yet written (validate-then-apply, #23). The
/// margin credit/charge has already been applied to the caller's in-memory `pos`; the
/// `FundingSettled` payload is carried here for a later [`apply_funding_settlement`], which only
/// LOGS — funding writes nothing of its own. The split lets a caller REJECT between the computation
/// and the commit with no event emitted, and places the funding group exactly where the caller
/// wants it in the event stream.
pub(crate) struct PendingFunding {
    /// The FULL signed payment (T2: `i128`, never narrowed) — `FundingSettled.amount`.
    payment: i128,
    funding_rate: i64,
    user: Address,
    market_id: u64,
    /// The position AFTER the funding credit/charge landed on `margin`, snapshotted at compute
    /// time. Carried so [`apply_funding_settlement`] can emit the `PositionChanged` that pairs
    /// with `FundingSettled` — see the note there for why funding needs one at all. All-scalar
    /// (`PerpPosition` is 9 integers), and only built when `payment != 0`.
    pos: PerpPosition,
    /// `market.{base_decimals, price_decimals}` from the compute-time `Market`, so the apply half
    /// can value `unrealizedProfit` without a second market load. Immutable per market.
    base_decimals: u32,
    price_decimals: u32,
    /// Whether [`apply_funding_settlement`] publishes the position row. `false` — the group is the
    /// header alone — when:
    /// * the position is CROSSED in force: the payment landed on the caller's account wallet, not
    ///   on `pos.margin` (Binance's B-only funding push — see the module docs);
    /// * an ISOLATED silo landed outside its range and only an `add`/`removePositionMargin`'s
    ///   FINAL silo fits (T2, amendments Q2/H2 — [`compute_funding_settlement_exact`]): that row's
    ///   margin cannot be published, and the call's own group right after carries the final row.
    row: bool,
    /// The `AccountBalanceChanged` HEADER for the funding group, captured at compute time.
    ///
    /// # Why it has to be carried rather than read at apply time
    ///
    /// The funding `PositionChanged` needs an account header IMMEDIATELY before it (the
    /// `ACCOUNT_UPDATE` group invariant — see `crate::events`), and at the instant
    /// [`apply_funding_settlement`] runs, the store does NOT hold the post-funding position on any
    /// caller's path: the margin credit/charge landed on the caller's in-memory `pos` and the
    /// `save_position` that persists it comes later (later still on the match path, where the
    /// funding replays out of `MatchRegistry::flush` before the flush writes anything). A header
    /// folded from storage there would report the PRE-funding silo against a post-funding position
    /// row — the exact half-updated snapshot this event's contract forbids.
    ///
    /// So it is derived where the post-funding state actually exists, from
    /// `margin::view::wallet_balances_from_parts` on the compute-time account plus the post-funding
    /// `pos.margin`. An ISOLATED settle touches NO wallet leg (it settles against `pos.margin`
    /// only), so the account half of the payload is the caller's unmodified account and only the
    /// Σ leg moves; a CROSSED settle is the mirror image — the Σ leg is untouched and the cross
    /// wallet carries the payment, on the caller's account, which is the copy it persists.
    snapshot: crate::margin::view::AccountWalletBalances,
}

impl PendingFunding {
    /// The header payload this settlement will publish. Exposed for `MatchRegistry::get_or_load`,
    /// which records it as the user's `last_published` so the flush's mark-clear gate can tell that
    /// the end-of-call drain has nothing to add for a user whose ONLY event was this funding group
    /// (an insolvency-rejected maker is exactly that case).
    pub(crate) fn snapshot(&self) -> &crate::margin::view::AccountWalletBalances {
        &self.snapshot
    }
}

/// The funding `pos` owes or is owed at cumulative index `index`, NOT yet settled: the signed
/// payment [`compute_funding_settlement`] would add to `pos.margin`. Zero for a flat position or
/// one already anchored at `index`.
///
/// The ONE place the pending amount is derived (rounded toward −∞, see the module docs). Exposed
/// so a reader that must judge a position's EFFECTIVE equity without settling it — ADL ranking its
/// counterparties — computes exactly the number the settlement will apply.
pub(crate) fn pending_funding_payment(
    index: i128,
    pos: &PerpPosition,
    market: &Market,
) -> Result<i128, PerpError> {
    pending_funding_of(index, pos.amount, pos.last_funding_index, market)
}

/// [`pending_funding_payment`] from the two position fields it reads, `amount` and
/// `last_funding_index` — the form a cross leg on the account carries them in
/// (`types::CrossLegState`, priced by `margin::view::cross_health`, cross P4). The same
/// expression, so the two can never disagree.
///
/// `i128` and TOTAL on every reachable state (T2): `calc_funding_payment` refuses only a payment
/// within `2^63` of `i128`'s range (and an index delta past it), which no market accrues — so a
/// cross leg's funding can no longer fault the account's health, and an isolated one is judged by
/// the silo it lands in ([`funding_settlement_fits`]), not by its own width.
pub(crate) fn pending_funding_of(
    index: i128,
    amount: i64,
    last_funding_index: i128,
    market: &Market,
) -> Result<i128, PerpError> {
    if amount == 0 || last_funding_index == index {
        return Ok(0);
    }
    let delta = index
        .checked_sub(last_funding_index)
        .ok_or_else(|| perp_overflow("funding: index delta"))?;
    calc_funding_payment(amount, delta, market.base_decimals, market.price_decimals)
}

/// Pure funding computation: reads funding state, settles the signed funding payment IN MEMORY,
/// re-anchors `last_funding_index`, and returns the log payload (`None` if there was no funding
/// event). Performs NO storage writes, so it is safe to call before a validation reject.
///
/// Where the payment lands depends on the position's margin type IN FORCE:
///
/// * ISOLATED — on the in-memory `pos.margin` (which a charge may drive negative — see the module
///   docs). The caller's `UserAccount` is untouched, and `account` below is only READ.
/// * CROSSED — on `account.perp_wallet_balance`, the cross wallet, either sign; `pos.margin` stays
///   0. `account` is then REQUIRED: it is the copy the caller persists, so the payment is saved
///   with it. A cross settle without one is refused as an `[INVARIANT]` (it would drop the payment
///   on the floor); every path that can reach a cross position passes its account — the match
///   registry, ADL winners, `add`/`removePositionMargin`, and the cross liquidation episode
///   (`risk::cross_liquidation`), which settles each market before closing it — and the ISOLATED
///   liquidation path never sees one (both its callers route a cross position to the episode).
///
/// `account` is the caller's already-loaded copy, used to build the group header
/// ([`PendingFunding::snapshot`]) without a second load; for an ISOLATED position pass `None` and
/// it is loaded lazily, and only when funding actually moved money (`payment != 0`), so a
/// write-free scan such as the liquidation sweep's healthy-candidate path still touches no account
/// blob. It must be the state the caller is going to PERSIST for this user (the registry path folds
/// its pending fee credits in before calling), and `pos.margin` on entry must be this market's
/// STORED margin — both hold on every call site, because funding is always the first thing a path
/// settles.
pub(crate) fn compute_funding_settlement<H: PerpHost>(
    context: &mut H,
    user: Address,
    market: &Market,
    pos: &mut PerpPosition,
    account: Option<&mut crate::types::UserAccount>,
) -> Result<Option<PendingFunding>, PerpError> {
    let funding = storage::load_funding_state(context, market.market_id)?;
    settle_funding_in_memory(context, user, market, &funding, pos, account, SiloOverflow::Refuse)
        .map(|(pending, _)| pending)
}

/// The isolated liquidation's APPLY only — the sweep's and `liquidate()`'s
/// (`risk::liquidation::apply_isolated_liquidation`): [`compute_funding_settlement`] in
/// [`SiloOverflow::Liquidation`] mode, so it is TOTAL for any pending payment (T2, D5-d): a debt past
/// [`SILO_FLOOR`] floors the silo there, a credit past `i64::MAX` caps it there, and the excess comes
/// back BESIDE the pending settlement (never inside it — `PendingFunding` rides the match path's
/// events, amendment H7):
///
/// * `to_insurance_fund` — the caller passes it to [`apply_funding_settlement`], which absorbs it
///   between `FundingSettled` and the group header;
/// * `to_wallet` — the caller credits it to the owner's perp wallet after its `save_position`; the
///   group header this settlement publishes already shows it (built off a spilled copy of the
///   account, since this path passes none).
///
/// Only an ISOLATED position comes here (both callers route a CROSSED one to the episode).
pub(crate) fn compute_liquidation_funding_settlement<H: PerpHost>(
    context: &mut H,
    user: Address,
    market: &Market,
    pos: &mut PerpPosition,
) -> Result<(Option<PendingFunding>, SiloExcess), PerpError> {
    let funding = storage::load_funding_state(context, market.market_id)?;
    settle_funding_in_memory(context, user, market, &funding, pos, None, SiloOverflow::Liquidation)
}

/// [`compute_funding_settlement`] in an explicit [`SiloOverflow`] `mode`, returning the excess
/// beside the pending settlement (amendment H7). For the match registry's TAKER
/// (`trading::settlement`'s `get_or_load`), which passes `Liquidation` when its fills reduce its
/// position without flipping it (H2) and `Refuse` otherwise. `account` is the working copy the
/// registry persists: a CAP's `to_wallet` is already credited onto it; a FLOOR's
/// `to_insurance_fund` is the caller's to hand to [`apply_funding_settlement`].
pub(crate) fn compute_funding_settlement_in<H: PerpHost>(
    context: &mut H,
    user: Address,
    market: &Market,
    pos: &mut PerpPosition,
    account: &mut crate::types::UserAccount,
    mode: SiloOverflow,
) -> Result<(Option<PendingFunding>, SiloExcess), PerpError> {
    let funding = storage::load_funding_state(context, market.market_id)?;
    settle_funding_in_memory(context, user, market, &funding, pos, Some(account), mode)
}

/// The isolated-margin transfers' settle — `addPositionMargin` and `removePositionMargin` (T2,
/// amendments Q2/H2): validate the FINAL silo, not the landing. Returns the pending settlement and
/// the post-funding silo `M = margin + payment`, EXACT in `i128`; the caller requires only `M ±
/// amount` to fit `[SILO_FLOOR, i64::MAX]`.
///
/// * `M` inside `[SILO_FLOOR, i64::MAX]` — exactly [`compute_funding_settlement`] (`pos.margin` is
///   `M`).
/// * outside it (an ISOLATED position only; both calls refuse a CROSSED one first) — `pos.margin`
///   is left at its stored value for the caller to set to the final silo, the anchor is re-set, and
///   the group is the `FundingSettled` row and its header (`wb` with `M` in its `Σ` leg, `i128`)
///   WITHOUT the position row, whose `int64` margin cannot carry `M`; the call's own group, right
///   after, carries the final row. For a removal that is the AM-3 receiver's CREDIT (a DEBT that
///   far down never passes its first gate, `M < amount`); for an add, a DEBT past the floor the
///   amount brings back.
///
/// Nothing is written either way: the call refuses or commits after it.
pub(crate) fn compute_funding_settlement_exact<H: PerpHost>(
    context: &mut H,
    user: Address,
    market: &Market,
    pos: &mut PerpPosition,
    account: &mut crate::types::UserAccount,
) -> Result<(Option<PendingFunding>, i128), PerpError> {
    let funding = storage::load_funding_state(context, market.market_id)?;
    let index = funding.cumulative_funding_index;
    let cross =
        crate::margin::margin_type::effective_margin_type(pos) == crate::types::MarginType::Crossed;
    let payment = pending_funding_payment(index, pos, market)?;
    let silo = i128::from(pos.margin)
        .checked_add(payment)
        .ok_or_else(|| perp_overflow("funding: position margin"))?;
    if cross || payment == 0 || isolated_landing(pos.margin, payment, SiloOverflow::Refuse).is_ok() {
        let (pending, _) = settle_funding_in_memory(
            context,
            user,
            market,
            &funding,
            pos,
            Some(account),
            SiloOverflow::Refuse,
        )?;
        return Ok((pending, i128::from(pos.margin)));
    }
    // The silo past its range: published without the row (see the doc), `Σ` carrying `M` exactly.
    let snapshot = crate::margin::view::wallet_balances_from_parts(
        account,
        account.total_position_margin - i128::from(pos.margin) + silo,
        0,
    );
    pos.last_funding_index = index;
    let pending = PendingFunding {
        payment,
        funding_rate: funding.last_funding_rate,
        user,
        market_id: market.market_id,
        snapshot,
        pos: pos.clone(),
        base_decimals: market.base_decimals,
        price_decimals: market.price_decimals,
        row: false,
    };
    Ok((Some(pending), silo))
}

/// [`compute_funding_settlement`] for a holder ANOTHER user's call settles in passing — a maker the
/// match walk reaches — which must not fail that call on this holder's arithmetic: `Ok(None)`, with
/// `pos` and `account` untouched, when the settle cannot be computed
/// ([`funding_settlement_fits`] is false); otherwise `Ok(Some(_))`, exactly what
/// [`compute_funding_settlement`] returns. Storage errors still propagate.
///
/// One `FundingState` read, shared by the check and the settle, so the two judge the same index.
pub(crate) fn compute_funding_settlement_unless_faulted<H: PerpHost>(
    context: &mut H,
    user: Address,
    market: &Market,
    pos: &mut PerpPosition,
    account: &mut crate::types::UserAccount,
) -> Result<Option<Option<PendingFunding>>, PerpError> {
    let funding = storage::load_funding_state(context, market.market_id)?;
    if !funding_settlement_fits(funding.cumulative_funding_index, pos, account, market) {
        return Ok(None);
    }
    settle_funding_in_memory(context, user, market, &funding, pos, Some(account), SiloOverflow::Refuse)
        .map(|(pending, _)| Some(pending))
}

/// Whether [`compute_funding_settlement`] can settle `pos`'s pending funding at cumulative index
/// `index` onto `account` — the holder's own, freshly loaded copy — without an arithmetic fault.
/// Pure, no storage.
///
/// The same expressions as the settle, through the same helper ([`funding_settle_arithmetic`]), so
/// `true` means the settle's only remaining failure is the storage layer. Used where the settle
/// would otherwise `Err` after another user's writes — an ADL winner (`risk::adl`) and a maker
/// the match walk reaches (`trading::settlement::MatchRegistry::get_or_load`) — so such a holder is
/// passed over instead (second-round review, adl-skip-3 / q7-funding-1).
///
/// `false` ONLY for an ISOLATED silo the payment would take outside `[SILO_FLOOR, i64::MAX]` (T2).
/// The payment itself is `i128` and total on every reachable state ([`pending_funding_of`]), and the
/// cross WALLET landing and the group HEADER (`cw + Σ pos.margin`) are `i128` and total too, so a
/// CROSSED holder — or one whose total balance sits near `i64::MAX` — is always settled (it used to
/// be passed over on a payment past `i64`, and before that to halt the sweep through the header
/// alone; under T4 a fault there would skip and quarantine the candidate instead).
pub(crate) fn funding_settlement_fits(
    index: i128,
    pos: &PerpPosition,
    account: &crate::types::UserAccount,
    market: &Market,
) -> bool {
    let Ok(payment) = pending_funding_payment(index, pos, market) else {
        return false;
    };
    payment == 0
        || funding_settle_arithmetic(
            payment,
            crate::margin::margin_type::effective_margin_type(pos)
                == crate::types::MarginType::Crossed,
            pos.margin,
            account.perp_wallet_balance,
            SiloOverflow::Refuse,
        )
        .is_ok()
}

/// The lowest an ISOLATED silo lands at: `−(2^63 − 1)`, not `i64::MIN` (T2). A landing below it is
/// refused ([`isolated_landing`]), so every silo funding writes satisfies `margin ≥ −(2^63 − 1)`.
/// That bound is what keeps an isolated close's deficit `−(release + realized)` inside `u64` for any
/// `realized ≥ i64::MIN` (`trading::settlement::apply_position_fill`), and `vQuote + margin` inside
/// `calc_bankruptcy_price`'s `i128` domain. Only funding can move a margin that low, so with the
/// floor in place the isolated close's "BD double corner" (`vQuote = margin = i64::MIN`) is closed.
pub(crate) const SILO_FLOOR: i64 = -i64::MAX;

/// How an ISOLATED settle treats a silo the payment would take outside `[SILO_FLOOR, i64::MAX]`
/// (T2). A CROSSED settle has no silo — the cross wallet is `i128` — and lands whole either way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SiloOverflow {
    /// Refused before any write: "arithmetic overflow (funding: position margin)". Every path that
    /// opens, increases or flips the position, or moves no quantity — it cannot hold the landing
    /// (amendment Q2) — and a MAKER the walk reaches (passed over instead).
    Refuse,
    /// Floored at [`SILO_FLOOR`] / capped at `i64::MAX`, the excess carried out as a [`SiloExcess`]:
    /// the isolated liquidation's APPLY ([`compute_liquidation_funding_settlement`]), and a TAKER
    /// whose fills REDUCE its position without flipping it — a user close, a `closePosition`
    /// tranche, a reduce-only order, a fired stop (amendment H2, `trading::settlement`'s
    /// `taker_silo_mode`): the close then settles the floored / capped silo exactly as the
    /// liquidation's book leg would (the same exactness, H4/H5), so the owner can close out in as
    /// many steps as `maxQuantity` and the book require.
    Liquidation,
}

/// What a [`SiloOverflow::Liquidation`] landing could not put in the silo. `Default` (both 0) for
/// every landing inside the silo's range, and always in `Refuse` mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SiloExcess {
    /// A DEBT past the floor, `SILO_FLOOR − M`: bad debt the insurance fund absorbs
    /// ([`apply_funding_settlement`], in `u64` pieces).
    pub(crate) to_insurance_fund: u128,
    /// A CREDIT past the cap, `M − i64::MAX`: credited to the owner's perp (cross) wallet.
    pub(crate) to_wallet: i128,
}

/// Where a non-zero `payment` lands an ISOLATED silo of `margin`, and what it could not land: the
/// exact sum `M = margin + payment` when it lies in `[SILO_FLOOR, i64::MAX]`, with no excess.
/// Outside it, by `mode`:
///
/// * [`SiloOverflow::Refuse`] — "arithmetic overflow (funding: position margin)", refused before any
///   write on every path that settles funding (the settle runs first);
/// * [`SiloOverflow::Liquidation`] — `M < SILO_FLOOR` lands at `SILO_FLOOR` with `SILO_FLOOR − M` to
///   the insurance fund (exactly `i64::MIN` too: one unit, open question Q6), `M > i64::MAX` at
///   `i64::MAX` with `M − i64::MAX` to the wallet.
///
/// `M` is formed in `i128` and checked (it can leave `i128` only for a payment within `2^63` of its
/// range). The two excesses are checked subtractions (H12) that cannot fail for any `i128` `M`: the
/// floor's is at most `SILO_FLOOR − i128::MIN = 2^127 − 2^63 + 1`, the cap's below `i128::MAX`.
pub(crate) fn isolated_landing(
    margin: i64,
    payment: i128,
    mode: SiloOverflow,
) -> Result<(i64, SiloExcess), PerpError> {
    let overflow = || perp_overflow("funding: position margin");
    let m = i128::from(margin).checked_add(payment).ok_or_else(overflow)?;
    if let Some(v) = i64::try_from(m).ok().filter(|&v| v >= SILO_FLOOR) {
        return Ok((v, SiloExcess::default()));
    }
    match mode {
        SiloOverflow::Refuse => Err(overflow()),
        SiloOverflow::Liquidation if m < i128::from(SILO_FLOOR) => {
            let debt = i128::from(SILO_FLOOR).checked_sub(m).ok_or_else(overflow)?;
            Ok((SILO_FLOOR, SiloExcess { to_insurance_fund: debt.unsigned_abs(), to_wallet: 0 }))
        }
        SiloOverflow::Liquidation => {
            let credit = m.checked_sub(i128::from(i64::MAX)).ok_or_else(overflow)?;
            Ok((i64::MAX, SiloExcess { to_insurance_fund: 0, to_wallet: credit }))
        }
    }
}

/// The arithmetic of settling a non-zero `payment`: `(margin, cross wallet, excess)` after it lands
/// — on the cross wallet for a `cross` position, on the silo otherwise ([`isolated_landing`], in
/// `mode`). An `Err` here is the settle's only arithmetic failure, and on a reachable state it can
/// only be the ISOLATED silo's in `Refuse` mode: [`settle_funding_in_memory`] runs it first and
/// [`funding_settlement_fits`] alone.
///
/// The cross wallet is `i128`, so its landing is exact (checked: it could leave `i128` only within
/// a payment's own unreachable bound), in either mode. The group header the settle publishes
/// (`wb = cw' + Σ_other + margin'`, [`crate::margin::view::total_wallet_balance`]) is `i128` and
/// total, so it is not checked here.
fn funding_settle_arithmetic(
    payment: i128,
    cross: bool,
    margin: i64,
    cross_wallet: i128,
    mode: SiloOverflow,
) -> Result<(i64, i128, SiloExcess), PerpError> {
    if cross {
        let wallet = cross_wallet
            .checked_add(payment)
            .ok_or_else(|| perp_overflow("funding: cross wallet"))?;
        Ok((margin, wallet, SiloExcess::default()))
    } else {
        let (margin, excess) = isolated_landing(margin, payment, mode)?;
        Ok((margin, cross_wallet, excess))
    }
}

/// The body of [`compute_funding_settlement`], on a `FundingState` the caller has read, in `mode`
/// ([`SiloOverflow`]). Returns the pending settlement and what the silo could not hold — always
/// `SiloExcess::default()` but for an ISOLATED landing outside the silo's range in `Liquidation`
/// mode. Its `to_wallet` is credited onto `account` when the caller passed one (the copy it
/// persists, as a CROSSED payment is); with `None` the CALLER credits it, and the header below is
/// built off a spilled copy so it already shows it.
fn settle_funding_in_memory<H: PerpHost>(
    context: &mut H,
    user: Address,
    market: &Market,
    funding: &crate::types::FundingState,
    pos: &mut PerpPosition,
    account: Option<&mut crate::types::UserAccount>,
    mode: SiloOverflow,
) -> Result<(Option<PendingFunding>, SiloExcess), PerpError> {
    let index = funding.cumulative_funding_index;
    // The index's MIRROR on the stored `Market` (what the account folds price pending funding from,
    // without loading `FundingState`) must equal the source of truth read just above. Compared
    // against a FRESH read of the stored blob, not the caller's `market`, which may be a copy taken
    // earlier in the call. `storage::save_funding_state` is the one writer of both.
    #[cfg(debug_assertions)]
    if let Some(stored) = storage::load_market_ref(context, market.market_id)? {
        debug_assert_eq!(
            stored.cumulative_funding_index, index,
            "funding: market {} mirrors cumulative funding index {} but FundingState holds {index}",
            market.market_id, stored.cumulative_funding_index
        );
    }

    let mut pending = None;
    let mut silo_excess = SiloExcess::default();
    let payment = pending_funding_payment(index, pos, market)?;
    if payment != 0 {
        // `pos.margin` BEFORE funding moves it — the anchor for the header's Σ leg. Pre-funding is
        // the right anchor precisely because the stored aggregate is pre-funding too.
        let margin_before = pos.margin;
        let cross = crate::margin::margin_type::effective_margin_type(pos)
            == crate::types::MarginType::Crossed;
        let snapshot = if cross {
            // CROSSED: the whole payment, either sign, lands on the cross wallet — through zero if
            // it must, exactly like a realized loss (`settlement::apply_position_fill`). The
            // position has no silo to put it in.
            let Some(account) = account else {
                return Err(perp_invariant_err(
                    "funding: a CROSSED position settled without its account (the payment \
                     belongs to the cross wallet)",
                ));
            };
            // The landing, through the helper `funding_settlement_fits` runs (exact for a cross
            // wallet). The header built below is total.
            let (_, wallet, _) = funding_settle_arithmetic(
                payment,
                true,
                margin_before,
                account.perp_wallet_balance,
                mode,
            )?;
            account.perp_wallet_balance = wallet;
            let other_market_margin = account.total_position_margin - i128::from(margin_before);
            crate::margin::view::wallet_balances_from_parts(
                account,
                other_market_margin,
                pos.margin,
            )
        } else {
            // ISOLATED: the WHOLE payment, either sign, lands on the position's own margin. A
            // credit makes the receiver safer; a charge bites the position that owes it — through
            // zero if it must, because a debt that stopped lowering equity at zero is precisely the
            // subsidy this rule removed (module docs). No wallet leg and no insurance-fund leg —
            // except, in `Liquidation` mode, for what the silo's range cannot hold (`SiloExcess`).
            let (margin, excess) = isolated_landing(margin_before, payment, mode)?;
            pos.margin = margin;
            silo_excess = excess;
            let spill = |a: &mut crate::types::UserAccount| {
                a.perp_wallet_balance = a
                    .perp_wallet_balance
                    .checked_add(excess.to_wallet)
                    .ok_or_else(|| perp_overflow("funding: cross wallet"))?;
                Ok::<(), PerpError>(())
            };
            // The group header, off the post-funding position. Lazy account load: only reached
            // when funding really moved money.
            match account {
                Some(a) => {
                    // A credit past the cap lands on the caller's copy, which it persists.
                    if excess.to_wallet != 0 {
                        spill(a)?;
                    }
                    crate::margin::view::wallet_balances_from_parts(
                        a,
                        a.total_position_margin - i128::from(margin_before),
                        pos.margin,
                    )
                }
                None => {
                    let base = storage::load_account_ref(context, user)?;
                    let spilled;
                    let a: &crate::types::UserAccount = if excess.to_wallet != 0 {
                        // The caller credits the wallet itself; the header shows it already.
                        let mut copy = (*base).clone();
                        spill(&mut copy)?;
                        spilled = copy;
                        &spilled
                    } else {
                        &base
                    };
                    crate::margin::view::wallet_balances_from_parts(
                        a,
                        a.total_position_margin - i128::from(margin_before),
                        pos.margin,
                    )
                }
            }
        };
        pending = Some(PendingFunding {
            payment,
            funding_rate: funding.last_funding_rate,
            user,
            market_id: market.market_id,
            snapshot,
            // Post-funding snapshot. `last_funding_index` is re-anchored below and is not a field
            // of `PositionChanged`, so taking it here loses nothing the log reports.
            pos: pos.clone(),
            base_decimals: market.base_decimals,
            price_decimals: market.price_decimals,
            row: !cross,
        });
    }

    // Always re-anchor — covers flat positions and freshly opened legs so they
    // do not retroactively accrue funding from before they existed.
    pos.last_funding_index = index;
    Ok((pending, silo_excess))
}

/// Commits a [`PendingFunding`]: emits the `FundingSettled` log and its `ACCOUNT_UPDATE` group.
/// Writes only the insurance fund, and only for a liquidation's floor excess (`if_excess`, the
/// [`SiloExcess::to_insurance_fund`] of [`compute_liquidation_funding_settlement`]; `0` on every
/// other path) — the margin move is persisted by the caller's own `save_position` — and it MUST
/// still run only after the caller has decided to commit (all rejects passed), so a refused call
/// publishes no funding events.
pub(crate) fn apply_funding_settlement<H: PerpHost>(
    context: &mut H,
    p: PendingFunding,
    if_excess: u128,
) -> Result<(), PerpError> {
    let mark_price = storage::load_mark_price(context, p.market_id)?;
    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::FundingSettled {
            marketId: p.market_id,
            user: p.user,
            fundingRate: p.funding_rate,
            amount: p.payment,
            markPrice: mark_price,
        }
        .to_log_data(),
    });
    // ── A liquidation's FLOOR excess: bad debt the silo could not hold (T2, D5-d) ────────────────
    //
    // Absorbed HERE, between `FundingSettled` and its group header, so the rows read in order: the
    // payment, the fund taking what `−(2^63 − 1)` cannot carry (`InsuranceFundChanged` with
    // `delta < 0` / `InsuranceFundDepleted`), then the account and the floored silo. In `u64` pieces
    // (`InsuranceFundDepleted.badDebt` is one): one absorption whenever the excess fits. The header
    // still immediately precedes the position row, so the group's adjacency holds. Zero — no row,
    // no write — on every other path.
    let mut left = if_excess;
    while left > 0 {
        let piece = u64::try_from(left).unwrap_or(u64::MAX);
        left -= u128::from(piece);
        crate::risk::absorb_bad_debt_into_insurance_fund(context, p.market_id, piece)?;
    }

    // ── Why funding also emits `PositionChanged` ─────────────────────────────────────────────
    // Funding moves `pos.margin`, which is exactly `ACCOUNT_UPDATE.a.P[].iw`. The docs list
    // `FundingSettled` as a source for `ACCOUNT_UPDATE`, and that payload now CARRIES the position
    // array (the `@position` stream was removed), so a funding settle that emitted no position row
    // would publish a `B[]` with no `P[]` entry for the position whose `iw` just changed —
    // `save_position` marks the account snapshot dirty, so the account update fires either way.
    //
    // On most paths a later `PositionChanged` would have covered it (a fill, a margin add/remove,
    // a liquidation close), but NOT on all of them: a maker whose fill is rejected as
    // open-into-insolvency (`MakerFillOutcome::Rejected`) has its funding computed at
    // `MatchRegistry::get_or_load`, flushed to storage with the rest, and no `PositionChanged`
    // pushed for it. Emitting from here — the ONE place that knows funding actually moved money —
    // closes that hole for every caller at once instead of asking each of them to remember.
    //
    // The alternative (let the indexer derive the new `iw` by applying `amount` to its own last
    // known value) would now work — `amount` IS the margin move, exactly, with no clamp — but it
    // would make every consumer track every position's `iw` itself, and would still leave the
    // insolvency-rejected maker above with no row. The after-image costs one log.
    //
    // Cost: one extra log per position per funding epoch (`payment != 0` is the gate, i.e. only
    // the first touch after an epoch boundary), and it lands immediately BEFORE the caller's own
    // `PositionChanged` where there is one. Both are after-images; last-one-wins per
    // `(user, marketId)` is already how this event has to be read.
    //
    // Valued at the same `mark_price` the `FundingSettled` above reports, so the two agree.
    //
    // ── The group HEADER goes here, not before `ApplyFunding` ────────────────────────────────────
    // The `ACCOUNT_UPDATE` group invariant (`crate::events`) is an ADJACENCY rule: the header's
    // position rows are the ones IMMEDIATELY after it, terminated by the first other event. The
    // `FundingSettled` row above is another event, so a header emitted at the top of this function
    // would close with ZERO positions and orphan the row below it. Emitting it right here is what makes the pair a group; the payload
    // was captured at compute time (see `PendingFunding::snapshot`).
    // `FundingFee` — Binance's value for exactly this: a funding settlement moved `pos.margin` (an
    // isolated position) or the cross wallet (a cross one).
    storage::log_account_snapshot(context, p.user, &p.snapshot, AccountUpdateReason::FundingFee);
    // ── A CROSSED settle publishes NO position row ──────────────────────────────────────────────
    //
    // Binance pushes cross funding as `ACCOUNT_UPDATE m=FUNDING_FEE` with the balance only,
    // "without any position P message" (cross report F32), and the reason above is why: every
    // field of a cross position's row — `amount`, `vQuote`, `margin` (0), the entry and the PnL —
    // is exactly what it was, and only the wallet in the header moved. So the group is the header
    // alone, a 0-position group whose payload is new (the wallet moved by `payment != 0`).
    if p.row {
        crate::events::emit_position_changed_at_mark(
            context,
            p.user,
            p.market_id,
            &p.pos,
            mark_price,
            p.base_decimals,
            p.price_decimals,
            0,
            0,
        )?;
    }
    Ok(())
}

/// Behaviour-preserving combined settle (compute + immediate apply). For callers that do NOT need
/// to reject between the two (matching settlement, liquidation). Callers that can still refuse
/// (margin add/remove) instead use [`compute_funding_settlement`] + [`apply_funding_settlement`]
/// with their rejects in between, so a refused op publishes no funding events.
///
/// ISOLATED positions only: it holds no account, and a CROSSED position's payment belongs to one
/// (it is refused as an `[INVARIANT]`, see [`compute_funding_settlement`]).
pub(crate) fn settle_position_funding<H: PerpHost>(
    context: &mut H,
    user: Address,
    market: &Market,
    pos: &mut PerpPosition,
) -> Result<(), PerpError> {
    if let Some(pending) = compute_funding_settlement(context, user, market, pos, None)? {
        apply_funding_settlement(context, pending, 0)?;
    }
    Ok(())
}

// ── Funding state ─────────────────────────────────────────────────────────────

/// `getFundingState(uint64 marketId) returns (int64 fundingRate, uint64 fundingInterval, uint64 nextFundingTime)`
pub fn run_get_funding_state<H: PerpHost>(
    input_bytes: &[u8],
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = getFundingStateCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("getFundingState: invalid calldata"))?;
    let state = storage::load_funding_state(context, args.marketId)?;
    let market = storage::load_market_ref(context, args.marketId)?
        .ok_or_else(|| perp_err("getFundingState: unknown market"))?;
    Ok(Bytes::from(getFundingStateCall::abi_encode_returns(
        &getFundingStateReturn {
            fundingRate: state.last_funding_rate,
            fundingInterval: market.funding_interval,
            nextFundingTime: state.next_funding_ts,
        },
    )))
}

/// `drainDeferredWork(uint64 marketId) returns (bool moreRemaining)`
///
/// PERMISSIONLESS. See the ABI doc for why it exists and what it deliberately does not do.
///
/// The fast path — `Market.deferred_work == 0` — is one market read and a return, which is what
/// makes a per-block keeper poll affordable. It is NOT gated on a timestamp: being able to run more
/// often than `priceUpdateInterval` is the entire point.
///
/// On a market whose EFFECTIVE trading status is HALTED it returns `false` and does nothing, the
/// bit set or not (emergency stop).
pub fn run_drain_deferred_work<H: PerpHost>(
    input_bytes: &[u8],
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = drainDeferredWorkCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("drainDeferredWork: invalid calldata"))?;

    let market = storage::load_market_ref(context, args.marketId)?
        .ok_or_else(|| perp_err("drainDeferredWork: unknown market"))?;

    if market.deferred_work == 0 {
        return Ok(Bytes::from(drainDeferredWorkCall::abi_encode_returns(
            &false,
        )));
    }
    // The emergency stop (spec §4, §5): on a market whose EFFECTIVE status is HALTED the sweeps do
    // not run, so there is nothing to drain — `false`, nothing run and nothing written, so a
    // keeper's `while (drain())` ends at once instead of spinning through the halt. The bit stays
    // as the last tick left it: the first drain or tick after the market resumes does the work.
    // After the fast path, so a clean market's poll still costs one market read.
    let status = storage::effective_trading_status(context, &market)?;
    if status.is_halted() {
        return Ok(Bytes::from(drainDeferredWorkCall::abi_encode_returns(
            &false,
        )));
    }

    // `market.mark_price` is the mark the last oracle tick stored and nothing since has moved it,
    // so the band centre and the maintenance check are the ones the interrupted sweep was using.
    // No re-load dance is needed here, unlike `apply_index_price_update`, precisely because this
    // call does not write a new mark first.
    let mark_price = market.mark_price;
    // The seq that mark was written at: the trailing step re-runs at the same `(seq, mark)` and so
    // changes nothing (it is idempotent there), which is the whole of what the drain needs from it.
    // The MARK's window (`mark_ts`), not the index's: on a market resumed from a halt, before its
    // first push, halted pushes have moved the index's timestamp past the frozen mark's window.
    let seq = storage::load_index_price_state(context, args.marketId)?.mark_ts();
    // v46 C (spec Q38, C8): the `Market` mirror of the mark's window never trails the state's.
    // `>=`, not `==`: a fixture that sets a mark with `storage::save_mark_price` after a push
    // stamps the block time; every production path writes the two together.
    debug_assert!(
        market.mark_ts >= seq,
        "market {}: Market.mark_ts {} trails IndexPriceState::mark_ts {seq}",
        args.marketId,
        market.mark_ts
    );
    let report =
        run_deferred_sweeps(context, args.marketId, &market, seq, mark_price, false, status)?;
    // v46 F (spec Q72, Q74): the backlog row after the sweep. Reaching here, the bit was set, so a
    // drain that sweeps always reports — the closing row included.
    if let Some(report) = report {
        report.emit(context, args.marketId);
    }
    let more = report.is_some_and(|r| r.deferred);

    Ok(Bytes::from(drainDeferredWorkCall::abi_encode_returns(&more)))
}

/// `getAveragePremiumIndex(uint64 marketId) returns (int128 avgPremiumIndex, uint64 sampleCount)`
///
/// The accumulator's `i128` average, not narrowed (T2: every sample is at most `math::PI_CAP`).
pub fn run_get_average_premium_index<H: PerpHost>(
    input_bytes: &[u8],
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = getAveragePremiumIndexCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("getAveragePremiumIndex: invalid calldata"))?;
    storage::load_market_ref(context, args.marketId)?
        .ok_or_else(|| perp_err("getAveragePremiumIndex: unknown market"))?;
    let acc = storage::load_premium_accumulator(context, args.marketId)?;
    Ok(Bytes::from(getAveragePremiumIndexCall::abi_encode_returns(
        &getAveragePremiumIndexReturn {
            avgPremiumIndex: acc.average()?,
            sampleCount: acc.sample_count,
        },
    )))
}
