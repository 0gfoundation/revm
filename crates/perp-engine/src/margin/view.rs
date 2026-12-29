//! Derived margin layer — the single source of every open-order margin number in the engine.
//!
//! # What this is
//!
//! Binance USDⓈ-M stores only a small ledger (`walletBalance`, per-position `isolatedWallet`,
//! `positionAmt`, `entryPrice`) and **derives** every margin quantity on read. We now do the same:
//! the six escrow fields this module used to merely *report against* (`margin_reserved`,
//! `margin_reserved_notional`, `buy/sell_side_margin_reserved`, `buy/sell_side_reserved_notional`)
//! are GONE, nothing is debited from the wallet when an order rests, and the open-order
//! requirement is computed here, on demand, from `(N, Bid, Ask, L)`.
//!
//! So this is no longer a pure read layer: [`derived_available_balance`] is the **admission
//! basis** every order gate in the engine asks, and [`derived_withdrawable_balance`] its
//! money-out companion (cross P2b: `X`, which no unrealized profit reaches). Both still write
//! nothing — every loader they call is a `_ref` (cache-fill, never dirty-mark) reader, so they
//! enter no key into the block delta — but their ANSWERS decide accept/reject.
//!
//! ```text
//! Bid            = pos.total_buy_notional      Σ resting buys  qty × frozen assuming price
//! Ask            = pos.total_sell_notional     Σ resting sells qty × frozen assuming price
//! N              = trunc(positionAmt × mark)                            ← the only LIVE input
//! ooIM(market)   = ROUND_UP(max(|N + Bid|, |N − Ask|) / L) − ROUND_UP(|N| / L)
//! available      = perp_wallet_balance − Σ_markets ooIM(market)
//! ```
//!
//! summed over the per-user market index (the only enumerable set of a user's markets). That is
//! the basis for an account with no position CROSSED in force; the cross fold
//! ([`cross_fold`], cross margin P2) generalises it to Binance's `A` and `X`.
//! `perp_wallet_balance` is the analogue of Binance's `crossWalletBalance`: position margin has
//! been physically moved out of it, the open-order requirement has NOT.
//!
//! # `Bid` and `Ask` are FROZEN per order; `N` is not
//!
//! Each resting order's contribution is fixed when it comes to rest, at its **Assuming Price** — its
//! limit price for a buy, `max(max(⌈lastTraded × 1.0015⌉, mark), limit)` for a sell — and never
//! re-resolved (`types::OrderEntry::assuming_price`; MEASURED, R12,
//! `misc/binance-flip-and-admission.md` §3.13). So both aggregates are read O(1) off the position
//! blob and this layer touches no order list and no `MarketHot` at all. The read-time `T`
//! resolution and the ascending-prefix re-fold that used to live here are GONE — they implemented
//! the `H_live` hypothesis R12 refuted by 1939 quanta.
//!
//! ⚠️ **That does NOT make `ooIM` frozen.** `N` is recomputed from the current mark on every
//! evaluation, so the requirement still moves with the mark whenever the position is non-flat —
//! independently measured (R10's 15 dense snapshots; R8's 4-second verdict flip). Only at `N = 0`
//! does `ooIM` degenerate to a constant, and that is the single branch R12 measured; the claim
//! 「挂单的托管是个常数」must not be extrapolated past it.
//!
//! The staleness this buys is deliberate and is the exposure the docs name: rest a sell, let the
//! market run 5%, and its `Ask` term still reflects the old print while an equivalent NEW order
//! would cost more. 「我们自己的账必须存下单时的值,不能每次重算。」
//!
//! # Formula source
//!
//! `misc/binance-margin-verified-model.md` §1.1 (the formula set) and §2 (the rounding model),
//! plus `misc/binance-v3-account-balance-field-reference.md` §2/§4 (field-by-field, with the
//! discriminating mainnet samples). Every rounding mode below cites the evidence that settled
//! it. One behaviour of Binance's is deliberately **not** copied — see [`run_get_account_margin`]
//! (`availableBalance` is not clamped at zero).
//!
//! ⚠️ **What is NOT measured:** all ten mainnet runs behind the formula used a LONG position, so the
//! form the joint `max()` takes for a SHORT (`N < 0`) is EXTRAPOLATED — a **BLOCKING** open item per
//! §6 (「空头侧符号」) since docs commit `8d179c0`. [`crate::math::open_order_margin`] carries the
//! full note; [`position_derived_margin`] marks the one place the sign enters.

use alloy_sol_types::SolCall;
use primitives::{Address, Bytes};

use crate::host::PerpHost;
use crate::{
    errors::{perp_err, perp_invariant_err, perp_overflow},
    interface::IPerpDex::{getAccountMarginCall, getAccountMarginReturn, getPositionRiskCall},
    math::{calc_value_i64, checked_u64_to_i64, maintenance_margin, open_order_margin},
    storage, PerpError,
};

/// Only the debug-only Bid/Ask oracle in [`compute_margin_info`] folds the raw order lists; the
/// production path reads the maintained aggregates.
#[cfg(debug_assertions)]
use crate::math::sum_side_totals;

/// Prefix a `math::` error from the shared ooIM helper with the caller that hit it, so the two
/// call sites (the `marginInfo` read path and the admission-path Σ walk) stay distinguishable in a revert
/// string. Fatals propagate verbatim — only business rejects are reshaped, and they keep their
/// sub-kind ([`relabel_reject`]).
fn relabel_derived(e: PerpError, who: &str) -> PerpError {
    match e {
        PerpError::Reject(m) => relabel_reject(m, format_args!("{who}")),
        other => other,
    }
}

/// Re-label a `Reject` text with `label`, keeping its sub-kind tag FIRST (T2, challenge H11c): an
/// arithmetic overflow stays one — `arithmetic overflow (<label>: <site>)`, so `is_overflow()` and
/// the batch's `ArithmeticGuard` still see it — and an invariant keeps its `[INVARIANT] ` prefix at
/// the front, where every reader looks for it. Any other text becomes `<label>: <text>`.
fn relabel_reject(m: String, label: core::fmt::Arguments<'_>) -> PerpError {
    const INVARIANT: &str = "[INVARIANT] ";
    if let Some(site) = m
        .strip_prefix(perp_core::error::OVERFLOW_REJECT_PREFIX)
        .and_then(|s| s.strip_suffix(')'))
    {
        return perp_overflow(format_args!("{label}: {site}"));
    }
    match m.strip_prefix(INVARIANT) {
        Some(rest) => perp_invariant_err(format!("{label}: {rest}")),
        None => perp_err(format!("{label}: {m}")),
    }
}

/// Maximum number of market ids `getAccountMargin` will fold in one call.
///
/// The array is caller-supplied and the selector's gas is flat, so it needs a bound. 64 is the
/// same order as `MAX_BATCH_PLACE`; a client with more markets than this pages the call.
pub const MAX_MARGIN_INFO_MARKETS: usize = 64;

/// Every Binance-shaped margin quantity for one `(user, market)`, plus the three of ours the
/// caller compares them against. Field-for-field the payload of
/// [`crate::interface::IPerpDex::AccountPosition`] minus its `marketId` — the row `getPositionRisk`
/// and every element of `getAccount`'s `positions[]` encode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MarginInfo {
    // ── inputs (returned so the caller can recompute every derived field locally) ──
    /// Market mark price, in the market's `price_decimals` fixed-point units.
    pub mark_price: u64,
    /// Signed net position in base units (positive = long).
    pub position_amt: i64,
    /// Virtual quote balance; `entry = -v_quote_balance / position_amt`, returned decoded as
    /// [`Self::entry_price`].
    pub v_quote_balance: i64,
    /// Position leverage, floored at 1.
    pub leverage: u64,
    /// `Bid` — Σ `qty × frozen Assuming Price` over the user's resting BUYS in this market (a long
    /// order's Assuming Price is its limit price, so there is no markup here).
    pub bid_notional: u64,
    /// `Ask` — Σ `qty × frozen Assuming Price` over resting SELLS, each order's price fixed at
    /// `max(T, limit)` when it came to rest (`T` = [`crate::math::assuming_price_floor`]). Mainnet R10
    /// measured Binance's own reported `askNotional / q == limit × 1.0015` for a sell resting below
    /// `T`, and R12 measured that the value then does not move.
    pub ask_notional: u64,
    // ── derived, Binance formulas ──
    /// Binance `entryPrice` — the position's volume-weighted average entry,
    /// `-v_quote_balance / position_amt` in the market's `price_decimals` units. `0` when the
    /// position is flat.
    ///
    /// Produced by [`crate::math::calc_entry_price`], which is also what the `PositionChanged`
    /// event calls: one derivation, so the event and every `AccountPosition` row agree digit for
    /// digit.
    pub entry_price: u64,
    /// `N = trunc(|positionAmt| × markPrice)`.
    pub notional: u64,
    /// `positionAmt × (markPrice − entryPrice)`, truncated toward zero.
    pub unrealized_profit: i64,
    /// `isolatedWallet + unrealizedProfit` — position EQUITY at mark, not a balance. `i128` (T2):
    /// the sum of two `i64`s, exact — a silo near `i64::MAX` in profit is reported, not refused.
    pub isolated_margin: i128,
    /// `ROUND_UP(N / L)`.
    pub position_initial_margin: u64,
    /// `initialMargin − positionInitialMargin`. `u128` (T2, [`crate::math::OpenOrderMargin`]).
    pub open_order_initial_margin: u128,
    /// `ROUND_UP(max(|N + Bid|, |N − Ask|) / L)` — the joint requirement. `u128` (T2): past `u64`
    /// at leverage 1 with a full side resting.
    pub initial_margin: u128,
    /// Maintenance margin at `N` under this market's tier table.
    pub maint_margin: u64,
    /// The position's own allocated margin — our `isolatedWallet`.
    pub position_margin: i64,
    /// The mark price at which this position **IS** liquidatable (greatest such price for a long,
    /// least for a short); `0` when there is none.
    ///
    /// From [`crate::math::calc_liquidation_price`], which BISECTS the very predicate `liquidate()`
    /// enforces ([`crate::math::is_above_maintenance_margin`]) rather than restating it as a
    /// formula — see that function for the monotonicity argument, the conservative rounding, and
    /// the three distinct states `0` collapses.
    ///
    /// # Why it lives IN `MarginInfo` and not in a wrapper beside it
    ///
    /// It was briefly a sixteenth number held OUTSIDE this struct, on the theory that `MarginInfo`
    /// should stay exactly the set two surfaces share. That inverted: `MarginInfo` is now exactly
    /// the set the ONE surface encodes (`interface::IPerpDex::AccountPosition`, which
    /// `getPositionRisk` and `getAccount`'s `positions[]` both return), so a number reported on that
    /// row belongs here or it is plumbed by hand to every construction site — which is a second
    /// derivation waiting to happen.
    ///
    /// It is also the only home where it costs NOTHING to obtain: [`margin_info_of`] already holds
    /// the market's tier table and the position's `(amount, v_quote_balance, margin)` triple, so the
    /// search adds **zero storage loads** and cannot describe a different position than the row it
    /// sits in.
    pub liquidation_price: u64,
    /// `cr` — the LIFETIME realised PnL for this `(user, market)`, read verbatim off
    /// [`crate::types::PerpPosition::cumulative_realized_pnl`].
    ///
    /// It is here for the same reason `liquidation_price` is (see the note above it): `MarginInfo`
    /// is exactly the set [`crate::interface::IPerpDex::AccountPosition`] encodes, and a number
    /// reported on that row belongs here or it gets plumbed by hand to every construction site.
    ///
    /// **The only field in this struct that is not a function of the CURRENT position.** Everything
    /// else is recomputed from `(mark, amount, vQuote, margin, leverage, Bid, Ask)` and goes to zero
    /// when the position does; this one is a stored lifetime total that deliberately survives the
    /// close, so a flat row can legitimately carry a non-zero value. Nothing derives from it and it
    /// enters no Σ — the account-level fold has no `cr` term, because summing lifetime PnL across
    /// markets is not a quantity Binance's account payload reports. `i128`, like the stored field
    /// (and the `int128` ABI field it encodes into).
    pub cumulative_realized_pnl: i128,
    /// The margin type IN FORCE ([`crate::types::MarginType`]'s wire code) — from
    /// [`crate::margin::margin_type::effective_margin_type`], the gate every surface shares, never
    /// the raw
    /// stored byte: CROSSED (`0`) for a position whose owner never chose (Binance's default).
    pub margin_type: u8,
}

/// The derived open-order requirement for ONE `(market, position)` pair, computed from
/// IN-MEMORY values only — no storage access.
///
/// This is the single entry point through which every ooIM number in the engine is produced: the
/// row read path calls it on a stored position, and the admission gates call it on
/// the in-memory post-operation position they are about to write. Anything that needs an ooIM and
/// does not come through here is a second implementation and must be deleted.
///
/// `Bid`/`Ask` come from the two maintained per-side aggregates on `pos` (proven equal to the
/// resting-order fold at each entry's FROZEN Assuming Price; see [`compute_margin_info`]), `N` from
/// `pos.amount` at `market.mark_price`, and `L` from `pos.leverage` — UNCAPPED by the tier table
/// (see the "Why no tier cap" note on [`crate::math::open_order_margin`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PositionDerivedMargin {
    /// `N` — signed position notional at MARK, truncated toward zero. The only LIVE input.
    pub signed_notional: i64,
    /// `Bid` — Σ (remaining qty × frozen Assuming Price) over resting buys.
    pub bid_notional: u64,
    /// `Ask` — Σ (remaining qty × frozen Assuming Price) over resting sells.
    pub ask_notional: u64,
    /// PIM / IM / ooIM at the position's own leverage.
    pub margin: crate::math::OpenOrderMargin,
}

/// Compute [`PositionDerivedMargin`] for one `(market, position)`. Pure function, no storage.
///
/// # This is where the POSITION'S SIGN enters the derived margin — and it is the ONLY place
///
/// The sign of `pos.amount` reaches the formula through exactly one channel, the `calc_value_i64`
/// below, which preserves it (`i128` division truncates TOWARD ZERO, so a short yields exactly
/// `−trunc(|amount| × mark)` — the same magnitude as the long case). Everything downstream is
/// [`crate::math::open_order_margin`]'s three uses of it: `n + bid`, `n − ask`, and the sign-free
/// `|n|` of `PIM`.
///
/// `Bid` and `Ask` are keyed to the ORDER's side and never to the position's, so the position sign
/// does **not** enter them: `pos.total_buy_notional` is the buy fold whether the position is long,
/// short or flat, and the Assuming-Price markup is baked into resting SELLS on the same basis.
///
/// ⚠️ The short-side (`pos.amount < 0`) form of the joint `max()` is **EXTRAPOLATED**, and
/// `misc/binance-margin-verified-model.md` §6 classifies it as a **BLOCKING** open item as of docs
/// commit `8d179c0`. See the dedicated section on [`crate::math::open_order_margin`] before
/// touching anything here.
pub fn position_derived_margin(
    market: &crate::types::Market,
    pos: &crate::types::PerpPosition,
) -> Result<PositionDerivedMargin, PerpError> {
    // ── SIGN ENTRY POINT (the only one) ──
    // `pos.amount` is signed and its sign survives into `N`; see the doc comment above.
    let signed_notional = calc_value_i64(
        market.mark_price,
        pos.amount,
        market.base_decimals,
        market.price_decimals,
    )?;
    let (bid_notional, ask_notional) = (pos.total_buy_notional, pos.total_sell_notional);
    Ok(PositionDerivedMargin {
        signed_notional,
        bid_notional,
        ask_notional,
        margin: open_order_margin(
            signed_notional,
            bid_notional,
            ask_notional,
            // `pos.leverage` may be a defaulted/corrupt 0; `open_order_margin` floors it at 1.
            pos.leverage,
        )?,
    })
}

/// `ooIM` for one `(market, position)` — the requirement the position's RESTING ORDERS add, on
/// top of what the position alone already needs. The quantity every gate sums. `u128`, exact
/// (T2): `< 2^65`, so the `as i128` every gate applies to it is exact too.
#[inline]
pub fn position_open_order_margin(
    market: &crate::types::Market,
    pos: &crate::types::PerpPosition,
) -> Result<u128, PerpError> {
    Ok(position_derived_margin(market, pos)?
        .margin
        .open_order_initial_margin)
}

// ── Assuming-Price resolution (PLACEMENT-TIME ONLY) ───────────────────────────────────────────

/// `T` for one market: `max(ROUND_UP(lastTraded × 1.0015), mark)`.
///
/// # Called at PLACEMENT, never on a read path
///
/// This resolves the floor a NEW sell's [`crate::types::OrderEntry::assuming_price`] is frozen
/// against — at the moment it starts resting, and at the admission gate that prices the same
/// hypothetical one statement earlier. Nothing that reports or sums an existing order's requirement
/// calls it: those read the frozen aggregates off the position blob. Re-resolving `T` for an order
/// that is already resting is exactly the `H_live` behaviour R12 refuted, so a new call site here
/// on a read path is a bug.
///
/// `lastTraded` is our analogue of Binance's `Last Price`: the doc is explicit that Last Price is
/// "市场最新成交价" — the market's latest TRADED price from `/fapi/v1/ticker/price`, not the mark,
/// not the index, and not the caller's own fill (`misc/binance-flip-and-admission.md` §1.6b, final
/// ⚠). `MarketHot::last_traded` is exactly that: written by the match loop with the last executed
/// price of every match, and already consumed under the name "contract price" as the third input to
/// the mark-price median. The index price and `PriceBasisWindow` are oracle/top-of-book series, not
/// trade prints, so neither is the right input.
///
/// Costs one `MarketHot` load (cache-fill, never dirty-marking, so it enters no key into the block
/// delta). The mark comes off the already-threaded `Market`.
pub fn assuming_price_floor<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    market: &crate::types::Market,
) -> Result<u64, PerpError> {
    let last_traded = storage::load_market_hot(context, market_id)?.last_traded;
    crate::math::assuming_price_floor(last_traded, market.mark_price)
}

/// Compute [`MarginInfo`] for one `(user, market)`. Pure: reads only, no writes.
///
/// Errors if the market does not exist (its `base_decimals` / `price_decimals` / tier table are
/// required inputs, and fabricating a zero market would silently report zeros).
///
/// All the arithmetic lives in [`margin_info_of`]; this function's job is the two loads plus the
/// debug-only order-list oracle on the maintained `Bid`/`Ask` aggregates.
pub fn compute_margin_info<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
) -> Result<MarginInfo, PerpError> {
    let market = storage::load_market_ref(context, market_id)?
        .ok_or_else(|| perp_err("marginInfo: unknown market"))?;
    let pos = storage::load_position_ref(context, user, market_id)?;

    // ── Bid / Ask oracle (debug only) ────────────────────────────────────────────────────
    // ONE rule, both sides: `Σ (remaining qty × that order's FROZEN Assuming Price)`, read O(1) off
    // the two maintained aggregates rather than re-folding the lists. They ARE `Bid`/`Ask` by
    // construction (the same per-order-floored `calc_value(assuming_price, amount)` terms every
    // maintenance site adds and subtracts), and the property test
    // `side_aggregates_are_exactly_bid_and_ask_after_every_operation` proves it holds after every
    // transition, with the list fold as the independent ground truth. Keep that fold live here as a
    // second, per-read check — it is the only place the STORED position and the STORED lists can be
    // compared, which is why it does not move into `margin_info_of` (that one is also handed
    // hypothetical positions that deliberately disagree with the lists; see
    // [`compute_margin_info_at`]).
    #[cfg(debug_assertions)]
    {
        let (base_decimals, price_decimals) = (market.base_decimals, market.price_decimals);
        let buy_entries = storage::load_buy_orders_ref(context, user, market_id)?;
        let sell_entries = storage::load_sell_orders_ref(context, user, market_id)?;
        let (_, bid_fold) =
            sum_side_totals(buy_entries.iter().copied(), base_decimals, price_decimals)?;
        let (_, ask_fold) =
            sum_side_totals(sell_entries.iter().copied(), base_decimals, price_decimals)?;
        debug_assert_eq!(
            (pos.total_buy_notional, pos.total_sell_notional),
            (bid_fold, ask_fold),
            "marginInfo: maintained (Bid, Ask) for {user} market {market_id} diverged from the \
             resting-order fold at each entry's frozen assuming price"
        );
        // The FREEZE itself, on the buy side where it is checkable from current state: a buy's
        // Assuming Price IS its limit price, always, so any markup leaking onto the buy fold shows
        // up here. (A sell's frozen price cannot be re-derived from current state — that is the
        // point of freezing it — so the sell claim it CAN carry is the aggregate/fold agreement
        // above plus `assuming_price >= price`, both asserted by the property test.)
        for e in buy_entries.iter() {
            debug_assert_eq!(
                e.assuming_price, e.price,
                "marginInfo: buy entry {:?} of {user} carries a marked-up assuming price",
                e.order_id
            );
        }
    }

    margin_info_of(&market, &pos)
}

/// [`compute_margin_info`] with the position supplied IN MEMORY instead of read from storage — the
/// override arm of the account-level fold ([`fold_account_margin`]).
///
/// Same market load, same arithmetic, same reject shape for an unknown market. What it deliberately
/// does NOT do is run `compute_margin_info`'s order-list oracle: the position it is handed is a
/// HYPOTHETICAL (the post-placement aggregates of an order that is not in the list yet), so it is
/// *supposed* to disagree with the stored lists.
pub fn compute_margin_info_at<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    pos: &crate::types::PerpPosition,
) -> Result<MarginInfo, PerpError> {
    let market = storage::load_market_ref(context, market_id)?
        .ok_or_else(|| perp_err("marginInfo: unknown market"))?;
    margin_info_of(&market, pos)
}

/// Every [`MarginInfo`] field for one `(market, position)` pair, from IN-MEMORY values only — **the
/// single implementation of the per-market margin arithmetic.** Pure function, no storage, no
/// context.
///
/// Both storage-driven entry points ([`compute_margin_info`], [`compute_margin_info_at`]) end here,
/// so a stored position and a hypothetical one are priced by the same code — which is what lets the
/// admission gate, `removePositionMargin`'s withdrawal cap, `getAccount` and the
/// `AccountBalanceChanged` after-image share one set of numbers.
pub fn margin_info_of(
    market: &crate::types::Market,
    pos: &crate::types::PerpPosition,
) -> Result<MarginInfo, PerpError> {
    let (base_decimals, price_decimals) = (market.base_decimals, market.price_decimals);
    // Leverage is floored at 1 here as it is inside `open_order_margin`, so a defaulted or
    // corrupt 0 divides as 1 rather than trapping.
    let leverage = pos.leverage.max(1);

    // ── Bid / Ask ────────────────────────────────────────────────────────────────────────
    // The side asymmetry lives ENTIRELY in the per-order `assuming_price`: a buy's is its limit
    // price (no markup), a sell's is `max(T, limit)` fixed when it came to rest. So there is no
    // read-time `T`, no `MarketHot` load, and no list load on this path — R12 measured that a
    // resting order's reported contribution does not move, and re-deriving it here would be the
    // refuted `H_live`.
    //
    // Binance warns that its OWN `bidNotional`/`askNotional` are not reproducible from
    // `qty × price` (two arithmetic paths coexist server-side, 1e-5 apart) and must be read
    // from the response body. We have no such split: this IS the definition, evaluated once.
    let bid_notional = pos.total_buy_notional;
    let ask_notional = pos.total_sell_notional;

    // ── notional ────────────────────────────────────────────────────────────────────────
    // `N = trunc(|positionAmt| × markPrice)` — TRUNCATED (mainnet: `0.001 × 63544.85745652 =
    // 63.54485745652 → 63.54485745`; HALF_UP would give `...46`). Every field below consumes
    // this truncated value, never the raw mark.
    //
    // `calc_value_i64` divides in `i128`, and Rust integer division truncates TOWARD ZERO, so
    // for a short (`amount < 0`) it yields exactly `-trunc(|amount| × mark)`, i.e. the same
    // magnitude as the long case. That identity is what makes `notional` below (an
    // `unsigned_abs` of the signed value) equal to the doc's `trunc(|positionAmt| × markPrice)`
    // for BOTH signs, and it is the trunc-toward-zero (not floor) that the doc's negative-PnL
    // sample settles: `exact = −0.08323233884 → obs = −0.08323233`, floor would give `…34`
    // (`binance-v3-account-balance-field-reference.md` §4, 11/11 samples).
    let signed_notional = calc_value_i64(
        market.mark_price,
        pos.amount,
        base_decimals,
        price_decimals,
    )?;
    let notional = signed_notional.unsigned_abs();

    // ── entryPrice ──────────────────────────────────────────────────────────────────────
    // `-v_quote_balance / position_amt`, i.e. the per-unit inverse of the accumulated
    // `-(qty × price)`. From `math::calc_entry_price`, which is ALSO what `PositionChanged`
    // calls — one derivation, so the event and both views cannot report different entries for
    // the same position. Zero for a flat position (no entry exists; that is the function's own
    // early return, not a price of zero). Pure arithmetic on values already in hand: no load.
    let entry_price = crate::math::calc_entry_price(
        pos.amount,
        pos.v_quote_balance,
        base_decimals,
        price_decimals,
    )?;

    // ── unrealizedProfit ────────────────────────────────────────────────────────────────
    // Binance: `positionAmt × (markPrice − entryPrice)`. Our `v_quote_balance` is
    // `−(positionAmt × entryPrice)` accumulated exactly at fill time, so
    // `signedNotional + vQuoteBalance` is the same quantity with no second rounding step: the
    // ONLY rounding in it is the truncation already inside `signedNotional`.
    let unrealized_profit = signed_notional
        .checked_add(pos.v_quote_balance)
        .ok_or_else(|| perp_overflow("marginInfo: unrealized profit"))?;

    // ── isolatedMargin ──────────────────────────────────────────────────────────────────
    // `isolatedWallet + unrealizedProfit`, where `isolatedWallet` is `pos.margin`.
    // Market-valued EQUITY, not a balance: it can sit below `pos.margin`, and can go negative.
    // `i128`, total (T2): two `i64`s. It used to be an `i64` sum refused past it ("marginInfo:
    // isolated margin"), which made `removePositionMargin` refuse a silo near `i64::MAX` in profit.
    let isolated_margin = i128::from(pos.margin) + i128::from(unrealized_profit);

    // ── positionInitialMargin / initialMargin / openOrderInitialMargin ──────────────────
    // The formula itself lives in `math::open_order_margin` — ONE implementation, shared
    // verbatim with the admission path (`total_open_order_initial_margin` below). Everything above
    // this line is this layer's job: turning storage into the four pure inputs `(N, Bid, Ask, L)`.
    //
    //   PIM  = ROUND_UP(|N| / L)
    //   IM   = ROUND_UP( max(|N + Bid|, |N − Ask|) / L )
    //   ooIM = IM − PIM
    //
    // IM is a genuine `max()`, not "one side always wins" and not "the two sides add": mainnet
    // run2 P2/P3/P4 rule out both rivals, and P3→P4 switches the winning branch by changing only
    // the buy quantity (|N+Bid| goes from 15.31 behind to 168.39 ahead). The two branches are the
    // exposure left if every BUY fills and if every SELL fills.
    //
    // `N` is passed SIGNED. ⚠️ The doc's samples are all LONGS (ten runs, every one of them), where
    // signed == the unsigned `notional` field — so the short-side form of the joint `max()` is
    // EXTRAPOLATED, and `binance-margin-verified-model.md` §6 (「空头侧符号」) UPGRADED it from
    // 「低优先」 to a BLOCKING open item in docs commit `8d179c0`. The signed reading is the one the
    // branch SEMANTICS force ("多头暴露 / 空头暴露"): for a short, unsigned `N` would make
    // `|N − Ask|` understate the very exposure the ask branch exists to measure. It is our choice,
    // not a measurement — see the "SHORT side is EXTRAPOLATED" section on `math::open_order_margin`
    // and the characterisation tests it names.
    //
    // The `notional` field reported just above deliberately DISCARDS the sign
    // (`signed_notional.unsigned_abs()`), matching Binance's own unsigned `notional`; only the
    // joint `max()` below sees the sign.
    //
    // NOTE this deliberately mixes bases: `N` is at MARK, `Bid` at each buy's LIMIT price, `Ask` at
    // each sell's ASSUMING price. That is Binance's formula, and this layer reports Binance's
    // numbers.
    //
    // At the position's OWN leverage, UNCAPPED by the tier table: Binance derives `initialMargin`
    // from the position's `leverage` field. There is only one ooIM definition — this is the same
    // number the admission gate enforces, not a parallel "reported" one.
    let derived =
        position_derived_margin(market, pos).map_err(|e| relabel_derived(e, "marginInfo"))?;
    debug_assert_eq!(
        (
            derived.signed_notional,
            derived.bid_notional,
            derived.ask_notional
        ),
        (signed_notional, bid_notional, ask_notional),
        "position_derived_margin must consume the same (N, Bid, Ask) this function reports"
    );
    let position_initial_margin = derived.margin.position_initial_margin;
    let initial_margin = derived.margin.initial_margin;
    let open_order_initial_margin = derived.margin.open_order_initial_margin;

    // ── maintMargin ─────────────────────────────────────────────────────────────────────
    // Binance: `trunc(N × MMR − cum)` with the tier recursion
    // `cum(n+1) = cum(n) + cap(n) × (MMR(n+1) − MMR(n))`. `maintenance_margin` is the SAME
    // model in its integer-safe (slice / marginal) formulation — algebraically identical over
    // the reals, but with one floor per crossed band instead of one floor of the whole
    // subtractive expression, which removes a +1 discontinuity at 53% of tier boundaries. Ours
    // also truncates, so the rounding DIRECTION matches Binance's. See the long note on
    // `math::maintenance_margin`.
    let maint_margin = u64::try_from(maintenance_margin(
        &market.tiers,
        checked_u64_to_i64(notional, "marginInfo: notional")?,
    )?)
    .map_err(|_| perp_err("marginInfo: maintenance margin negative"))?;

    // ── liquidationPrice ────────────────────────────────────────────────────────────────
    // A SEARCH, not a formula: `calc_liquidation_price` bisects `is_above_maintenance_margin` —
    // the exact predicate `liquidate()` and the auto-liquidation sweep enforce — so the reported
    // price is by construction the flip point of the real rule and not an algebraic restatement of
    // it that can drift from the code. Do NOT re-derive it anywhere: this is the single call site
    // in the reporting layer, and every surface reads THIS field.
    //
    // ZERO LOADS. Every input is already in hand at this point in the function: `market.tiers` and
    // the two decimal grids off the `Market` this function was handed, and the position's
    // `(amount, v_quote_balance, margin)` triple off the same `pos` every field above was built
    // from — which is also why the price cannot describe a different position than its own row.
    // The cost is arithmetic only: ~64 iterations for the domain bound plus ~64 for the search,
    // each a handful of `i128` multiplications and a walk of the ≤ MAX_MARGIN_TIERS = 16 table
    // already resident in `market`.
    let liquidation_price = crate::math::calc_liquidation_price(
        &market.tiers,
        pos.amount,
        pos.v_quote_balance,
        i128::from(pos.margin),
        base_decimals,
        price_decimals,
    )
    .map_err(|e| relabel_derived(e, "marginInfo"))?;

    Ok(MarginInfo {
        mark_price: market.mark_price,
        position_amt: pos.amount,
        v_quote_balance: pos.v_quote_balance,
        leverage,
        bid_notional,
        ask_notional,
        entry_price,
        notional,
        unrealized_profit,
        isolated_margin,
        position_initial_margin,
        open_order_initial_margin,
        initial_margin,
        maint_margin,
        position_margin: pos.margin,
        liquidation_price,
        // Verbatim, not derived: this is a stored lifetime total, so the row and the
        // `PositionChanged` event report the same field rather than two derivations of it.
        cumulative_realized_pnl: pos.cumulative_realized_pnl,
        margin_type: crate::margin::margin_type::effective_margin_type(pos).code(),
    })
}

// ── The cross fold: THE account-level walk (cross margin P2) ───────────────────────────────────
//
// Notation (cross report §3.2). `W` = `perp_wallet_balance` (signed). For market `k`:
// `N_k = trunc(amount_k · mark_k)` (signed), `uPnL_k = N_k + vQuote_k`, `PF_k` = the funding the
// position has accrued but not yet settled, `L_k` = `pos.leverage`. `C` = the markets CROSSED in
// force, `I` = the ISOLATED ones.
//
// ```text
// cWB = W + Σ_C PF_k                                   Binance crossWalletBalance
// E   = cWB + Σ_C uPnL_k                               cross margin balance
// PIM_k = ROUND_UP(|N_k| / L_k),  MM_k = slice-form tier MM (explicit or derived rate)
// A   = cWB + Σ_C (uPnL_k − PIM_k) − Σ_{C∪I} ooIM_k     availableBalance (signed, unclamped)
// X   = max(0, min(cWB − Σ_I ooIM_k − Σ_C MM_k, A,      maxWithdrawAmount (the third term is
//                  E − Σ_I ooIM_k − Σ_C MM_k))           ours — see `CrossFold::x`)
// liquidatable (cross, account-level)  ⇔  E < Σ_C MM_k
// ```
//
// For an account with no position CROSSED in force every cross term is 0, so `cWB = W`,
// `A = W − Σ ooIM` (the isolated admission basis, unchanged) and `X = max(0, A)` — an account
// that chose ISOLATED everywhere (and, with `types::CROSS_MARGIN_ENABLED` off, every account).

/// One market's terms in the [`CrossFold`]. Pure data, produced by [`cross_leg`].
///
/// The cross terms (`upnl`, `pim`, `mm`, `pending_funding`) are filled only for a market CROSSED
/// in force and are 0 for an ISOLATED one — an isolated position's PnL, initial margin, maintenance
/// and funding live in its own silo and never reach the cross wallet. `oo_im` is filled for both:
/// Binance charges ISOLATED open-order IM against the cross wallet too.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CrossLeg {
    /// The market.
    pub market_id: u64,
    /// The position is CROSSED in force ([`crate::margin::margin_type::effective_margin_type`]).
    pub cross: bool,
    /// `amount != 0`.
    pub has_position: bool,
    /// `uPnL_k = N_k + vQuote_k` at the stored mark; `0` when the mark is `0` (see [`cross_leg`]).
    pub upnl: i128,
    /// `PIM_k = ROUND_UP(|N_k| / L_k)`.
    pub pim: i128,
    /// `MM_k` — maintenance margin at `|N_k|` under the market's tier table.
    pub mm: i128,
    /// `ooIM_k`, either type.
    pub oo_im: i128,
    /// `PF_k` — the signed funding payment the position would receive (`> 0`) or pay (`< 0`) if it
    /// were settled now, priced off the `Market`'s MIRROR of the cumulative funding index.
    pub pending_funding: i128,
}

/// The account-level cross quantities, all in `i128`, signed where the quantity can be negative.
/// Produced by [`cross_fold`] / [`cross_fold_checked`] (and, for the views, by the wide walk
/// [`fold_account_margin`] through the same [`CrossSums`]). See the notation block above.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CrossFold {
    /// `W` — the stored (or overridden) `perp_wallet_balance`.
    pub w: i128,
    /// `Σ_C PF_k`.
    pub pending_funding_cross: i128,
    /// `cWB = W + Σ_C PF_k` — Binance's `crossWalletBalance`. Funding settles lazily here, but the
    /// number equals what Binance's instant settlement would show.
    pub cwb: i128,
    /// `Σ_C uPnL_k` — Binance's `totalCrossUnPnl`.
    pub cross_upnl: i128,
    /// `Σ_C PIM_k`.
    pub cross_pim: i128,
    /// `Σ_C MM_k`.
    pub cross_mm: i128,
    /// `Σ_{C∪I} ooIM_k` — every market's open-order IM.
    pub oo_im_all: i128,
    /// `Σ_I ooIM_k`.
    pub iso_oo_im: i128,
    /// `E = cWB + Σ_C uPnL_k`.
    pub e: i128,
    /// `A = cWB + Σ_C (uPnL_k − PIM_k) − Σ_{C∪I} ooIM_k` — the admission basis, signed.
    pub a: i128,
    /// `X = max(0, min(cWB − Σ_I ooIM_k − Σ_C MM_k, A, E − Σ_I ooIM_k − Σ_C MM_k))` — what may
    /// leave the perp wallet.
    ///
    /// The first two terms are Binance's (cross report §1.2, F3). The third is OURS, and it is the
    /// money-out twin of J1: no withdrawal may take a healthy account below cross maintenance.
    /// Binance's two terms do not guarantee that — the first leaves `E' = Σ MM + Σ_C uPnL`, the
    /// second `E' = Σ_C PIM + Σ ooIM`, and both are below `Σ_C MM` as soon as some cross leg has
    /// `MM_k > PIM_k` (a mark that carried its notional into a higher-MMR tier than its leverage
    /// was chosen for — the shape `setLeverage`'s tier cap checks only when leverage is set). It
    /// binds only there: it is below the first term iff `Σ_C uPnL < 0`, and below `A` iff
    /// `Σ_C MM > Σ_C PIM + Σ_C ooIM`. Equivalently the first two terms with the first one as
    /// `cWB + min(0, Σ_C uPnL) − Σ_I ooIM − Σ_C MM`. For an account with no cross position it
    /// equals `A` (`E = cWB = W`, every `Σ_C` is 0 and `Σ_I ooIM = Σ ooIM`), so every isolated
    /// money-out decision is the one it was.
    pub x: i128,
    /// At least one market CROSSED in force holds a non-zero position.
    pub has_cross: bool,
    /// How many legs [`cross_fold`] could not evaluate and therefore left OUT of every sum: a
    /// market id in the index that names no market, or a leg whose arithmetic overflowed. Always
    /// `0` from [`cross_fold_checked`], which refuses such a leg instead. Not reachable through any
    /// engine path; the total fold (like [`cross_health`], the sweep's) counts it rather than
    /// failing.
    pub faulted_legs: u8,
}

impl CrossFold {
    /// The account-level cross liquidation condition `E < Σ_C MM_k` (strict — `E == Σ MM` is
    /// healthy, the engine's `>=` rule). `false` for an account with no cross position. What the
    /// liquidation sweep and `liquidate()` act on (`risk::cross_liquidation`, cross P3).
    #[inline]
    pub fn below_cross_maintenance(&self) -> bool {
        self.has_cross && self.e < self.cross_mm
    }

    /// J1 (cross P2c): whether the account still meets cross maintenance after a further `debit`
    /// leaves the cross wallet — `E − debit ≥ Σ_C MM`, the negation of the liquidation condition on
    /// the post-debit balance (`E == Σ MM` is healthy). The taker gate passes the order's wallet
    /// draw (an isolated silo's cash plus the wallet's part of the fee), which this fold, taken on
    /// the post-fill wallet before that draw, does not yet hold.
    #[inline]
    pub fn covers_cross_maintenance_after(&self, debit: i128) -> bool {
        self.e - debit >= self.cross_mm
    }
}

/// The running sums behind a [`CrossFold`] — the ONE place legs are summed, shared by the lean
/// walk ([`cross_fold`]) and the wide one ([`fold_account_margin`]), so the gates and the views
/// cannot add different sets of terms.
///
/// Plain `+` in `i128`: every leg term is bounded by `2^65` in magnitude (a `u64`/`i64` quantity,
/// or the sum of two), and a walk has at most `MAX_MARGIN_INFO_MARKETS + 1` (65) legs, so no sum
/// can approach `2^127`. The wallet `w` that [`Self::finish`] adds is `i128` and is NOT bounded by
/// `2^65` — but it moves by at most ~`2^64` per operation, so it cannot reach within `2^72` of
/// `2^127` in any reachable number of operations, and the finished quantities stay exact.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CrossSums {
    pending_funding_cross: i128,
    cross_upnl: i128,
    cross_pim: i128,
    cross_mm: i128,
    oo_im_all: i128,
    iso_oo_im: i128,
    has_cross: bool,
}

impl CrossSums {
    /// Adds one leg.
    #[inline]
    pub fn add(&mut self, leg: &CrossLeg) {
        self.oo_im_all += leg.oo_im;
        if leg.cross {
            self.pending_funding_cross += leg.pending_funding;
            self.cross_upnl += leg.upnl;
            self.cross_pim += leg.pim;
            self.cross_mm += leg.mm;
            self.has_cross |= leg.has_position;
        } else {
            self.iso_oo_im += leg.oo_im;
        }
    }

    /// The account quantities over these sums and the wallet `w` — the ONE implementation of the
    /// formulas in the notation block above.
    #[inline]
    pub fn finish(&self, w: i128, faulted_legs: u8) -> CrossFold {
        let cwb = w + self.pending_funding_cross;
        let e = cwb + self.cross_upnl;
        let a = e - self.cross_pim - self.oo_im_all;
        // Binance's two terms, and the maintenance floor (see `CrossFold::x`).
        let x = (cwb - self.iso_oo_im - self.cross_mm)
            .min(a)
            .min(e - self.iso_oo_im - self.cross_mm)
            .max(0);
        CrossFold {
            w,
            pending_funding_cross: self.pending_funding_cross,
            cwb,
            cross_upnl: self.cross_upnl,
            cross_pim: self.cross_pim,
            cross_mm: self.cross_mm,
            oo_im_all: self.oo_im_all,
            iso_oo_im: self.iso_oo_im,
            e,
            a,
            x,
            has_cross: self.has_cross,
            faulted_legs,
        }
    }
}

/// [`CrossLeg`] for one `(market, position)` pair, from IN-MEMORY values only. Pure.
///
/// Every term comes from the function the rest of the engine already prices it with — `N`, `PIM`
/// and `ooIM` from [`position_derived_margin`], `MM` from [`maintenance_margin`], `PF` from
/// [`crate::risk::funding::pending_funding_payment`] (the amount settlement would apply) — so a leg
/// is
/// the same number a row ([`margin_info_of`]) or a settlement reports, not a second derivation.
///
/// # A mark of `0`
///
/// `N = 0`, so `PIM = MM = 0` follow by themselves; `uPnL` would be the bare `vQuote` — the whole
/// entry cost booked as a loss (a gain for a short) against no price at all — so it is `0` instead
/// (J4: a leg with no price neither props the account up nor drags it under). `addMarket` refuses a
/// zero mark and every mark component is floored at 1, so only a fixture reaches this.
///
/// Errors only on arithmetic outside the engine's representable range (a notional or sum past
/// `i64`), which no engine path produces; [`cross_fold`] turns such an error into a faulted leg.
pub fn cross_leg(
    market: &crate::types::Market,
    pos: &crate::types::PerpPosition,
) -> Result<CrossLeg, PerpError> {
    let derived = position_derived_margin(market, pos)?;
    let cross =
        crate::margin::margin_type::effective_margin_type(pos) == crate::types::MarginType::Crossed;
    let mut leg = CrossLeg {
        market_id: market.market_id,
        cross,
        has_position: pos.amount != 0,
        oo_im: derived.margin.open_order_initial_margin as i128,
        ..CrossLeg::default()
    };
    if cross {
        let n = derived.signed_notional;
        if market.mark_price != 0 {
            leg.upnl = n as i128 + pos.v_quote_balance as i128;
        }
        leg.pim = derived.margin.position_initial_margin as i128;
        let abs_n = n.checked_abs().ok_or_else(|| perp_overflow("cross fold: notional abs"))?;
        leg.mm = maintenance_margin(&market.tiers, abs_n)? as i128;
        // `i128` and total on every reachable state (T2): a leg no longer faults on its funding.
        leg.pending_funding = crate::risk::funding::pending_funding_payment(
            market.cumulative_funding_index,
            pos,
            market,
        )?;
    }
    Ok(leg)
}

/// **The cross fold — TOTAL.** Every account-level cross quantity ([`CrossFold`]) for `user`, over
/// the per-user market index, in ONE walk. It was the form the liquidation sweep and ADL called
/// (cross P3); since P4 they read the health terms they need (`E`, `Σ_C MM`, per-leg `uPnL` /
/// `MM` / `PF`) from [`cross_health`] instead — no walk — and THIS walk is what every
/// `cross_health` result is re-derived by in `debug_assertions` builds. The policy is the sweep's
/// — where an `Err` after a candidate's writes skips and QUARANTINES it (T4; it used to panic the
/// node), so a reporting fold must never be the source of one:
///
/// * accumulation is in `i128` and never narrowed;
/// * a market id in the index that names no market contributes NOTHING (and `debug_assert`s — it
///   is corrupt state), instead of an `Err`;
/// * a leg whose arithmetic leaves the representable range contributes nothing either;
/// * a mark of `0` contributes `uPnL = MM = 0` ([`cross_leg`]).
///
/// The last three are counted in [`CrossFold::faulted_legs`]. The only `Err` left is the storage
/// layer's own (a load or decode fault), which no fold can answer.
///
/// Gates and views want the opposite policy — refuse rather than price around a hole — and take
/// [`cross_fold_checked`], which is this same walk.
///
/// # Overrides
///
/// `wallet_override` replaces `W`; `override_market` substitutes an IN-MEMORY position for one
/// market id — the state a caller is ABOUT to write, or a match's registry working copy. When that
/// id is not yet in the index (a user entering a market) its leg is added anyway; a market that
/// does not exist then contributes nothing (the placement path refuses an unknown market first).
/// A working copy has had its funding settled already (its `last_funding_index` re-anchored), so
/// its `PF` is 0 and the settled amount is in the wallet the caller overrides with.
///
/// # Cost
///
/// The index, plus `{Market, position}` per member market — exactly the walk the isolated
/// admission basis always did — plus the account when `W` is not overridden. No `FundingState`
/// load: `PF_k` is priced off the `Market`'s mirror of the cumulative index
/// ([`crate::types::Market::cumulative_funding_index`]).
///
/// `legs`, when given, receives one [`CrossLeg`] per evaluated leg in walk order (a faulted leg is
/// not pushed) — what a per-market cross number such as the cross liquidation price is built from.
///
/// # ⚠️ DO NOT CACHE THIS, AND DO NOT INCREMENT IT — RE-WALK, EVERY TIME
///
/// See [`derived_available_balance_with`]. Every term moves with its own market's mark (and `PF`
/// with its funding epoch) while the user does nothing (R13).
pub fn cross_fold<H: PerpHost>(
    context: &mut H,
    user: Address,
    wallet_override: Option<i128>,
    override_market: Option<(u64, &crate::types::PerpPosition)>,
    legs: Option<&mut Vec<CrossLeg>>,
) -> Result<CrossFold, PerpError> {
    cross_fold_walk(context, user, wallet_override, override_market, legs, FoldPolicy::Total)
}

/// [`cross_fold`] for the gates and the views: the same walk, but a leg it cannot evaluate is
/// REFUSED instead of left out — an index entry naming no market is an `[INVARIANT]` reject, an
/// arithmetic overflow is the per-leg reject — which is the error behaviour the isolated
/// admission basis always had. [`CrossFold::faulted_legs`] is therefore always `0` here.
pub fn cross_fold_checked<H: PerpHost>(
    context: &mut H,
    user: Address,
    wallet_override: Option<i128>,
    override_market: Option<(u64, &crate::types::PerpPosition)>,
    legs: Option<&mut Vec<CrossLeg>>,
) -> Result<CrossFold, PerpError> {
    cross_fold_walk(context, user, wallet_override, override_market, legs, FoldPolicy::Checked)
}

/// What [`cross_fold_walk`] does with a leg it cannot evaluate.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FoldPolicy {
    /// Leave it out and count it (the sweep's policy — [`cross_health`] keeps it, and is checked
    /// against this walk).
    Total,
    /// Refuse (the gates and views).
    Checked,
}

fn cross_fold_walk<H: PerpHost>(
    context: &mut H,
    user: Address,
    wallet_override: Option<i128>,
    override_market: Option<(u64, &crate::types::PerpPosition)>,
    mut legs: Option<&mut Vec<CrossLeg>>,
    policy: FoldPolicy,
) -> Result<CrossFold, PerpError> {
    let w = match wallet_override {
        Some(w) => w,
        None => storage::load_account_ref(context, user)?.perp_wallet_balance,
    };
    let markets = storage::load_user_markets_ref(context, user)?;
    let mut sums = CrossSums::default();
    let mut faulted: u8 = 0;
    let mut applied_override = false;
    // One leg, under the policy. `Ok(())` when it was added OR (Total) left out.
    let mut take = |leg: Result<CrossLeg, PerpError>,
                    sums: &mut CrossSums,
                    legs: &mut Option<&mut Vec<CrossLeg>>|
     -> Result<(), PerpError> {
        match leg {
            Ok(leg) => {
                sums.add(&leg);
                if let Some(legs) = legs.as_mut() {
                    legs.push(leg);
                }
                Ok(())
            }
            Err(e) if policy == FoldPolicy::Checked => Err(e),
            Err(_) => {
                faulted = faulted.saturating_add(1);
                Ok(())
            }
        }
    };
    for market_id in markets.iter().copied() {
        // The index is a set, so no id repeats and no term is double-counted.
        let Some(market) = storage::load_market_ref(context, market_id)? else {
            let e = perp_invariant_err(format!(
                "derived margin: user market index holds unknown market {market_id}"
            ));
            // Corrupt state: the index is only ever written for a market that exists. Refused on
            // the checked path; on the total one it is left out — and flagged loudly in debug
            // builds.
            debug_assert!(
                policy == FoldPolicy::Checked,
                "cross fold: {user}'s market index holds unknown market {market_id}"
            );
            take(Err(e), &mut sums, &mut legs)?;
            continue;
        };
        let leg = match override_market {
            Some((id, over)) if id == market_id => {
                applied_override = true;
                cross_leg(&market, over)
            }
            _ => {
                // TWO loads per market — `{market, position}`; both `Bid`/`Ask` aggregates sit in
                // the position blob, frozen (R12), and the funding index is mirrored into `market`.
                let pos = storage::load_position_ref(context, user, market_id)?;
                cross_leg(&market, &pos)
            }
        };
        take(leg, &mut sums, &mut legs)?;
    }
    if let Some((id, over)) = override_market {
        if !applied_override {
            // Entering a market: the index is only written at save time, so the id the caller is
            // pricing is legitimately absent. A market that does not exist contributes nothing
            // (the placement path rejects an unknown market long before this point).
            if let Some(market) = storage::load_market_ref(context, id)? {
                take(cross_leg(&market, over), &mut sums, &mut legs)?;
            }
        }
    }
    Ok(sums.finish(w, faulted))
}

// ── The cross HEALTH check: no position walk (cross margin P4) ─────────────────────────────────
//
// What the liquidation sweep, the episode and ADL read of an account is its HEALTH — `E`, `Σ_C MM`
// and, per cross leg, `uPnL_k` / `MM_k` / `PF_k` — never `A`, `X`, `ooIM` or `PIM`. Every one of
// those terms is a function of the market and of three position fields (`amount`, `vQuote`,
// `last_funding_index`), which are stored per user for each position CROSSED in force
// (`types::CrossLegs`, maintained by `storage::save_position`). So the health check is the account
// blob (`W`), the cross-leg blob and one `Market` per leg (resident after its first load in a
// block): no per-user market index, no position loads — where `cross_fold` costs the index and a
// `{market, position}` pair per member market.

/// One cross leg's health terms, as [`cross_health`] priced them — the [`CrossLeg`] fields the
/// sweep, the episode and ADL read, from the same functions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CrossHealthLeg {
    /// The market.
    pub market_id: u64,
    /// `uPnL_k = N_k + vQuote_k` at the stored mark; `0` when the mark is `0` (J4).
    pub upnl: i128,
    /// `MM_k` — maintenance margin at `|N_k|` under the market's tier table.
    pub mm: i128,
    /// `PF_k` — the signed funding a settlement would apply now, off the `Market`'s mirror of the
    /// cumulative funding index.
    pub pending_funding: i128,
}

/// The account-level cross HEALTH: [`CrossFold`]'s `W`, `E`, `Σ_C MM`, `has_cross` and
/// `faulted_legs`, and nothing else. Produced by [`cross_health`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CrossHealth {
    /// `W` — the stored `perp_wallet_balance`.
    pub w: i128,
    /// `E = W + Σ_C PF_k + Σ_C uPnL_k` — the cross margin balance.
    pub e: i128,
    /// `Σ_C MM_k`.
    pub cross_mm: i128,
    /// At least one cross leg was evaluated (every leg is a non-zero position).
    pub has_cross: bool,
    /// Cross legs left OUT of every sum because they could not be evaluated: a leg naming no
    /// market, or one whose arithmetic overflowed — [`CrossFold::faulted_legs`]' rule, counted over
    /// the cross legs only (an isolated position is no part of the health).
    pub faulted_legs: u8,
}

impl CrossHealth {
    /// The account-level cross liquidation condition `E < Σ_C MM` (strict) —
    /// [`CrossFold::below_cross_maintenance`], on the same numbers.
    #[inline]
    pub fn below_cross_maintenance(&self) -> bool {
        self.has_cross && self.e < self.cross_mm
    }
}

/// [`CrossHealthLeg`] for one stored leg. Pure. The terms come from the functions [`cross_leg`]
/// prices them with — `N` by [`calc_value_i64`] (as [`position_derived_margin`] does), `MM` by
/// [`maintenance_margin`], `PF` by `funding::pending_funding_of` (the expression of
/// `funding::pending_funding_payment`) — in the same order, so each errs exactly where
/// [`cross_leg`] errs on the same leg. [`cross_leg`] also prices the leg's `PIM` / `ooIM` (from
/// `pos.leverage` and the `Bid` / `Ask` aggregates, which the leg does not carry), but those are
/// total since T2 (`IM` and `ooIM` are `u128`, `PIM` fits `u64`): a leg whose `IM` passes `u64` used
/// to be faulted there and priced here, the one divergence the two had. The `debug_assertions`
/// cross-check in [`cross_health`] flags any other.
fn cross_health_leg(
    market: &crate::types::Market,
    leg: &crate::types::CrossLegState,
) -> Result<CrossHealthLeg, PerpError> {
    let n =
        calc_value_i64(market.mark_price, leg.amount, market.base_decimals, market.price_decimals)?;
    let upnl = if market.mark_price != 0 { n as i128 + leg.v_quote_balance as i128 } else { 0 };
    let abs_n = n.checked_abs().ok_or_else(|| perp_overflow("cross fold: notional abs"))?;
    let mm = maintenance_margin(&market.tiers, abs_n)? as i128;
    let pending_funding = crate::risk::funding::pending_funding_of(
        market.cumulative_funding_index,
        leg.amount,
        leg.last_funding_index,
        market,
    )?;
    Ok(CrossHealthLeg { market_id: leg.market_id, upnl, mm, pending_funding })
}

/// **The cross HEALTH check — TOTAL.** `W`, `E`, `Σ_C MM`, `has_cross` and the faulted-leg count of
/// `user` ([`CrossHealth`]), priced from the user's stored cross legs ([`crate::types::CrossLegs`])
/// and one `Market` per leg: bit-for-bit the numbers [`cross_fold`] produces for those fields, at a
/// fraction of the loads.
///
/// For every site that reads only those terms — the liquidation sweep's detection, the episode's
/// stop checks and its MM-share bankruptcy price, ADL's cross winners, the flag's end. The gates
/// and the views need `A`, `X`, `ooIM` or `PIM`, which depend on every market's resting orders and
/// leverage, and keep [`cross_fold_checked`] / [`cross_fold`].
///
/// TOTAL under the same policy (J4): accumulation in `i128`, never narrowed; a leg naming no
/// market contributes nothing (and `debug_assert`s — corrupt state); a leg whose arithmetic leaves
/// the representable range contributes nothing; a mark of `0` gives `uPnL = MM = 0`. The left-out
/// legs are counted in [`CrossHealth::faulted_legs`]. The only `Err` is the storage layer's.
///
/// With the gate off (only a test can turn it off) no position is CROSSED in force: no leg is
/// read, `E = W`, `Σ_C MM = 0` — exactly what the walk reports.
///
/// `legs`, when given, receives one [`CrossHealthLeg`] per evaluated leg, in market order.
///
/// # Cost
///
/// The account and the cross-leg blob (each resident after its first load in a block) and one
/// `Market` per cross leg (likewise). No index, no position, no `FundingState`.
///
/// # ⚠️ DO NOT CACHE THIS, AND DO NOT INCREMENT IT — RE-PRICE, EVERY TIME
///
/// The legs are POSITION state; the answer is not. Every term moves with its own market's mark and
/// funding index while the user does nothing (R13) — exactly as for [`cross_fold`]. The one memo
/// is ADL's [`cross_health_for_adl`]: call-scoped, and keyed on every input this is a function of,
/// the `Market` blobs included — not a cache that could outlive a mark.
///
/// # Checked against the walk
///
/// In `debug_assertions` builds every call re-derives its answer with [`cross_fold`] and panics on
/// any difference — `W`, `E`, `Σ_C MM`, `has_cross`, the faulted count, and every per-leg value —
/// after checking the stored legs themselves against a fresh walk of the positions
/// (`debug_assert_cross_legs`): the `total_position_margin` pattern. A release build does no
/// walk.
pub fn cross_health<H: PerpHost>(
    context: &mut H,
    user: Address,
    mut legs: Option<&mut Vec<CrossHealthLeg>>,
) -> Result<CrossHealth, PerpError> {
    #[cfg(debug_assertions)]
    let pushed_from = legs.as_ref().map_or(0, |l| l.len());
    let w = storage::load_account_ref(context, user)?.perp_wallet_balance;
    let (mut pending_funding, mut upnl, mut cross_mm) = (0i128, 0i128, 0i128);
    let mut has_cross = false;
    let mut faulted: u8 = 0;
    if crate::margin::margin_type::cross_margin_enabled() {
        let stored = storage::load_cross_legs_ref(context, user)?;
        for leg in stored.iter() {
            let Some(market) = storage::load_market_ref(context, leg.market_id)? else {
                // Corrupt state: a non-zero position in a market that does not exist. Left out —
                // and flagged loudly in debug builds, as the walk does.
                debug_assert!(
                    false,
                    "cross health: {user}'s cross leg names unknown market {}",
                    leg.market_id
                );
                faulted = faulted.saturating_add(1);
                continue;
            };
            match cross_health_leg(&market, leg) {
                Ok(h) => {
                    pending_funding += h.pending_funding;
                    upnl += h.upnl;
                    cross_mm += h.mm;
                    has_cross = true;
                    if let Some(legs) = legs.as_mut() {
                        legs.push(h);
                    }
                }
                Err(_) => faulted = faulted.saturating_add(1),
            }
        }
    }
    let health = CrossHealth {
        w,
        e: w + pending_funding + upnl,
        cross_mm,
        has_cross,
        faulted_legs: faulted,
    };
    #[cfg(debug_assertions)]
    debug_assert_cross_health(
        context,
        user,
        &health,
        legs.as_deref().map(|l| &l[pushed_from..]),
    )?;
    Ok(health)
}

/// ADL's read of an opposite-side CROSSED holder: its health ([`cross_health`]) and the terms of
/// its leg in `market_id` — what [`cross_health`]'s `legs` output carries for that market, `None`
/// when the account holds no cross leg there or the check leaves it out — answered from the CALL's
/// memo when nothing the check is a function of has changed since it last priced this account in
/// this call: the stored wallet (by value), the stored cross legs (by `Arc` identity) and every
/// `Market` (the store's market epoch). See [`crate::typed_store::CrossHealthMemo`].
///
/// Why ADL: every loser of a sweep ranks the same opposite-side holders again, and between two
/// losers only the accounts a fill or a liquidation wrote change — the memo re-prices exactly those
/// (and every account, once any `Market` moved), where re-pricing all of them made a tick with L
/// losers cost `L × M × k` leg pricings (P4 review, finding 4).
///
/// That is NOT caching across the moves R13 is about — a mark or funding-index move is a `Market`
/// write, which moves the epoch and re-prices every entry. The memo is call-scoped (dropped by the
/// next call's `begin_call`), so it never carries an answer past the call that priced it.
///
/// `memoize: false` neither reads nor writes the memo — plain [`cross_health`]. ADL passes it for
/// the FIRST ranking of a call: keeping the memo costs a map entry per holder, which only a later
/// ranking in the same call can pay back, and most calls rank once.
///
/// Bit-for-bit [`cross_health`]'s answer; in `debug_assertions` builds every memo hit is re-priced
/// and compared. TOTAL as [`cross_health`]. With the gate off it is plain [`cross_health`]. `buf`
/// is the caller's scratch for the full check's legs, reused across calls.
pub fn cross_health_for_adl<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
    memoize: bool,
    buf: &mut Vec<CrossHealthLeg>,
) -> Result<(CrossHealth, Option<CrossHealthLeg>), PerpError> {
    fn fresh<H: PerpHost>(
        context: &mut H,
        user: Address,
        market_id: u64,
        buf: &mut Vec<CrossHealthLeg>,
    ) -> Result<(CrossHealth, Option<CrossHealthLeg>), PerpError> {
        buf.clear();
        let health = cross_health(context, user, Some(buf))?;
        Ok((health, buf.iter().find(|l| l.market_id == market_id).copied()))
    }
    if !memoize || !crate::margin::margin_type::cross_margin_enabled() {
        return fresh(context, user, market_id, buf);
    }
    #[cfg(test)]
    if memo_stats::bypassed() {
        return fresh(context, user, market_id, buf);
    }
    let wallet = storage::load_account_ref(context, user)?.perp_wallet_balance;
    let legs = storage::load_cross_legs_ref(context, user)?;
    if let Some((health, leg_market, leg)) =
        storage::cross_health_memo_hit(context, user, wallet, &legs)
    {
        let leg = if leg_market == market_id {
            leg
        } else {
            // The same inputs, another market's leg: priced alone, by the function the full check
            // prices it with — a leg naming no market, or one that overflows, is left out there.
            let priced = match legs.get(market_id) {
                Some(l) => storage::load_market_ref(context, market_id)?
                    .and_then(|market| cross_health_leg(&market, l).ok()),
                None => None,
            };
            storage::memo_cross_health_leg(context, user, market_id, priced);
            priced
        };
        #[cfg(debug_assertions)]
        {
            let mut check = Vec::new();
            let want = fresh(context, user, market_id, &mut check)?;
            debug_assert_eq!(
                (health, leg),
                want,
                "cross_health_for_adl: a stale memo for {user} in market {market_id}"
            );
        }
        #[cfg(test)]
        memo_stats::count(true);
        return Ok((health, leg));
    }
    #[cfg(test)]
    memo_stats::count(false);
    // Priced from the same `wallet` and `legs` the memo is keyed on: nothing is written between
    // their read above and the check's own.
    let (health, leg) = fresh(context, user, market_id, buf)?;
    storage::memo_cross_health(context, user, wallet, legs, &health, market_id, leg);
    Ok((health, leg))
}

/// Test builds only: [`cross_health_for_adl`]'s hits and misses on this thread, so a test can
/// show which answers the memo gave.
#[cfg(test)]
pub(crate) mod memo_stats {
    use std::cell::Cell;

    std::thread_local! {
        static HITS_MISSES: Cell<(u64, u64)> = const { Cell::new((0, 0)) };
        static BYPASS: Cell<bool> = const { Cell::new(false) };
    }

    /// Makes [`super::cross_health_for_adl`] re-price every time on this thread (`true`), so a
    /// test can run the same calls with and without the memo.
    pub(crate) fn bypass(on: bool) {
        BYPASS.with(|b| b.set(on));
    }

    pub(super) fn bypassed() -> bool {
        BYPASS.with(Cell::get)
    }

    pub(super) fn count(hit: bool) {
        HITS_MISSES.with(|c| {
            let (h, m) = c.get();
            c.set(if hit { (h + 1, m) } else { (h, m + 1) });
        });
    }

    /// `(hits, misses)` since the thread started or the last `take`, and resets them.
    pub(crate) fn take() -> (u64, u64) {
        HITS_MISSES.with(|c| c.replace((0, 0)))
    }
}

/// `debug_assertions` only — [`cross_health`]'s cross-check against the walk it replaces: the
/// stored legs against the positions ([`debug_assert_cross_legs`]), then every number against a
/// fresh [`cross_fold`] — `W`, `E`, `Σ_C MM`, `has_cross`, and (when `legs` is given) each leg's
/// `uPnL` / `MM` / `PF` against the fold's leg of a position CROSSED in force and non-zero. The
/// faulted count is held to the cross positions the fold could not evaluate: the cross legs
/// stored, less the cross legs the fold priced. Panics on any difference.
#[cfg(debug_assertions)]
pub(crate) fn debug_assert_cross_health<H: PerpHost>(
    context: &mut H,
    user: Address,
    health: &CrossHealth,
    legs: Option<&[CrossHealthLeg]>,
) -> Result<(), PerpError> {
    debug_assert_cross_legs(context, user, "cross_health")?;
    let mut walked = Vec::new();
    let fold = cross_fold(context, user, None, None, Some(&mut walked))?;
    let mut fold_legs: Vec<CrossHealthLeg> = walked
        .iter()
        .filter(|l| l.cross && l.has_position)
        .map(|l| CrossHealthLeg {
            market_id: l.market_id,
            upnl: l.upnl,
            mm: l.mm,
            pending_funding: l.pending_funding,
        })
        .collect();
    fold_legs.sort_by_key(|l| l.market_id);
    let held = if crate::margin::margin_type::cross_margin_enabled() {
        storage::load_cross_legs_ref(context, user)?.len()
    } else {
        0
    };
    let expected = CrossHealth {
        w: fold.w,
        e: fold.e,
        cross_mm: fold.cross_mm,
        has_cross: fold.has_cross,
        faulted_legs: held.saturating_sub(fold_legs.len()) as u8,
    };
    debug_assert_eq!(
        *health, expected,
        "cross_health for {user} disagrees with the cross_fold walk it replaces"
    );
    if let Some(legs) = legs {
        debug_assert_eq!(
            legs,
            fold_legs.as_slice(),
            "cross_health's legs for {user} disagree with the cross_fold walk's"
        );
    }
    Ok(())
}

// ── Derived-ooIM admission basis (the live enforcement gate) ─────────────────────────────────

/// `Σ_markets ooIM` for `user`, over the per-user market index — the account-level open-order
/// requirement, ISOLATED and CROSSED markets alike ([`CrossFold::oo_im_all`]).
///
/// Enumerates exactly the markets the user is active in (non-zero position OR at least one
/// resting order), which is precisely the support of the sum: a market the user has left
/// contributes `N = Bid = Ask = 0` ⇒ `ooIM = 0`. That is what the Phase 0 index was built for —
/// there is no other way to enumerate a user's markets, and walking every market on the exchange
/// would be unbounded.
///
/// `override_market` substitutes an IN-MEMORY position for one market id; see [`cross_fold`].
///
/// A projection of [`cross_fold_checked`] (cross P2): the walk, the override rule and the
/// `[INVARIANT]` refusal of an index entry naming no market all live there now, once.
///
/// Pure read — every loader it reaches is a `_ref` (cache-fill, never dirty-mark) reader, so it
/// enters no key into the block delta and cannot move the commitment.
///
/// # ⚠️ DO NOT CACHE THIS, AND DO NOT INCREMENT IT — RE-WALK, EVERY TIME
///
/// See the same warning on [`derived_available_balance_with`]. The account-level aggregate is a
/// LIVE quantity, not a ledger field: R13 measured `Δtotal == ΔooIM_B` on all 30 frames of a
/// hands-off window (`misc/binance-flip-and-admission.md` §3.14), i.e. the total moved with a
/// market's mark while the user did nothing. Any scheme that keeps a previous answer and adjusts it
/// by a delta silently freezes every OTHER market's `N`.
pub fn total_open_order_initial_margin<H: PerpHost>(
    context: &mut H,
    user: Address,
    override_market: Option<(u64, &crate::types::PerpPosition)>,
) -> Result<u128, PerpError> {
    // `W` is not part of the answer; a zero override spares the account load.
    let fold = cross_fold_checked(context, user, Some(0), override_market, None)?;
    Ok(fold.oo_im_all as u128)
}

/// The user's available balance — **the admission basis** — Binance's `availableBalance`:
///
/// ```text
/// A = cWB + Σ_C (uPnL_k − PIM_k) − Σ_{C∪I} ooIM_k          (see the notation block on CrossLeg)
/// ```
///
/// which, for an account with no position CROSSED in force (one that chose ISOLATED everywhere),
/// is the isolated basis it always was:
///
/// ```text
/// available = perp_wallet_balance − Σ_markets ooIM
/// ```
///
/// Cross unrealized profit COUNTS toward opening (Binance: "Available for Order"), it does not
/// count toward withdrawal — that is [`CrossFold::x`].
///
/// There is no gross-up term. Phase 1 needed one (`+ Σ margin_reserved`) because the escrow had
/// ALREADY been debited from the wallet, so subtracting Σ ooIM on top would have charged the
/// open-order requirement twice. Nothing is debited any more: `perp_wallet_balance` IS the gross
/// (Binance's `crossWalletBalance`), and adding anything back here would re-open that
/// double-count from the other side.
///
/// Signed and unclamped, in `i128`: clamping at zero would hide exactly the under-coverage the
/// gate exists to detect, and a mark move alone can legitimately push it negative.
pub fn derived_available_balance<H: PerpHost>(
    context: &mut H,
    user: Address,
) -> Result<i128, PerpError> {
    derived_available_balance_with(context, user, None, None)
}

/// [`derived_available_balance`] with in-memory overrides for the wallet and/or one market's
/// position — the form the fill paths need, where the authoritative values live in a registry
/// working copy that has not been flushed yet. [`CrossFold::a`] of [`cross_fold_checked`].
///
/// # ⚠️ DO NOT CACHE THE RESULT, AND DO NOT DERIVE IT FROM A PREVIOUS CALL BY SUBTRACTING A DELTA
///
/// This must be RECOMPUTED on every check. The temptation is real and the gates now invite it:
/// `rest_in_book`'s gate and the taker gates evaluate this at the POST state and read like
/// incremental arithmetic, and the identity `available(after) == available(before) − Δ ooIM`
/// genuinely holds — but **only within a single call**, where every other market's term is the same
/// integer on both sides. Across calls it does not hold at all: `ooIM_m` contains
/// `N_m = trunc(amount_m × mark_m)`, so every other market's term moves with ITS OWN mark, with no
/// action by the user (and, for a cross account, so does every other market's `uPnL` and `PF`).
///
/// Measured, twice over:
/// * **R13** — `Δtotal == ΔooIM_B` on 30/30 frames of a hands-off window, and the stronger
///   `availableBalance + totalOpenOrderInitialMargin == totalCrossWalletBalance` closing to `0E-8`
///   over 73 observations *while both terms moved in opposite directions and nothing was traded*:
///   `availableBalance` is a read-time residual, not a stored balance
///   (`misc/binance-flip-and-admission.md` §3.14).
/// * **R8** — an identically-priced probe was ACCEPTED, then REFUSED 4 seconds later, on nothing but
///   the mark falling `4.42 USD` (§1.6c / §3.14's calibration; `d(ooIM)/d(mark) = −2q_L/L`). A cached
///   `available` would have accepted the second probe.
///
/// A cached or delta-adjusted value is therefore not a stale optimisation, it is a WRONG ANSWER —
/// and on the permissive side, which is the side that funds an under-margined position.
pub fn derived_available_balance_with<H: PerpHost>(
    context: &mut H,
    user: Address,
    wallet_override: Option<i128>,
    override_market: Option<(u64, &crate::types::PerpPosition)>,
) -> Result<i128, PerpError> {
    Ok(cross_fold_checked(context, user, wallet_override, override_market, None)?.a)
}

/// What may LEAVE the perp wallet now — Binance's `maxWithdrawAmount`, [`CrossFold::x`] of
/// [`cross_fold_checked`]:
///
/// ```text
/// X = max(0, min(cWB − Σ_I ooIM − Σ_C MM,  A,  E − Σ_I ooIM − Σ_C MM))
/// ```
///
/// **THE money-out basis** (`transferFromPerp`, `internalTransfer` out of the perp wallet,
/// `depositInsuranceFund`, `addPositionMargin`), where [`derived_available_balance`] is the
/// ORDER basis. The difference is the whole point of cross margin's two numbers (cross report
/// §1.2, F3/F4): the first term holds no unrealized PnL at all, so cross profit can back an order
/// (it is in `A`) but can never leave the wallet, and the second term charges cross losses. A
/// negative cross wallet — a normal cross state since P2b (a realized loss, a funding charge or a
/// fee settles into `W` whatever its sign) — therefore withdraws NOTHING, however much cross
/// profit stands behind it: no money-out gate can walk an account away from its own receivable.
/// The third term is ours (see [`CrossFold::x`]): no money out may leave the account below cross
/// maintenance, `E − amount ≥ Σ_C MM + Σ_I ooIM` — J1's rule for opens, on the money-out side.
///
/// For an account with no position CROSSED in force `X = max(0, A)`, and every caller gates a
/// POSITIVE amount, for which `X ≥ amount ⇔ A ≥ amount`: the isolated money-out gates decide
/// exactly as they did on `A`.
///
/// Recomputed on every call, never cached — see [`derived_available_balance_with`].
pub fn derived_withdrawable_balance<H: PerpHost>(
    context: &mut H,
    user: Address,
) -> Result<i128, PerpError> {
    Ok(cross_fold_checked(context, user, None, None, None)?.x)
}

/// **The stale-price guard's account-wide walk** (v46 C, `docs/perpdex-v46-spec.md` Q40, Q43,
/// Q47, C1, C4, C16): the first member of `user`'s market index (`umkt`, in index order) that is a
/// STALE CROSS MARKET, or `None`. A member counts when it is
///
/// * stale (`risk::price_is_stale` on its `Market`, at the block time) — a pure compare, checked
///   first, so a fresh member costs only its `Market` load;
/// * CROSSED in force, and holds a position or book orders (`amount != 0 || total_buy_qty != 0 ||
///   total_sell_qty != 0`, the resting QUANTITY aggregates — C1, N2). A member holding only
///   untriggered conditional orders holds no margin and adds no PnL: excluded, so a TP / SL left
///   behind on a stale market never freezes the account;
/// * not HALTED in force (Q43): a halted market's mark is frozen on purpose, and no trading status
///   stops money-out. Once it resumes it counts again until its first push.
///
/// Isolated legs never count: the owner's isolated rule is the position's own market, which the
/// own-market check judges.
///
/// The loads are the `_ref` ones the cross fold makes next (`cross_fold_walk`: the index, then
/// `{Market, position}` per member) and the global status the own-market check already cached, so
/// on an opening order or a money-out every one of them is a cache hit there. A member naming no
/// market is corrupt state: an `[INVARIANT]` reject, as on the checked fold (C16).
///
/// Only the NEGATIVE verdict is memoised, per `(user, block time)` for the rest of the call
/// (`storage::stale_cross_none_memo`): a batch of N orders walks once while the account has no
/// stale member. A positive one is re-walked every time: an earlier item of the call can take the
/// member out (a reduce-only close, a modify's cancel), and `umkt` is read from the typed store,
/// which sees that.
///
/// Callers: placement (`trading::place_order_core`, after `-2023`, reason 40) and the two money-out
/// gates (`transferFromPerp(+Signed)`, `internalTransfer` from the perp wallet), through
/// [`refuse_if_stale_cross_market`].
pub fn stale_cross_market<H: PerpHost>(
    context: &mut H,
    user: Address,
) -> Result<Option<u64>, PerpError> {
    let now = context.timestamp();
    if storage::stale_cross_none_memo(context, user, now) {
        return Ok(None);
    }
    let markets = storage::load_user_markets_ref(context, user)?;
    for market_id in markets.iter().copied() {
        let Some(market) = storage::load_market_ref(context, market_id)? else {
            return Err(perp_invariant_err(format!(
                "stale-price guard: user market index holds unknown market {market_id}"
            )));
        };
        if !crate::risk::price_is_stale(&market, now) {
            continue;
        }
        let pos = storage::load_position_ref(context, user, market_id)?;
        let exposed = pos.amount != 0 || pos.total_buy_qty != 0 || pos.total_sell_qty != 0;
        if !exposed
            || crate::margin::margin_type::effective_margin_type(&pos)
                != crate::types::MarginType::Crossed
        {
            continue;
        }
        if storage::effective_trading_status(context, &market)?.is_halted() {
            continue;
        }
        return Ok(Some(market_id));
    }
    storage::memo_stale_cross_none(context, user, now);
    Ok(None)
}

/// [`stale_cross_market`] as a refusal: `reject` when `user` has a stale cross market. Pre-write.
pub fn refuse_if_stale_cross_market<H: PerpHost>(
    context: &mut H,
    user: Address,
    reject: &'static str,
) -> Result<(), PerpError> {
    match stale_cross_market(context, user)? {
        Some(_) => Err(perp_err(reject)),
        None => Ok(()),
    }
}

/// The affordability test on the derived basis: `available >= requirement`, with a NON-POSITIVE
/// requirement always affordable.
///
/// That exemption is the derived-basis restatement of the `has_available_perp(0) == true`
/// invariant (B1): **a risk-reducing or zero-cost action must never be gated on a balance the
/// user does not need.** `available` is signed and can be legitimately negative — a mark move
/// alone can push it there with no action by the user — so without the exemption a user in that
/// state would be refused precisely the operations that would REDUCE their risk: a pure-reduce
/// order (whose `Δ ooIM` is ≤ 0), a close, a cancel-driven cover. It widens no hole: every
/// POSITIVE requirement is still refused unless `available` covers it in full.
#[inline]
pub fn derived_can_afford(available: i128, requirement: i128) -> bool {
    requirement <= 0 || available >= requirement
}

/// `ooIM(after) − ooIM(before)` for one market — the marginal derived requirement of an operation
/// that changes a position's resting-order aggregates, its size, or its leverage.
///
/// Signed: an order that reduces net exposure lowers ooIM, and a fill that grows the position can
/// lower it too (a resting sell against a bigger long nets further). A non-positive delta is free
/// (see [`derived_can_afford`]).
///
/// Both positions are priced at the same mark (`market` is threaded, not re-read) and every ALREADY
/// resting order contributes its frozen term to both sides identically, so the difference isolates
/// the caller's operation and cannot pick up a market move no user action caused.
pub fn derived_requirement_delta(
    market: &crate::types::Market,
    before: &crate::types::PerpPosition,
    after: &crate::types::PerpPosition,
) -> Result<i128, PerpError> {
    Ok(position_open_order_margin(market, after)? as i128
        - position_open_order_margin(market, before)? as i128)
}

/// `getPositionRisk(address user, uint64 marketId) returns (AccountPosition)` — ONE
/// [`AccountPositionRow`] for one `(user, market)`. See the ABI doc comment in [`crate::interface`].
///
/// # ONE ROW TYPE, ONE ENCODER, TWO CALL PATHS
///
/// There is no per-selector encoding here at all: this builds the same [`AccountPositionRow`]
/// [`fold_account_margin`] pushes and hands it to the same [`AccountPositionRow::to_abi`]
/// `getAccount` uses. That is the whole point of the selector returning the struct rather than a
/// flat tuple — the single-market and bulk paths cannot report a different row for the same state
/// because there is only one function that writes a row out.
///
/// It replaced a hand-written `sol!` encoder listing all seventeen fields, which was a second
/// implementation of `to_abi` differing only in the type it filled. The row's VALUES could not drift
/// (one [`MarginInfo`], one [`margin_info_of`] call), but a field could still be dropped on the way
/// out of one encoder and not the other, and `liquidation_price` had already been a hand-plumbed
/// sixteenth number once. Now a field added to `AccountPosition` reaches both surfaces or neither.
pub fn run_get_position_risk<H: PerpHost>(
    input_bytes: &[u8],
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = getPositionRiskCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("getPositionRisk: invalid calldata"))?;

    // Market FIRST, so an unknown market rejects under THIS selector's name rather than under
    // `compute_margin_info`'s. The load inside `compute_margin_info` then hits the resident blob.
    if storage::load_market_ref(context, args.marketId)?.is_none() {
        return Err(perp_err("getPositionRisk: unknown market"));
    }
    let mut row = AccountPositionRow {
        market_id: args.marketId,
        info: compute_margin_info(context, args.user, args.marketId)?,
    };
    // A position CROSSED in force is priced against the WHOLE cross account (cross P2): its
    // liquidation price depends on the cross wallet and every other cross leg, so the row needs
    // the account fold — the index walk `getAccount` makes, under the same flat 20_000 (see the
    // gas note in `call`). Only an open cross position takes it: an ISOLATED row, or a flat one,
    // is complete as computed and costs exactly the two loads it always did.
    let crossed = row.info.margin_type == crate::types::MarginType::Crossed.code();
    if crossed && row.info.position_amt != 0 {
        let fold = cross_fold_checked(context, args.user, None, None, None)?;
        let market = storage::load_market_ref(context, args.marketId)?
            .ok_or_else(|| perp_err("getPositionRisk: unknown market"))?;
        apply_cross_row(&market, &mut row.info, &fold)?;
    }

    // `sol!` collapses a single-struct return to the struct itself, so `getPositionRiskReturn` IS
    // `IPerpDex::AccountPosition` — there is not even a per-selector wrapper type left to fill.
    Ok(Bytes::from(getPositionRiskCall::abi_encode_returns(
        &row.to_abi(),
    )))
}

/// **The cross liquidation price** of one position CROSSED in force: the mark price of ITS market
/// at which the whole cross account becomes liquidatable, every other cross leg held at its own
/// stored mark — Binance's `LP1` (cross report §1.5, §3.2).
///
/// The account condition is `E < Σ_C MM` (strict). Solved for this market's mark `P` it reads
///
/// ```text
/// N_k(P) + vQuote_k + [ cWB + Σ_{j≠k} (uPnL_j − MM_j) ]  <  MM_k(N_k(P))
/// ```
///
/// which is [`crate::math::is_above_maintenance_margin`]'s predicate with the bracket as the
/// position's margin — so [`crate::math::calc_liquidation_price`] BISECTS it as it does an isolated
/// position's, tier crossings and the slice form included, and the reported price is the exact flip
/// point of the cross condition, not a closed form of it. Algebraically it is Binance's
/// `LP1 = (WB − TMM1 + UPNL1 + cumB − Side1·Pos1·EP1) / (Pos1·MMR_B − Side1·Pos1)` with
/// `WB = cWB`, `TMM1 = Σ_{j≠k} MM_j`, `UPNL1 = Σ_{j≠k} uPnL_j`.
///
/// `cWB` already carries this leg's own pending funding (`PF_k` is in `Σ_C PF`), so the bracket
/// adds nothing more for it. `leg` supplies this leg's own `uPnL_k` and `MM_k` as `fold` summed
/// them; `fold` is the account's [`CrossFold`].
///
/// The same `0` conventions as the isolated search: flat ⇒ `0`; a long the account carries at
/// every price ⇒ `0`.
///
/// The bracket is handed to the search in `i128`, exactly: it is derived from the `i128` wallet
/// (T1) and is not bounded by `i64`. It used to be narrowed to `i64` here, which made `getAccount`
/// and `getPositionRisk` revert for an account holding a cross position once `cWB + Σ_{j≠k}` passed
/// `i64` — a wallet the uncapped fee sink, a close credit, funding or an ADL cover can reach. A
/// long on such a bracket is covered at every price (`0`); a short's flip is still a real price.
pub fn cross_liquidation_price(
    market: &crate::types::Market,
    amount: i64,
    v_quote_balance: i64,
    leg: &CrossLeg,
    fold: &CrossFold,
) -> Result<u64, PerpError> {
    let others = (fold.cross_upnl - leg.upnl) - (fold.cross_mm - leg.mm);
    crate::math::calc_liquidation_price(
        &market.tiers,
        amount,
        v_quote_balance,
        fold.cwb + others,
        market.base_decimals,
        market.price_decimals,
    )
}

/// Turns the row [`margin_info_of`] computed for a position CROSSED in force into its CROSS shape
/// (cross P2, report §3.5 — Binance's V3 cross rows):
///
/// * `isolatedWallet = 0` — a cross position has no silo (`storage::save_position` asserts
///   `pos.margin == 0`), and `isolatedMargin = 0` — there is no isolated equity, the position's
///   equity is the account's;
/// * `liquidationPrice` = [`cross_liquidation_price`] against `fold`.
///
/// Every other field — notional, uPnL, PIM, ooIM, IM, MM, entry, the inputs — is a property of the
/// position alone and is the same number as for an isolated row. The row's own `uPnL_k` / `MM_k`
/// for the price search are read off the row (`uPnL = 0` at a zero mark, as [`cross_leg`] counts
/// it): the same functions the fold summed them with, which `row_cross_leg` checks in debug builds.
fn apply_cross_row(
    market: &crate::types::Market,
    info: &mut MarginInfo,
    fold: &CrossFold,
) -> Result<(), PerpError> {
    debug_assert_eq!(info.margin_type, crate::types::MarginType::Crossed.code());
    debug_assert_eq!(info.position_margin, 0, "a cross position holds no isolated margin");
    info.position_margin = 0;
    info.isolated_margin = 0;
    if info.position_amt != 0 {
        let leg = CrossLeg {
            market_id: market.market_id,
            cross: true,
            has_position: true,
            upnl: if info.mark_price == 0 { 0 } else { info.unrealized_profit as i128 },
            mm: info.maint_margin as i128,
            ..CrossLeg::default()
        };
        info.liquidation_price =
            cross_liquidation_price(market, info.position_amt, info.v_quote_balance, &leg, fold)?;
    }
    Ok(())
}

/// One row of `getAccount`'s `positions[]`: a market id and the [`MarginInfo`] for it.
///
/// **Captured, never recomputed.** [`fold_account_margin`] already builds a full `MarginInfo` per
/// market and used to discard everything but the six Σ terms; a row is that same value kept. So
/// `getAccount` returning the rows costs no additional load, no second walk and no second
/// derivation — which is also what makes a bulk row and the one `getPositionRisk` returns incapable
/// of disagreeing: they are the same `margin_info_of` output through the same encoder.
///
/// Bounded by [`crate::types::MAX_USER_MARKETS`] (16) on the index-driven path and by
/// [`MAX_MARGIN_INFO_MARKETS`] (64) on the caller-list one, so the array cannot grow unbounded
/// under a flat gas price.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AccountPositionRow {
    /// The market this row is for.
    pub market_id: u64,
    /// Every reported margin quantity for this `(user, market_id)` — the whole row bar its id.
    pub info: MarginInfo,
}

impl AccountPositionRow {
    /// ABI form of this row.
    ///
    /// **THE ONLY PLACE A ROW IS WRITTEN OUT.** Both surfaces that report one — the bulk
    /// `getAccount().positions[]` and the single-market [`run_get_position_risk`] — end here, so a
    /// field added to `AccountPosition` reaches both or neither. There is no second encoder to keep
    /// in step; there used to be two, and `liquidation_price` had already gone missing from one.
    ///
    /// The VALUES could not drift even then (one [`MarginInfo`] per row), but a field could still be
    /// dropped on the way out, which is what
    /// `margin::view::tests::get_account_positions_agree_with_get_position_risk_field_for_field`
    /// checks — over both CALL PATHS, since the encoder is now shared and only the path differs.
    ///
    /// `liquidationPrice` is read off the same [`MarginInfo`] as everything else, so the bulk path
    /// carries it for zero extra loads and a multi-market backend needs no `1 + N` calls for it.
    pub fn to_abi(&self) -> crate::interface::IPerpDex::AccountPosition {
        let i = &self.info;
        crate::interface::IPerpDex::AccountPosition {
            marketId: self.market_id,
            markPrice: i.mark_price,
            positionAmt: i.position_amt,
            vQuoteBalance: i.v_quote_balance,
            leverage: i.leverage,
            bidNotional: i.bid_notional,
            askNotional: i.ask_notional,
            entryPrice: i.entry_price,
            notional: i.notional,
            unrealizedProfit: i.unrealized_profit,
            isolatedMargin: i.isolated_margin,
            positionInitialMargin: i.position_initial_margin,
            openOrderInitialMargin: i.open_order_initial_margin,
            initialMargin: i.initial_margin,
            maintMargin: i.maint_margin,
            isolatedWallet: i.position_margin,
            liquidationPrice: i.liquidation_price,
            cumulativeRealizedPnl: i.cumulative_realized_pnl,
            marginType: i.margin_type,
        }
    }
}

// ── Account-level Σ walkers (ONE implementation, two ABI entry points) ───────────────────────
//
// `getAccount` and `getAccountMargin` report the same account-level scalars and differ in exactly
// one thing: where the market set comes from (the per-user index vs the caller's `uint64[]`).
// Everything below the market set — the per-market fold, the six Σ accumulators, the narrowing,
// and the four balance identities — lives here, once. Two copies of margin arithmetic that can
// drift is the failure this layer exists to remove, so there is no second Σ anywhere: an entry
// point that wants account-level numbers calls [`account_margin_scalars`] or it is a bug.

/// Where a market set came from. This selects the ERROR SHAPE for an id that names no market, and
/// **nothing else** — the arithmetic is bit-identical either way, which is the whole point.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MarketSetSource {
    /// The per-user market index (`umkt`) — engine-maintained, therefore TRUSTED and already a
    /// set. An id in it that names no market is corrupt state, not a caller mistake, and is raised
    /// as an `[INVARIANT]` reject — the same guard [`total_open_order_initial_margin`] applies
    /// while walking this same set.
    UserIndex,
    /// A caller-supplied `uint64[]`. An unknown id is an ordinary business reject, labelled with
    /// the offending id so the caller can tell WHICH entry failed. Duplicates are folded once.
    CallerList,
}

/// The six Σ accumulators, in accumulator width so the fold cannot overflow before it is narrowed.
///
/// `total_position_margin` is `Σ isolatedWallet` — the money physically sitting in the position
/// silos. It is the term that separates Binance's `totalWalletBalance` (gross) from its
/// `totalCrossWalletBalance` (our stored `perp_wallet_balance`).
///
/// It is ALSO a stored scalar — [`crate::types::UserAccount::total_position_margin`], maintained by
/// `storage::save_position` — which is what makes the `AccountBalanceChanged` emit path walk-free.
/// This fold still WALKS it, deliberately and on purpose: `getAccount` is loading every position blob
/// anyway (it needs `amount`, `v_quote_balance`, `leverage` and both side aggregates per market), so
/// the walked value is free here, and it is the independent ground truth the `debug_assertions`
/// cross-check in [`index_account_scalars`] compares the stored field against. Do NOT "optimise" this
/// accumulator into a read of the stored field — that would delete the only guard against the stored
/// one drifting. (The since-deleted `total_perp_collateral` "TC" aggregate is a different story; see
/// the note on the stored field for why its recorded objection does not apply to `Σ pos.margin`.)
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AccountMarginTotals {
    /// Σ `initialMargin`.
    pub total_initial_margin: u128,
    /// Σ `positionInitialMargin`.
    pub total_position_initial_margin: u128,
    /// Σ `openOrderInitialMargin` — the same quantity [`total_open_order_initial_margin`] folds
    /// for the admission gate, over the same per-market helper.
    pub total_open_order_initial_margin: u128,
    /// Σ `maintMargin`.
    pub total_maint_margin: u128,
    /// Σ `unrealizedProfit`.
    pub total_unrealized_profit: i128,
    /// Σ `isolatedWallet` — the silos.
    pub total_position_margin: i128,
    /// The cross-margin sums (cross P2) over the same legs, through the SAME [`CrossSums`] the
    /// admission basis ([`cross_fold`]) adds them with.
    pub cross: CrossSums,
}

impl AccountMarginTotals {
    /// Add one market's [`MarginInfo`] and its [`CrossLeg`] to every accumulator. The ONLY place
    /// the row terms are summed, so the in-index and the entering-a-new-market arms of
    /// [`fold_account_margin`] cannot accumulate different sets of fields.
    #[inline]
    fn add(&mut self, info: &MarginInfo, leg: &CrossLeg) {
        self.total_initial_margin += info.initial_margin;
        self.total_position_initial_margin += info.position_initial_margin as u128;
        self.total_open_order_initial_margin += info.open_order_initial_margin;
        self.total_maint_margin += info.maint_margin as u128;
        self.total_unrealized_profit += info.unrealized_profit as i128;
        self.total_position_margin += info.position_margin as i128;
        self.cross.add(leg);
    }
}

/// Every account-level scalar either view reports, at the ABI's widths with the balance identities
/// applied. Computed ONCE by [`account_margin_scalars`], so the two entry points can only differ in
/// which of these fields they encode.
///
/// The fields derived from the wallet `W` or `Σ pos.margin` (both `i128` in storage, T1) are
/// `i128` / `u128` here and `int128` / `uint128` in the ABI: they are carried exactly, never
/// narrowed, so no balance an account can reach makes either view revert. The rest — the
/// unrealized-profit and margin sums over at most `MAX_USER_MARKETS` legs, none of which involves
/// the wallet — keep their `int64` / `uint64` widths and their checked narrowing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AccountMarginScalars {
    /// Binance `totalWalletBalance` — the GROSS wallet: `totalCrossWalletBalance + Σ isolatedWallet`.
    /// Complete only when the market set is the whole index (see [`MarketSetSource`]).
    pub total_wallet_balance: i128,
    /// Binance `totalCrossWalletBalance` — `cWB = perp_wallet_balance + Σ_C PF_k`: the stored
    /// cross wallet plus the funding every position CROSSED in force has accrued and not yet
    /// settled (cross P2; see [`CrossFold::cwb`]). Exactly the stored wallet for an account with no
    /// cross position. Signed and unclamped.
    pub total_cross_wallet_balance: i128,
    /// The stored `perp_wallet_balance` (`W`), verbatim — what `AccountBalanceChanged` publishes as
    /// its `totalCrossWalletBalance`, which carries no unsettled funding (the event reports the
    /// ledger, the views report Binance's instant-settlement number). Equal to
    /// [`Self::total_cross_wallet_balance`] unless a cross position has funding pending. `i128`,
    /// like the stored field: it is not encoded by either view, so it is never narrowed.
    pub perp_wallet_balance: i128,
    /// Binance `totalMarginBalance` = `totalWalletBalance + totalUnrealizedProfit` — total account
    /// EQUITY. Note this is GROSS-based, so it is NOT `total_cross_wallet_balance + upnl`.
    pub total_margin_balance: i128,
    /// `E = totalCrossWalletBalance + Σ_C uPnL_k` — the CROSS margin balance, Binance's
    /// account-level "margin balance" of the cross positions, the left side of the cross
    /// liquidation condition `E < Σ_C MM_k`. Only CROSSED positions' unrealized profit is in it
    /// (cross P2, G16: it used to add every position's, isolated ones included); for an account
    /// with no cross position it is the cross wallet itself.
    pub cross_margin_balance: i128,
    /// Binance `totalCrossUnPnl` = `Σ_C uPnL_k`.
    pub total_cross_unrealized_profit: i64,
    /// `Σ_C MM_k` — the maintenance margin of the positions CROSSED in force.
    pub total_cross_maint_margin: u64,
    /// Binance `maxWithdrawAmount` = `max(0, min(cWB − Σ_I ooIM − Σ_C MM, availableBalance))`, held
    /// to cross maintenance by a third term of ours (`E − Σ_I ooIM − Σ_C MM`, [`CrossFold::x`]);
    /// `max(0, availableBalance)` for an account with no cross position.
    pub max_withdraw_amount: u128,
    /// The whole cross fold these fields were taken from, in `i128`.
    pub cross: CrossFold,
    /// Binance `totalUnrealizedProfit` = Σ `unrealizedProfit`.
    pub total_unrealized_profit: i64,
    /// Binance `totalInitialMargin` (== the next two, summed).
    pub total_initial_margin: u64,
    /// Binance `totalPositionInitialMargin`.
    pub total_position_initial_margin: u64,
    /// Binance `totalOpenOrderInitialMargin`.
    pub total_open_order_initial_margin: u64,
    /// Binance `totalMaintMargin`.
    pub total_maint_margin: u64,
    /// Binance `availableBalance` = `A = cWB + Σ_C (uPnL_k − PIM_k) − Σ ooIM` ([`CrossFold::a`]),
    /// i.e. `totalCrossWalletBalance − totalOpenOrderInitialMargin` for an account with no cross
    /// position, and deliberately **NOT clamped at zero** (Binance's is; see
    /// [`run_get_account_margin`]). Cross-based, not gross: the silos are already out of the cross
    /// wallet.
    pub available_balance: i128,
}

/// The [`CrossLeg`] of a row the wide fold has just priced — off the same `(market, position)`
/// (both resident, so these are cache hits, not loads) through the same [`cross_leg`] the
/// admission basis uses. In debug builds it is checked term for term against the row it sits
/// beside: the leg and the row are two readings of one set of functions and must agree.
fn row_cross_leg<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
    over: Option<&crate::types::PerpPosition>,
    info: &MarginInfo,
) -> Result<CrossLeg, PerpError> {
    let market = storage::load_market_ref(context, market_id)?
        .ok_or_else(|| perp_err("marginInfo: unknown market"))?;
    let leg = match over {
        Some(over) => cross_leg(&market, over)?,
        None => {
            let pos = storage::load_position_ref(context, user, market_id)?;
            cross_leg(&market, &pos)?
        }
    };
    debug_assert_eq!(leg.oo_im, info.open_order_initial_margin as i128, "leg vs row: ooIM");
    debug_assert_eq!(leg.cross, info.margin_type == crate::types::MarginType::Crossed.code());
    if leg.cross {
        debug_assert_eq!(
            (leg.pim, leg.mm),
            (info.position_initial_margin as i128, info.maint_margin as i128),
            "leg vs row: PIM / MM"
        );
        if info.mark_price != 0 {
            debug_assert_eq!(leg.upnl, info.unrealized_profit as i128, "leg vs row: uPnL");
        }
    }
    Ok(leg)
}

/// Fold [`compute_margin_info`] over a market set. **The only account-level Σ in the engine.**
///
/// Deterministic: the ids are consumed in iteration order with no map iteration anywhere, and a
/// repeated id is folded ONCE (a duplicate would double-count every total). The index is already a
/// set, so the dedup is a no-op there and exists for the caller-list path.
///
/// Pure read — every loader it reaches is a `_ref` (cache-fill, never dirty-mark) reader, so it
/// enters no key into the block delta and cannot move the commitment.
///
/// # `override_market` — pricing the state a caller is ABOUT to write
///
/// Substitutes an IN-MEMORY position for one market id, so a gate can fold the hypothetical
/// post-write account WITHOUT touching storage. Semantics are **verbatim**
/// [`total_open_order_initial_margin`]'s, including the case that matters most: when the overridden
/// id is not yet in the market set — a user ENTERING a market, whose index entry is only written at
/// save time — its term is appended anyway, and a market id that names no market contributes
/// nothing. Every other market's term is read from storage exactly as without the override, which is
/// what makes the two forms comparable within one call.
///
/// ⚠️ **No live caller passes `Some` here today.** The placement gate takes the LEAN
/// [`derived_available_balance_with`] (whose own override, on
/// [`total_open_order_initial_margin`], IS live), and this fold's only remaining callers are the two
/// READ selectors, which price stored state. Kept because it is the one form in which this fold can price
/// an unwritten state, it costs a matched `None` on the live paths, and its
/// entering-a-new-market rule is the subtle half of the pair `derived_available_balance_with`
/// relies on — the two must stay semantically identical, and the `debug_assertions` check in
/// [`index_account_scalars`] is what compares them.
///
/// # `rows` — KEEPING what the fold already computed
///
/// Every iteration builds a complete [`MarginInfo`] and, historically, threw all but six numbers of
/// it away. `Some(sink)` pushes one [`AccountPositionRow`] per folded market instead, in the same
/// order the ids were consumed, so `getAccount` can publish the per-market detail behind its totals
/// for **zero extra loads and zero extra arithmetic** — it is the value that was already in hand.
/// `None` keeps the discard for the callers that only want the sums.
///
/// This is the ONLY sanctioned way to obtain those rows. A second walk that re-derives them would
/// re-open the exact `1 + N` inconsistency `getAccount`'s one-call shape exists to close: two
/// traversals can only be guaranteed to see one state by accident.
pub fn fold_account_margin<H: PerpHost, I: IntoIterator<Item = u64>>(
    context: &mut H,
    user: Address,
    market_ids: I,
    source: MarketSetSource,
    who: &str,
    override_market: Option<(u64, &crate::types::PerpPosition)>,
    mut rows: Option<&mut Vec<AccountPositionRow>>,
) -> Result<AccountMarginTotals, PerpError> {
    let market_ids = market_ids.into_iter();
    let mut totals = AccountMarginTotals::default();
    let (lower, _) = market_ids.size_hint();
    let mut seen: Vec<u64> = Vec::with_capacity(lower);
    let mut applied_override = false;
    for market_id in market_ids {
        // O(n^2) over a set bounded by MAX_MARGIN_INFO_MARKETS (64) / MAX_USER_MARKETS (16).
        if seen.contains(&market_id) {
            continue;
        }
        seen.push(market_id);
        if source == MarketSetSource::UserIndex
            && storage::load_market_ref(context, market_id)?.is_none()
        {
            // Checked here rather than by reshaping `compute_margin_info`'s reject, so that its
            // OTHER rejects (the overflow guards) stay ordinary rejects on this path too. Same
            // guard, same wording as `total_open_order_initial_margin`.
            return Err(perp_invariant_err(format!(
                "{who}: user market index holds unknown market {market_id}"
            )));
        }
        let over = match override_market {
            Some((id, over)) if id == market_id => {
                applied_override = true;
                Some(over)
            }
            _ => None,
        };
        let info = match over {
            Some(over) => compute_margin_info_at(context, market_id, over),
            None => compute_margin_info(context, user, market_id),
        }
        .map_err(|e| relabel_market(e, who, market_id))?;
        let leg = row_cross_leg(context, user, market_id, over, &info)
            .map_err(|e| relabel_market(e, who, market_id))?;
        totals.add(&info, &leg);
        // Kept, not recomputed: `info` is the value the six Σ terms above were just taken from.
        if let Some(rows) = rows.as_mut() {
            rows.push(AccountPositionRow { market_id, info });
        }
    }
    if let Some((id, over)) = override_market {
        if !applied_override {
            // Entering a market: the index is only written at save time, so the id the caller is
            // pricing is legitimately absent. A market that does not exist contributes nothing
            // (the placement path rejects an unknown market long before this point).
            if let Some(market) = storage::load_market_ref(context, id)? {
                let info = margin_info_of(&market, over).map_err(|e| relabel_market(e, who, id))?;
                let leg = row_cross_leg(context, user, id, Some(over), &info)
                    .map_err(|e| relabel_market(e, who, id))?;
                totals.add(&info, &leg);
                // Appended for the same reason its term is: the row set must name exactly the
                // market set the totals were summed over, override arm included.
                if let Some(rows) = rows.as_mut() {
                    rows.push(AccountPositionRow {
                        market_id: id,
                        info,
                    });
                }
            }
        }
    }
    Ok(totals)
}

/// [`fold_account_margin`] plus the stored cross wallet, narrowed to the ABI's widths with the
/// balance identities applied. **The single source of every account-level scalar.**
///
/// ```text
/// totalCrossWalletBalance = cWB = perp_wallet_balance + Σ_C PF_k        (stored + unsettled)
/// totalWalletBalance      = totalCrossWalletBalance + Σ isolatedWallet           (Binance gross)
/// totalMarginBalance      = totalWalletBalance      + totalUnrealizedProfit      (equity)
/// crossMarginBalance      = E = totalCrossWalletBalance + Σ_C uPnL_k
/// availableBalance        = A = totalCrossWalletBalance + Σ_C (uPnL_k − PIM_k)
///                               − totalOpenOrderInitialMargin
/// maxWithdrawAmount       = X = max(0, min(cWB − Σ_I ooIM − Σ_C MM, A,
///                                          E − Σ_I ooIM − Σ_C MM))
/// ```
///
/// (cross P2; the cross terms come from [`CrossSums::finish`], the formulas the admission basis
/// uses.) With no position CROSSED in force — an account that chose ISOLATED everywhere — `cWB`
/// is the stored wallet, `crossMarginBalance` is the wallet, `availableBalance` is
/// `totalCrossWalletBalance − totalOpenOrderInitialMargin` and `maxWithdrawAmount` is
/// `max(0, availableBalance)`, exactly as before.
///
/// Each narrowing is the point where a pathological state surfaces as a clean revert instead of
/// wrapping.
///
/// `override_market` is [`fold_account_margin`]'s, unchanged. The stored cross wallet is NOT
/// overridable and does not need to be: every caller that supplies a position override is pricing a
/// hypothetical whose wallet leg has not moved (resting an order escrows nothing), so the stored
/// value IS the post-state one.
///
/// `rows` is [`fold_account_margin`]'s, passed straight through: the scalars and the per-market rows
/// come out of ONE walk, at one state, which is the property `getAccount`'s single-call shape rests
/// on.
pub fn account_margin_scalars<H: PerpHost, I: IntoIterator<Item = u64>>(
    context: &mut H,
    user: Address,
    market_ids: I,
    source: MarketSetSource,
    who: &str,
    override_market: Option<(u64, &crate::types::PerpPosition)>,
    mut rows: Option<&mut Vec<AccountPositionRow>>,
) -> Result<AccountMarginScalars, PerpError> {
    let first_row = rows.as_ref().map_or(0, |r| r.len());
    let totals = fold_account_margin(
        context,
        user,
        market_ids,
        source,
        who,
        override_market,
        rows.as_deref_mut(),
    )?;
    // Signed and unclamped: this is the CROSS wallet exactly as stored. A negative value is a
    // settled receivable (see `types::UserAccount::perp_wallet_balance`), and hiding it behind a
    // `uint64` floor is precisely the blind spot the old `availablePerpBalance` had.
    let perp_wallet_balance = storage::load_account_ref(context, user)?.perp_wallet_balance;
    // The cross quantities over the same legs, through the same formulas as the admission basis
    // (`CrossSums::finish`). For an account with no position CROSSED in force: `cWB = W`,
    // `A = W − Σ ooIM`, `X = max(0, A)`, `E = W` and every other cross term 0.
    let cross = totals.cross.finish(perp_wallet_balance, 0);
    // The rows this walk pushed for positions CROSSED in force take their cross shape against the
    // fold just finished — the same fold the scalars below are narrowed from, so a row's
    // liquidation price and the account's totals describe one state.
    if let Some(rows) = rows {
        for row in rows[first_row..].iter_mut() {
            if row.info.margin_type == crate::types::MarginType::Crossed.code() {
                let market = storage::load_market_ref(context, row.market_id)?
                    .ok_or_else(|| perp_err(format!("{who}: market {} vanished", row.market_id)))?;
                apply_cross_row(&market, &mut row.info, &cross)
                    .map_err(|e| relabel_market(e, who, row.market_id))?;
            }
        }
    }

    // Narrowing only for the sums that do not involve the wallet: unrealized profit and the margin
    // requirements, over at most `MAX_USER_MARKETS` legs. A state that trips one of these makes the
    // view revert (a reverted `eth_call`: no write, no halt) rather than report a wrong number.
    let narrow_u64 = |v: u128, what: &str| {
        u64::try_from(v).map_err(|_| perp_overflow(format_args!("{who}: {what}")))
    };
    let narrow_i64 = |v: i128, what: &str| {
        i64::try_from(v).map_err(|_| perp_overflow(format_args!("{who}: {what}")))
    };

    let total_unrealized_profit =
        narrow_i64(totals.total_unrealized_profit, "total unrealized profit")?;
    let total_open_order_initial_margin = narrow_u64(
        totals.total_open_order_initial_margin,
        "total open-order initial margin",
    )?;
    // The wallet-derived fields are carried in `i128` / `u128` exactly as the fold produced them —
    // `int128` / `uint128` in the ABI — so no reachable balance makes the view revert. Each sum is
    // plain `i128` arithmetic and cannot leave `i128`: `W` moves by at most about `2^64` per
    // operation (so `2^127` is about `2^63` operations away), `Σ pos.margin` and every per-leg sum
    // here are over at most `MAX_USER_MARKETS` legs of `i64`-bounded terms (`< 2^68`).
    let total_wallet_balance = cross.cwb + totals.total_position_margin;

    Ok(AccountMarginScalars {
        total_wallet_balance,
        total_cross_wallet_balance: cross.cwb,
        perp_wallet_balance,
        total_margin_balance: total_wallet_balance + totals.total_unrealized_profit,
        cross_margin_balance: cross.e,
        total_cross_unrealized_profit: narrow_i64(
            cross.cross_upnl,
            "total cross unrealized profit",
        )?,
        // `MM_k >= 0` for every leg, so the sum is non-negative; `.max(0)` only keeps the cast
        // total.
        total_cross_maint_margin: narrow_u64(
            cross.cross_mm.max(0) as u128,
            "total cross maintenance margin",
        )?,
        // `X = max(0, …)` (`CrossSums::finish`), so `unsigned_abs` is the value itself.
        max_withdraw_amount: cross.x.unsigned_abs(),
        cross,
        total_unrealized_profit,
        total_initial_margin: narrow_u64(totals.total_initial_margin, "total initial margin")?,
        total_position_initial_margin: narrow_u64(
            totals.total_position_initial_margin,
            "total position initial margin",
        )?,
        total_open_order_initial_margin,
        total_maint_margin: narrow_u64(totals.total_maint_margin, "total maintenance margin")?,
        available_balance: cross.a,
    })
}

/// `getAccountMargin(address user, uint64[] marketIds) returns (...)`.
///
/// A thin shell over [`account_margin_scalars`] with [`MarketSetSource::CallerList`] — the
/// arithmetic is shared verbatim with `getAccount`, which passes the per-user index instead. This
/// function contains no margin math of its own.
///
/// # Why the wallet field is called `totalCrossWalletBalance` and not `walletBalance`
///
/// It used to be called `walletBalance`, and that was a NAMING BUG: Binance's `walletBalance` is
/// the GROSS wallet, ours is the cross wallet, and the two differ by `Σ isolatedWallet` — a full
/// position's margin. Anyone comparing the two same-named fields was off by exactly that.
/// Binance keeps THREE nested balances and derives the innermost on read:
///
/// ```text
/// walletBalance                                                (gross)
/// crossWalletBalance = walletBalance      − Σ isolatedWallet   (net of positions)
/// availableBalance   = crossWalletBalance − Σ ooIM             (net of open orders)
/// ```
///
/// Only the outer two are ledger state there; `Σ ooIM` is never debited from anything. We keep
/// exactly ONE stored balance and it is the MIDDLE one: `perp_wallet_balance` has had the
/// position leg physically taken out of it (margin moves to `pos.margin` at open) and the
/// open-order leg NOT — the escrow that used to debit it was deleted. So
///
/// ```text
/// our totalCrossWalletBalance == Binance totalCrossWalletBalance
/// our availableBalance        == Binance availableBalance  == cross − Σ ooIM
/// Binance totalWalletBalance  == our cross + Σ isolatedWallet   ← `getAccount` returns this
/// ```
///
/// and `availableBalance` here is genuinely spendable headroom — the SAME quantity the engine's
/// admission gates enforce ([`derived_available_balance`]), not a parallel reporting number.
/// (Under the old escrow it double-subtracted the open-order requirement; that caveat is gone
/// with the escrow.)
///
/// `marginBalance` was renamed `crossMarginBalance` for the same reason, and since the cross flip
/// (R8) it is the cross margin balance `E = cross + Σ_CROSSED upnl` — `getAccount`'s field of the
/// same name — whereas Binance's `totalMarginBalance` is `GROSS + Σ upnl`. `getAccount` returns
/// that one.
///
/// # Why `totalWalletBalance` is deliberately NOT returned here
///
/// It would be a total that is not total. `Σ isolatedWallet` over a caller-supplied SHORT list
/// under-counts the silos, so the "gross wallet" it implies would be lower than the real one — and
/// unlike `totalOpenOrderInitialMargin`, whose under-count at least errs toward reporting LESS
/// headroom, an under-counted gross wallet errs toward reporting the account as poorer than it is
/// while giving the field a name that promises completeness. `getAccount` walks the whole index and
/// can name it honestly; this entry point cannot, so it does not offer the field at all.
///
/// # The one deliberate departure from Binance
///
/// **`availableBalance` is NOT clamped at zero.** Binance's is: it was measured reporting
/// `0.00000000` where the true value was `−0.00085981`, and the reference doc's own verdict is
/// that you therefore **cannot use it to tell whether an account is under-covered**. Ours is
/// `int64` and is allowed to go negative — strictly more information, at no cost. A negative
/// value is not an error state and triggers nothing here: like Binance, we do not tear resting
/// orders down mid-life on a mark move, and this call could not write anything if it wanted to.
///
/// Note the sum is over the CALLER'S list of market ids, while the engine's own gate sums over
/// the per-user market index. They agree exactly when the list covers the index; a short list
/// under-counts `totalOpenOrderInitialMargin` and therefore over-reports `availableBalance`.
pub fn run_get_account_margin<H: PerpHost>(
    input_bytes: &[u8],
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = getAccountMarginCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("getAccountMargin: invalid calldata"))?;
    if args.marketIds.len() > MAX_MARGIN_INFO_MARKETS {
        return Err(perp_err(format!(
            "getAccountMargin: at most {MAX_MARGIN_INFO_MARKETS} market ids"
        )));
    }

    let s = account_margin_scalars(
        context,
        args.user,
        args.marketIds.iter().copied(),
        MarketSetSource::CallerList,
        "getAccountMargin",
        None,
        // Scalars only: this selector's return shape is the account block, with no per-market rows.
        None,
    )?;

    // `crossMarginBalance` is the cross margin balance `E` over the listed markets
    // (`AccountMarginScalars::cross_margin_balance`: `totalCrossWalletBalance` plus the unrealised
    // PnL of the CROSSED positions only — cross P2 / G16), the same quantity `getAccount` names so.
    // Until the cross flip (R8) this selector kept its pre-cross definition,
    // `totalCrossWalletBalance + totalUnrealizedProfit` (ISOLATED positions' PnL included).
    Ok(Bytes::from(getAccountMarginCall::abi_encode_returns(
        &getAccountMarginReturn {
            totalCrossWalletBalance: s.total_cross_wallet_balance,
            crossMarginBalance: s.cross_margin_balance,
            totalInitialMargin: s.total_initial_margin,
            totalPositionInitialMargin: s.total_position_initial_margin,
            totalOpenOrderInitialMargin: s.total_open_order_initial_margin,
            totalMaintMargin: s.total_maint_margin,
            totalUnrealizedProfit: s.total_unrealized_profit,
            availableBalance: s.available_balance,
        },
    )))
}

// ── The index-driven account view (ONE producer, two consumers) ──────────────────────────────

/// Every account-level number the precompile publishes for one user, folded over the PER-USER
/// MARKET INDEX — so every total is COMPLETE by construction.
///
/// **REST-only.** `getAccount(address)` ([`crate::account::run_get_account`]) is the sole consumer:
/// the seven account-level MARGIN totals in here are Binance `/fapi/v2/account` fields, not
/// `ACCOUNT_UPDATE` fields, and the `AccountBalanceChanged` snapshot no longer carries them (it takes
/// [`index_account_wallet_balances`] instead). The two surfaces still share three fields —
/// `usdcBalance`, `totalWalletBalance`, `totalCrossWalletBalance` — and must report the same numbers
/// for them; that is pinned by
/// `margin::view::tests::the_event_and_get_account_agree_field_for_field_on_the_same_state`,
/// `trading::tests::matched_call_publishes_one_snapshot_per_economic_event`,
/// `trading::tests::account_snapshot_events::a_crossing_fill_publishes_a_snapshot_closing_each_party_s_rows`,
/// and by the `debug_assertions` cross-check inside [`index_account_wallet_balances`], which compares
/// the walk-free producer against this one on every published snapshot — plus the one inside
/// [`index_account_scalars`], which compares this fold's `Σ pos.margin` against the stored aggregate
/// the event reads.
#[derive(Clone, Debug)]
pub struct IndexAccountView {
    /// Spot / withdrawal-layer USDC held inside the DEX. NOT part of any total below.
    pub usdc_balance: primitives::U256,
    /// The account-level margin scalars, all signed-and-unclamped where the quantity can be
    /// negative.
    pub scalars: AccountMarginScalars,
    /// One row per market in the per-user index (`umkt`), in index order — the market set
    /// [`Self::scalars`] was summed over, together with the per-market numbers it was summed FROM.
    ///
    /// These are the fold's own `MarginInfo`s, kept rather than recomputed, so they are the same
    /// state as the scalars beside them by construction — not by a second traversal happening to
    /// land on the same block. That is the point of the shape: a backend assembling a Binance-style
    /// `/account` from `getAccount` + N × `getPositionRisk` was reading `N + 1` states, and
    /// `totalWalletBalance == totalCrossWalletBalance + Σ isolatedWallet` could then fail on a
    /// healthy account with no way to tell a race from a bug.
    ///
    /// SUPERSEDES the `market_ids` field this struct used to carry (and the `uint64[] marketIds`
    /// return it fed): each row names its own market, so the id list is a projection of this one.
    pub positions: Vec<AccountPositionRow>,
}

/// Fold [`account_margin_scalars`] over the user's whole market index — the account-level scalar
/// half of [`IndexAccountView`], and **the producer of the `getAccount` payload.**
///
/// Pure read: every loader it reaches is a `_ref`/cache-fill reader, so it enters no key into the
/// block delta and cannot move the block commitment. It is therefore safe to call from a WRITE
/// path — it observes state, it does not touch it. (Nothing on a write path calls it any more: the
/// account snapshot took [`index_account_wallet_balances`] when its payload narrowed to the three
/// balances. In debug builds that function calls back into this one purely to cross-check them.)
///
/// Cost: one index load plus, per member market, `{market, position}` — **exactly 2 loads, with no
/// shape-dependent worst case.** It was up to 4 (`+ MarketHot + sell list`) while `Ask` was re-folded
/// from the sell list at a read-time `T`; both of those disappeared with the R12 freeze, since both
/// aggregates now sit in the position blob. Bounded by `MAX_USER_MARKETS` (16) ⇒ ≤ 33 `_ref` loads,
/// flat.
///
/// That walk is why this is the right home for the stored-aggregate cross-check below: `getAccount`
/// is loading every position blob regardless, so re-deriving `Σ pos.margin` from it costs nothing,
/// and it is the only independent ground truth for the field the event is read from.
///
/// Its live caller passes `override_market: None` — `getAccount` folds the SETTLED store. See
/// [`fold_account_margin`] for what the override means and why it is kept.
///
/// `rows` is that same fold's row sink, threaded through unchanged. `getAccount` passes `Some`, and
/// that is the whole of how `positions[]` is produced: the rows and the scalars leave this ONE walk
/// together, so they are necessarily the same state.
pub fn index_account_scalars<H: PerpHost>(
    context: &mut H,
    user: Address,
    who: &str,
    override_market: Option<(u64, &crate::types::PerpPosition)>,
    rows: Option<&mut Vec<AccountPositionRow>>,
) -> Result<AccountMarginScalars, PerpError> {
    // The index is the support of every sum: a market the user has left contributes
    // `N = Bid = Ask = 0`. Held as an owned `Arc` so it can be iterated while `context` is borrowed
    // mutably by the walk.
    let market_ids = storage::load_user_markets_ref(context, user)?;
    let scalars = account_margin_scalars(
        context,
        user,
        market_ids.iter().copied(),
        MarketSetSource::UserIndex,
        who,
        override_market,
        rows,
    )?;

    // The roll-up's `Σ ooIM` and the LEAN admission gate's must be the SAME number over the same
    // market set. They share `position_open_order_margin` per market but fold in two places: this
    // wide fold, and `total_open_order_initial_margin`, which the taker gates / `finalize_compute`
    // still use because they want only `available` and would otherwise pay for five accumulators
    // they discard. `rest_in_book`'s placement gate is one of those lean callers,
    // so this is the check that keeps the number IT enforces equal to the number `getAccount` and
    // `AccountBalanceChanged` report. Pinned on EVERY produced snapshot rather than trusted.
    // Compiled out in release, so the second walk costs production nothing.
    #[cfg(debug_assertions)]
    {
        let gate = derived_available_balance_with(context, user, None, override_market)?;
        debug_assert_eq!(
            gate, scalars.available_balance,
            "{who}: availableBalance must equal the admission gate's own basis"
        );
        // And every cross quantity, not just `A`: the lean fold (the gates, and the liquidation
        // sweep from P3) and this wide one must be the same numbers over the same index.
        let lean = cross_fold_checked(context, user, None, override_market, None)?;
        debug_assert_eq!(lean, scalars.cross, "{who}: the lean and the wide cross folds disagree");
    }

    // ── The stored `Σ pos.margin` against a FRESH WALK of the user's positions ────────────────
    //
    // `AccountBalanceChanged` publishes `totalWalletBalance` off the STORED
    // `UserAccount::total_position_margin` (one account load, no walk). A stored aggregate can drift
    // where the derived one it replaced could not, so this is where it is checked: `scalars` above came
    // from the wide fold, which sums `info.position_margin` — i.e. `pos.margin` read back from each
    // position blob — so `total_wallet_balance − total_cross_wallet_balance` IS the independent walk,
    // and it must equal the field `storage::save_position` maintains.
    //
    // This is the natural home for the guard: `getAccount` walks anyway, so the check is free here,
    // and `index_account_wallet_balances` calls into this function on every published snapshot, which
    // puts the guard on the write path too. Any `pos.margin` write that ever skips the maintenance in
    // `save_position` therefore blows up in the test suite instead of silently mis-reporting a balance.
    //
    // Skipped when an override is in play: `override_market` deliberately substitutes a HYPOTHETICAL
    // position for one market, so the fold is *supposed* to disagree with what is stored. (No live
    // caller passes `Some`; see `fold_account_margin`.) The walk is over the INDEX while the stored
    // field is over ALL markets — equal because a market can only leave the index while its position
    // is flat, and a flat position holds no margin (asserted at every `save_position`).
    #[cfg(debug_assertions)]
    if override_market.is_none() {
        let account = storage::load_account_ref(context, user)?;
        let (stored, stored_count) = (account.total_position_margin, account.open_position_count);
        debug_assert_eq!(
            stored,
            scalars.total_wallet_balance - scalars.total_cross_wallet_balance,
            "{who}: stored total_position_margin for {user} diverged from Σ pos.margin walked over \
             the per-user market index — a pos.margin write bypassed save_position's maintenance"
        );
        // `UserAccount::open_position_count` (cross P2) against the same kind of fresh walk. Over
        // the INDEX, while the stored count is over ALL markets: equal because a non-zero position
        // keeps its market in the index (`storage::sync_user_market_membership`).
        let mut walked = 0usize;
        for &market_id in market_ids.iter() {
            if storage::load_position_ref(context, user, market_id)?.amount != 0 {
                walked += 1;
            }
        }
        debug_assert_eq!(
            stored_count as usize, walked,
            "{who}: stored open_position_count for {user} diverged from the non-zero positions \
             walked over the per-user market index — an amount write bypassed save_position"
        );
        // The cross legs (`types::CrossLegs`, cross P4) against the same kind of fresh walk.
        debug_assert_cross_legs(context, user, who)?;
    }

    Ok(scalars)
}

/// `debug_assertions` only: the user's stored cross legs ([`crate::types::CrossLegs`]) against a
/// FRESH WALK of the user's positions over the per-user market index — one
/// [`crate::margin::margin_type::cross_leg_of`] per member market, in market order — panicking on
/// any
/// difference. Over the INDEX while the list is over ALL markets: equal because every entry is a
/// non-zero position, which keeps its market in the index.
///
/// With the gate OFF (only a test can turn it off) nothing is CROSSED in force and every reader
/// ignores the list ([`cross_health`]), so there is nothing to hold it to: legs a test wrote before
/// turning the gate off are left as they were, and the check passes.
///
/// Run on every `getAccount` and every published snapshot ([`index_account_scalars`]) and inside
/// every [`cross_health`] (whose numbers rest on it), so a write that reached a position without
/// `storage::save_position`'s maintenance panics in the test suite instead of mis-pricing an
/// account's health in production.
#[cfg(debug_assertions)]
pub(crate) fn debug_assert_cross_legs<H: PerpHost>(
    context: &mut H,
    user: Address,
    who: &str,
) -> Result<(), PerpError> {
    if !crate::margin::margin_type::cross_margin_enabled() {
        return Ok(());
    }
    let markets = storage::load_user_markets_ref(context, user)?;
    let mut walked = Vec::new();
    for &k in markets.iter() {
        let pos = storage::load_position_ref(context, user, k)?;
        walked.extend(crate::margin::margin_type::cross_leg_of(k, &pos));
    }
    walked.sort_by_key(|l| l.market_id);
    let stored = storage::load_cross_legs_ref(context, user)?;
    debug_assert_eq!(
        stored.0, walked,
        "{who}: stored cross_legs for {user} diverged from the CROSSED non-zero positions walked \
         over the per-user market index — a position write bypassed save_position's maintenance"
    );
    Ok(())
}

/// The three balances the `AccountBalanceChanged` snapshot publishes — Binance's `B[]` leg, and the
/// whole of it.
///
/// Deliberately NOT a projection of [`AccountMarginScalars`]: see
/// [`index_account_wallet_balances`] for why the narrow payload gets its own, walk-free producer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountWalletBalances {
    /// Spot / withdrawal-layer USDC held inside the DEX. Our extension; not a Binance stream field.
    pub usdc_balance: primitives::U256,
    /// Binance `wb` — GROSS perp wallet = `total_cross_wallet_balance + Σ pos.margin`. `i128`, and
    /// formed TOTALLY (see [`total_wallet_balance`]): the header can never fail to build.
    pub total_wallet_balance: i128,
    /// Binance `cw` — the stored `perp_wallet_balance`, verbatim, signed and unclamped.
    pub total_cross_wallet_balance: i128,
}

/// [`AccountWalletBalances`] built from an IN-MEMORY working copy instead of the settled store.
///
/// Three emit points need this shape, and they all need it for the same reason: they publish the
/// account header for a state the store does not hold yet, because the position/account writes that
/// would make it true come later (or, on the match path, at the flush).
///
/// * `trading::settlement::UserWork::wallet_balances` — a maker mid-sweep;
/// * `funding::compute_funding_settlement` — funding moves an isolated `pos.margin` (or a cross
///   position's wallet, on the caller's account copy) in memory only;
/// * `risk::adl::run_adl`'s LOSER leg — its position/account are written once after the
///   fill loop.
///
/// The awkward term is `Σ pos.margin`. It is [`crate::types::UserAccount::total_position_margin`],
/// owned exclusively by `storage::save_position` and deliberately CLOBBERED from the store by
/// `storage::save_account`, so the field on an owned copy is not a value anything may read. What the
/// callers hold instead is `other_market_position_margin` — the stored aggregate MINUS this market's
/// stored `pos.margin`, captured in the one breath where both are in hand and both are still
/// pre-mutation. That difference is invariant for as long as only this market's position moves, so
/// `base + live pos.margin` is the Σ the eventual `save_position` will store.
///
/// Its convergence on the settled store is not argued but checked: `MatchRegistry::flush` compares
/// this formula's output against `index_account_wallet_balances` for every flushed user in
/// `debug_assertions` builds.
///
/// TOTAL: no `Result`. Every one of its callers publishes from a path that has already written
/// (a maker mid-match, a funding settle, an ADL loser), so a header that could fail would be an
/// `Err` after writes — on the liquidation sweep, a skipped and quarantined candidate (T4; a node
/// panic before it).
pub(crate) fn wallet_balances_from_parts(
    account: &crate::types::UserAccount,
    other_market_position_margin: i128,
    position_margin: i64,
) -> AccountWalletBalances {
    let total_cross_wallet_balance = account.perp_wallet_balance;
    AccountWalletBalances {
        usdc_balance: account.usdc_balance.clone().into(),
        total_wallet_balance: total_wallet_balance(
            total_cross_wallet_balance,
            other_market_position_margin,
            position_margin,
        ),
        total_cross_wallet_balance,
    }
}

/// The ARITHMETIC of [`wallet_balances_from_parts`] — `wb = cw + (Σ_other + this market's margin)`
/// — on the three numbers alone, with no account to clone.
///
/// TOTAL, in `i128`: `cw` and `Σ_other` are the `i128` stored aggregates (`|Σ| < 2^68`; `cw` moves
/// by at most ~`2^64` per operation) and the margin is an `i64`, so the sum cannot overflow. It
/// used to be checked in `i64`, and that `Err` — reachable on devnet once `cw + Σ` passed
/// `i64::MAX` — could fire after writes: the maker trial and the funding / ADL header pre-checks
/// existed only to keep it from doing so, and are gone with it.
pub(crate) fn total_wallet_balance(
    cross_wallet: i128,
    other_market_position_margin: i128,
    position_margin: i64,
) -> i128 {
    cross_wallet + other_market_position_margin + i128::from(position_margin)
}

/// **The single producer of the `AccountBalanceChanged` payload.** ONE account load and an
/// addition — **no index load, no position loads, no walk at all.**
///
/// # Why this is not `index_account_scalars` with fields thrown away
///
/// The event carries three balances, and all three are STORED SCALARS on the one account blob:
/// `usdcBalance` and `cw` (`perp_wallet_balance`) directly, and `wb − cw = Σ pos.margin` as the
/// incrementally maintained [`crate::types::UserAccount::total_position_margin`] (kept up to date by
/// `storage::save_position`, from a delta it computes out of a position read it was already paying
/// for). So the emit path needs neither the per-user market index, nor any position blob, nor the
/// `Market` (no mark, no `base/price_decimals`, no tier table), nor any of the arithmetic the wide
/// fold exists for:
///
/// ```text
///                        wide fold (getAccount)        this producer (the event)
///   loads                1 index + 2/market            1 account, flat
///   maintenance tier     ≤8-band walk                  —
///   unrealized PnL       calc_value_i64 + add          —
///   ooIM                 open_order_margin (2 divs)    —
/// ```
///
/// At `MAX_USER_MARKETS` = 16 that is **1** `_ref` load against ≤ 33, with the per-market arithmetic
/// gone entirely. It was ≤ 18 while `Σ pos.margin` was walked off the index. Projecting the wide fold
/// down would have preserved the payload and thrown all of that away.
///
/// It also has strictly FEWER ways to fail than the wide fold, which matters because it runs on a
/// WRITE path: the wide fold's narrowing guards (on its unrealized-profit and margin sums), the
/// per-market `compute_margin_info` rejects and the
/// "user market index holds unknown market" invariant are all gone from here (`getAccount` still
/// checks every one of them). The sum itself is `i128` and TOTAL (the event field is `int128`), so
/// the only `Err` left is the storage layer's own account load.
///
/// # The one thing the stored aggregate costs: it can DRIFT
///
/// A walked Σ cannot be wrong; a stored one can be stale if a `pos.margin` write ever skips its
/// maintenance. Two things contain that. (1) There is exactly ONE maintenance point, because
/// `storage::save_position` is the single door for every `pos.margin` write. (2)
/// [`index_account_scalars`] re-walks the user's positions in `debug_assertions` builds and compares
/// the walk against the stored field — and the cross-check just below calls into it on every
/// published snapshot, so the guard runs on this path too, not only where a test happens to call
/// `getAccount`.
///
/// Pure read: the one loader is a `_ref`/cache-fill reader, so it enters no key into the block delta
/// and cannot move the block commitment.
pub fn index_account_wallet_balances<H: PerpHost>(
    context: &mut H,
    user: Address,
    who: &str,
) -> Result<AccountWalletBalances, PerpError> {
    let (usdc_balance, total_cross_wallet_balance, total_position_margin) = {
        let a = storage::load_account_ref(context, user)?;
        // ONE account load for all three. The wide path pays an index load plus two per market on top
        // of it.
        let usdc: primitives::U256 = a.usdc_balance.clone().into();
        (usdc, a.perp_wallet_balance, a.total_position_margin)
    };
    // `i128` + `i128`, total: see `total_wallet_balance`.
    let total_wallet_balance = total_cross_wallet_balance + total_position_margin;
    // `who` now labels only the `debug_assertions` cross-check below (the sum has no error to
    // label any more); a release build reads it nowhere else.
    let _ = who;

    // The event and `getAccount` must report the SAME number for every field they share, and this is
    // where the stored aggregate and the wide fold's WALK could drift (that is now the substance of
    // this check: the event reads `UserAccount::total_position_margin`, `getAccount` sums
    // `pos.margin` over the index — see the cross-check inside `index_account_scalars`, which
    // compares the two directly). Compiled out in release, so the lean path costs production nothing;
    // in debug it runs on EVERY published snapshot rather than only where a test happens to call
    // `getAccount`.
    //
    // A `Reject` guard, not `unwrap`: the wide fold has narrowing guards (on its unrealized-profit
    // and margin sums; its wallet fields are `i128` like these) and per-market rejects this one does
    // not need, and a state that trips them is exactly a state in which `getAccount` itself
    // reverts — there is then no published number to disagree with. A `Fatal` (a storage-layer
    // failure, T4 P0) is RE-RAISED, never swallowed: `Fatal` is caught nowhere, and swallowing one
    // here would let a debug build carry on past a read the node could not make.
    //
    // The event reports the LEDGER — the stored wallet — while `getAccount`'s cross wallet also
    // carries the funding cross positions have accrued and not settled (cross P2: `cWB = W + Σ_C
    // PF`). So the comparison is against the wide fold's stored wallet and its `Σ isolatedWallet`
    // leg (`totalWalletBalance − totalCrossWalletBalance`); for an account with no cross position
    // the two pairs are the published fields themselves.
    #[cfg(debug_assertions)]
    match index_account_scalars(context, user, who, None, None) {
        Ok(wide) => {
            let silos = wide.total_wallet_balance - wide.total_cross_wallet_balance;
            debug_assert_eq!(
                (total_wallet_balance, total_cross_wallet_balance),
                (wide.perp_wallet_balance + silos, wide.perp_wallet_balance),
                "{who}: the lean snapshot fold and the wide getAccount fold disagree for {user}"
            );
        }
        Err(e @ PerpError::Fatal(_)) => return Err(e),
        Err(_) => {}
    }

    Ok(AccountWalletBalances {
        usdc_balance,
        total_wallet_balance,
        total_cross_wallet_balance,
    })
}

/// [`index_account_scalars`] paired with the spot USDC balance and the fold's per-market rows — the
/// complete published account view, as `getAccount` returns it.
///
/// **ONE walk.** The rows are captured by that same [`index_account_scalars`] call, not gathered by
/// a second pass, so this function adds no load over the scalars alone. (It also no longer loads the
/// user market index for itself: the id list it used to echo is now carried by the rows, one id per
/// row, so that read went away with the field.)
pub fn index_account_view<H: PerpHost>(
    context: &mut H,
    user: Address,
    who: &str,
) -> Result<IndexAccountView, PerpError> {
    // `MAX_USER_MARKETS` is the hard bound on the index, so this allocates exactly once.
    let mut positions = Vec::with_capacity(crate::types::MAX_USER_MARKETS);
    let scalars = index_account_scalars(context, user, who, None, Some(&mut positions))?;
    let usdc_balance: primitives::U256 = storage::load_account_ref(context, user)?
        .usdc_balance
        .clone()
        .into();

    Ok(IndexAccountView {
        usdc_balance,
        scalars,
        positions,
    })
}

/// Re-label a per-market reject so the caller can tell WHICH id in the market set failed
/// (`compute_margin_info` only knows it is "marginInfo: unknown market"). Fatals and the
/// shell-level variants propagate verbatim — they are not business rejects and must not be
/// reshaped into one.
fn relabel_market(e: PerpError, who: &str, market_id: u64) -> PerpError {
    match e {
        PerpError::Reject(m) => relabel_reject(m, format_args!("{who}: market {market_id}")),
        other => other,
    }
}

#[cfg(test)]
mod tests;
