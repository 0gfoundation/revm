//! Pure financial math functions.
//!
//! Prices use each market's configured fixed-point `price_decimals`.
//! Quote amounts use 6-decimal fixed-point (`QUOTE_DECIMALS = 6`).

use crate::{
    error::{perp_err, perp_invariant_err, perp_overflow, PerpError},
    types::{MarginTier, MarginTiers, Market, OrderEntry, MMR_PPM_ONE},
};

pub const QUOTE_DECIMALS: u32 = 6;
/// Fixed-point base for funding rates: 1_000_000 = 100%.  Minimum granularity: 0.0001%.
pub const FUNDING_RATE_ONE: i64 = 1_000_000;
pub const MAX_FUNDING_RATE: i64 = 7_500; // +0.75%
pub const MIN_FUNDING_RATE: i64 = -7_500; // -0.75%
pub const CLAMP_UPPER_BOUND: i64 = 500; // +0.05%  (inner clamp for I−P)
pub const CLAMP_LOWER_BOUND: i64 = -500; // -0.05%
/// The largest premium-index SAMPLE the funding accumulator takes (T2): `2^70` [`FUNDING_RATE_ONE`]
/// units. A larger sample is taken AT the cap (`perp_engine::risk::index_price`). It is
/// RATE-PRESERVING — the funding rate is exactly what the uncapped samples would give:
///
/// - every accumulator slot is a distinct integer second inside one epoch, which spans at most one
///   `fundingInterval ≤ MAX_MARKET_INTERVAL_SECS = 31_536_000` s (a const-assert beside that bound
///   in `perp_engine::risk::market` pins it; an `updateMarket` resize keeps every slot within one
///   year of the epoch's start too — `types::oracle::PremiumIndexAccumulator::fill_slots_until`);
///   so an epoch has at most `31_536_001` slots and the total weight
///   `Σk ≤ W = 497_259_695_304_001`;
/// - every sample is `> −10^6`, because the mark is `≥ 1` (`PI = (mark − index) · 10^6 / index`);
/// - so ONE capped sample, even at weight 1, keeps the average at least
///   `2^70 / W − 10^6 = 1_374_195 > 8_000`, where [`calc_funding_rate`] returns `+7_500` whatever
///   the exact value is (`|interestRate| ≤ 500`, `perp_engine::risk::market`), as it would for
///   the uncapped, larger average;
/// - and the accumulator's sum stays far inside `i128`: `|Σ k · PI_k| ≤ 2^70 · W < 2^119`.
///
/// The published `avgPremiumIndex` (`FundingRateComputed`, `getAveragePremiumIndex`) is the average
/// of the CAPPED samples. A sample above `2^70` needs a mark about `1.18 · 10^15` times the index,
/// so on any real market the cap never binds; it exists so the oracle tick cannot refuse on the
/// premium index (it used to revert past `i64`, "index price update: premium index").
/// `types::oracle::premium_fill_tests::the_pi_cap_proof_at_its_extreme` pins the bound.
pub const PI_CAP: i128 = 1 << 70;
/// Trading-fee rate denominator: rates are in PARTS PER MILLION, 1 ppm = 1 / 1_000_000 = 0.0001%.
///
/// ppm rather than basis points because a maker REBATE is sub-basis-point at every venue that
/// pays one (Binance −0.5…−0.8 bp, Hyperliquid −0.1…−0.3 bp, dYdX −1.1 bp = −110 ppm): an integer
/// bps rate cannot express any of them, and every published schedule sits on the 0.0001% grid.
/// It is also the unit of [`FUNDING_RATE_ONE`]. A positive rate in ppm is EXACTLY the old bps rate
/// × 100 — `floor(n·100r / 1e6) == floor(n·r / 1e4)` — so rescaling a schedule changes no fee.
///
/// Trading fees only: the liquidation clearance fee stays in basis points
/// (`Market::liquidation_fee_rate_bps`).
pub const FEE_PPM_DENOMINATOR: u64 = 1_000_000;

/// Hard ceiling accepted by `setUserFeeRates` for either fee rate: 100_000 ppm = 10% of notional.
///
/// Defence in depth, NOT the binding rule. The trading fee is charged out of the margin the fill
/// funds (the whole fee, capped at its margin — v44's split, kept by makers and every fill but
/// one; since v45 an ISOLATED-only taker's flip with wallet headroom pays only its opening leg's
/// pro-rata share from it, `perp_engine::trading::settlement::split_fee`), so for a max-leverage
/// open to survive the K9 maintenance check the rate must satisfy `f ≤ 1/(2·L_max)` — the tier's
/// maintenance rate, `1/6 ≈ 166_666 ppm` at the default `L_max = 3`. K9 enforces exactly that at
/// FILL time, per market and per position size (the tier table can lower `L_max`, raising the
/// real bound). This static cap only removes the absurd end of the range: the bound before it was
/// the denominator itself, i.e. a 100%-of-notional fee.
///
/// Since v45 it is also the rate the taker's flip reserve prices every resting order's remaining
/// fee at (`perp_engine::trading::settlement::taker_reserve`): no snapshotted maker rate exceeds
/// it, so the reserve bounds what those fees can draw.
pub const MAX_FEE_PPM: u64 = 100_000;

/// Hard ceiling accepted by `setMarketFeeRates` for either of a MARKET's default rates: 5_000 ppm
/// = 0.5% of notional (freeze-round spec Q3), ten times Binance's regular-user taker rate.
///
/// Tighter than [`MAX_FEE_PPM`] on purpose: the market manager — a lower-trust role than the
/// admin — may set these, and a new taker rate applies from the very next match, so the bound is
/// what someone else's close or market order in the same block can be made to pay. A market's
/// maker rate is never negative (the setter takes a `uint64`): a rebate is only ever an account's
/// own rate (`setUserFeeRates`, bounded by `R`). The K9 check at fill time still applies.
pub const MAX_MARKET_FEE_PPM: u64 = 5_000;

/// The minimum order notional `addMarket` stores for every new market, in quote units
/// (`QUOTE_DECIMALS` = 6): 10_000_000 = 10 USDC (v44 V4, owner decision 2026-12-13 「最小金额10usdc
/// 可以」; `docs/perpdex-v44-spec.md` Q25). Written into the market as the value in force, NOT
/// resolved from a stored 0 at read time, so `getMarketMinNotional` always returns the minimum that
/// actually applies. Retuned per market with `setMarketMinNotional`; `0` there means no minimum.
pub const DEFAULT_MIN_NOTIONAL: u64 = 10_000_000;

/// The largest minimum order notional `setMarketMinNotional` accepts: 100_000_000_000 quote units
/// = 100_000 USDC (v44 spec Q26). A typo guard only — e.g. a value entered in 18 decimals. A high
/// minimum blocks nothing but new opening orders, which the market manager can already do with
/// `setMarketStatus(REDUCE_ONLY)`.
pub const MAX_MIN_NOTIONAL: u64 = 100_000_000_000;

/// Hard ceiling on the admin-set maker-rebate bound `R` (`setMaxMakerRebate`): 10_000 ppm = 1%
/// of notional. The largest rebate any venue in the survey pays is dYdX's 110 ppm, so this only
/// removes the absurd end of the range.
///
/// Neither `R` nor this ceiling is what keeps the protocol solvent: each fill's rebate is capped
/// at that fill's share of the taker fee, so a fill's net fee is never negative whatever the rates
/// are. `R` only bounds which maker rates `setUserFeeRates` accepts.
pub const MAX_MAKER_REBATE_CEILING_PPM: u64 = 10_000;

/// Default price-band half-width (basis points) used when a market's
/// `price_band_bps` is left at `0`. 1_000 bps = ±10%.
pub const DEFAULT_PRICE_BAND_BPS: u32 = 1_000;

/// The narrowest non-zero `priceBandBps` that `addMarket` / `updateMarket` accept: 100 bps = ±1%
/// (v44 V2a, `docs/perpdex-v44-spec.md` Q6). A typo guard: a band of `1` (meant as 1%) would
/// expire the touch on every tick, misfire the PostOnly and too-good-best gates and send isolated
/// liquidation closes straight to ADL. 100 still allows a Binance-style ±3%.
pub const MIN_PRICE_BAND_BPS: u32 = 100;

/// The widest `priceBandBps` that `addMarket` / `updateMarket` accept: 5_000 bps = ±50% (owner
/// decision 2026-12-13, v44 spec Q6). Both band edges then always exist — the lower one is
/// `⌊mark/2⌋`, the upper one `⌊mark × 1.5⌋` (held at `maxPrice`) — so no setting can remove the
/// lower edge the way the `>= 10_000` form of [`mark_band_bounds`] does. Wider values, that form
/// included, stay computable (Q8) but are reachable only from a `Market` struct literal (benches
/// and tests), never through the ABI.
pub const MAX_PRICE_BAND_BPS: u32 = 5_000;

/// The largest `base_decimals + price_decimals` a market may have: `addMarket` refuses more
/// (perp-engine `risk::market`), on top of its `<= 18` on each field. Owner decision 2026-11-20,
/// replacing the 32 of the same day (the old funding denominator's `i128` edge) after an
/// independent review reproduced, on an accepted sum-26 market, a funding settlement stuck after
/// one epoch, a write-then-revert leak (under commit-only, before the undo backstop) and the
/// liquidation sweep's panic.
///
/// Five functions here scale a product by `10^sum`. At a sum of 18 each product fits its integer
/// for EVERY value of the operands it is built from, or overflows only where the function's own
/// narrowing refuses the result anyway — no `10^sum` scale is ever the FIRST thing to fail. Per
/// path: the scaled product, its widest value at 18 against its limit, and the first sum that
/// breaks it (each pinned by the compile-time block below):
///
/// * [`calc_bankruptcy_price`]: `−(vQuote + margin) · 10^sum` — two `i64`s, at most
///   `2^64 · 10^sum` = `1.84·10^37` against `i128::MAX ≈ 1.70·10^38` (×9.2). Breaks at **19**.
/// * [`calc_entry_price`]: `−vQuote · 10^sum`, at most `2^63 · 10^sum` = `9.22·10^36` (×18.4).
///   Breaks at 20.
/// * [`calc_value_i64`] (mark valuation, uPnL, maintenance): `price · |qty| · 10^6`. Past `i128`
///   means `|value| > i128::MAX / 10^sum = 1.70·10^20`, past `i64::MAX ≈ 9.22·10^18` anyway
///   (×18.4). Breaks at 20.
/// * [`calc_value`] (fills, `addMarket`'s order-value check, the Q7 bound): `price · qty · 10^6`.
///   Past `u128` means `value > u128::MAX / 10^sum = 3.40·10^20`, past `u64::MAX ≈ 1.84·10^19`
///   anyway (×18.4). Breaks at 20.
/// * [`calc_funding_payment`] (its `10^6` pair cancelled): `amount · Δindex`. Past `i128` means
///   `|payment| > i128::MAX / 10^sum = 1.70·10^20`, past `i64` anyway (×18.4). Breaks at 20.
/// * The denominators `10^sum`: `10^18`. Break at 39.
///
/// 18 is set by the bankruptcy row, the only product sized by TWO `i64` operands: up to 18 its
/// numerator fits every credit, so the function decides every position itself. That includes a
/// LONG whose credit is past `i64` — a funding debt on a position at the Q7 edge, reachable at any
/// sum (review 2026-11-21) — which gets `u64::MAX`, underwater at every price its value can be
/// computed at, and which ADL holds at `maxPrice`. Were the bound 19, such a credit past
/// `i128::MAX / 10^19 ≈ 1.7·10^19` would overflow the numerator FIRST: an `Err` where 18 answers —
/// on the liquidation path, the oracle sweep's panic. From 20 the entry price and both valuations
/// overflow on positions the Q7 bound ([`position_fits_market`]) admits — perp-engine computes the
/// first two in `PositionChanged` AFTER perp writes of the emitting path: the leak and the sweep
/// panic above — and the funding numerator on payments inside `i64`.
pub const MAX_MARKET_DECIMALS_SUM: u32 = 18;

// The list above, at `MAX_MARKET_DECIMALS_SUM`. Each row is the inequality that keeps its
// `10^sum` scale from being the first failure; the bankruptcy row is pinned from both sides.
const _: () = {
    let scale = match 10i128.checked_pow(MAX_MARKET_DECIMALS_SUM) {
        Some(s) => s,
        None => panic!("10^MAX_MARKET_DECIMALS_SUM must fit i128"),
    };
    // calc_bankruptcy_price: `|vQuote + margin| <= |i64::MIN + i64::MIN| = 2^64` fits at the bound,
    // and does not one decimal past it.
    let credit = 1i128 << 64;
    assert!(credit.checked_mul(scale).is_some(), "bankruptcy-price numerator at the bound");
    let one_more_fits = match scale.checked_mul(10) {
        Some(s) => credit.checked_mul(s).is_some(),
        None => false,
    };
    assert!(!one_more_fits, "the bound is the bankruptcy-price numerator's i128 edge");
    // calc_entry_price: `|vQuote| <= 2^63`.
    assert!((1i128 << 63).checked_mul(scale).is_some(), "entry-price numerator at the bound");
    // calc_value_i64 and calc_funding_payment: an i128 numerator overflow means a result of at
    // least `i128::MAX / 10^sum` in magnitude, which must be past i64 on both sides (`i64::MIN` is
    // one unit wider than `i64::MAX`).
    assert!(i128::MAX / scale > i64::MAX as i128 + 1, "an i128 numerator overflow is past i64");
    // calc_value: a u128 numerator overflow means `value > u128::MAX / 10^sum`, past u64.
    assert!(u128::MAX / (scale as u128) > u64::MAX as u128, "calc_value: overflow is past u64");
};

// ── Book-derived index (closed external session) ──────────────────────────────
//
// When the external price feed has nothing to publish — a US-equity weekend, say — the index
// is instead walked toward this market's OWN book by a continuous-time EWMA, following
// trade.xyz's closed-session oracle:
//
//     IPD   = max(best_bid − S, 0) − max(S − best_ask, 0)
//     S_t   = β·S_{t⁻} + (1−β)·(S_{t⁻} + IPD)  =  S_{t⁻} + α·IPD      where α = 1 − β
//     β     = exp(−Δt/τ)
//
// Two properties of IPD carry the design. It is ZERO while `best_bid ≤ S ≤ best_ask` — the
// oracle sits inside the spread and does not move, so moving it requires pushing an entire
// best quote past it, not nudging a mid. And when the book is crossed the two terms cancel,
// so a crossed touch contributes nothing rather than something arbitrary.

/// Fixed-point base for the EWMA weight `alpha`: `1_000_000` = 1.0.
pub const ALPHA_ONE: i128 = 1_000_000;

/// EWMA time constant in seconds (trade.xyz's closed-session oracle τ = 30 min).
///
/// Sets how fast the index tracks the book: half the gap in `τ·ln2` ≈ 21 min, 95% in
/// `τ·ln20` ≈ 90 min.
pub const EWMA_TAU_SECS: i128 = 1_800;

/// Per-update ceiling on `alpha` (9.5%).
///
/// Binds only after a FEED OUTAGE: at the 15 s oracle cadence `alpha` is ~0.83%, and the cap
/// is not reached until `Δt ≥ 171 s`. Its job is to stop a long gap from being "caught up" in
/// one jump — it bounds the per-update rate, NOT the total distance travelled over a session.
pub const ALPHA_CAP: i128 = 95_000;

/// Resolution the index accumulator carries BEYOND the market's own price units.
///
/// See [`crate::types::IndexModeState`] for why this is not optional: without it the per-tick
/// movement truncates to zero and, because the truncated value feeds the next tick, the EWMA
/// stalls permanently rather than merely rounding.
pub const INDEX_SCALE: u128 = 1_000_000;

/// Seconds over which a returning external feed is blended back in ([`index_ramp_blend`]).
pub const INDEX_RAMP_SECS: u64 = 300;

// ── Price-2 basis EWMA (markets on BASIS_MODE_EWMA only) ──────────────────────
//
// For markets whose index can come from their own book. The USD-M markets stay on the
// 30-second time-weighted window (`PriceBasisWindow::moving_average_basis`), which nothing below
// computes — except the bound: [`MAX_BASIS_BPS`] / [`bound_basis`] clamp the basis of BOTH modes
// (v44 V1, owner decision 2026-12-13).

/// Basis EWMA time constant in seconds.
///
/// Both reference designs converge here — Binance's TradFi basis MA is a 2.5-minute window and
/// trade.xyz's mark basis EWMA is τ = 150 s.
pub const BASIS_TAU_SECS: i128 = 150;

/// Ceiling on |basis| as a fraction of the index, in basis points — for BOTH basis modes: the
/// EWMA basis ([`effective_basis`]) and, since v44 (V1, owner decision 2026-12-13), the 30-second
/// WINDOW basis too. One bound, applied by [`bound_basis`]; no per-market parameter.
///
/// This clamps price2's INPUT, deliberately not the mark's output. `contract_price` stays
/// unclamped and still votes, but the median of (price1, price2, contract price) always lies
/// between price1 and price2, so with price1 within ±0.75% of the index (the funding-rate clamp)
/// and price2 within ±3%, the mark follows real trades only INSIDE ±3% of the index the push
/// publishes: a trade further away pulls the mark to the band edge price2 sets, no further. That
/// is the point — on a thin book, whoever can move the top-of-book mid can no longer drag the
/// mark further than this. Clamping the mark itself instead would compose with the fill-time band
/// and the out-of-band expiry sweep into a standing trading ceiling: every order at the true price
/// force-cancelled each block, freezing the market exactly when a gap made it most necessary.
pub const MAX_BASIS_BPS: u32 = 300;

/// EWMA weight for the basis over `dt_secs`, linearised like [`ewma_alpha`] but against
/// [`BASIS_TAU_SECS`] and saturating at 1.0 rather than at [`ALPHA_CAP`].
///
/// A long gap SHOULD snap the basis to the current observation: unlike the index, a stale basis
/// has no claim to authority — the quotes it was measured against are long gone.
#[inline]
pub fn basis_alpha(dt_secs: u64) -> i128 {
    let linear = (dt_secs as i128).saturating_mul(ALPHA_ONE) / BASIS_TAU_SECS;
    linear.clamp(0, ALPHA_ONE)
}

/// Top-of-book mid, with the same empty-side rule as [`book_impact_delta`]: `0` marks an empty
/// side, a one-sided book collapses to the side that exists, and an empty book yields `0`
/// meaning "no observation" — never a zero-valued price.
#[inline]
pub fn top_of_book_mid(best_bid: u64, best_ask: u64) -> u64 {
    match (best_bid, best_ask) {
        (0, 0) => 0,
        (0, ask) => ask,
        (bid, 0) => bid,
        (bid, ask) => ((bid as u128 + ask as u128) / 2) as u64,
    }
}

/// Advance the basis EWMA toward `mid − index`, carried at [`INDEX_SCALE`] resolution so a
/// sub-unit step accumulates instead of truncating away.
#[inline]
pub fn step_price_basis(basis_scaled: i128, dt_secs: u64, mid: u64, index_price: u64) -> i128 {
    let target = (mid as i128 - index_price as i128).saturating_mul(INDEX_SCALE as i128);
    let alpha = basis_alpha(dt_secs);
    let delta = alpha.saturating_mul(target.saturating_sub(basis_scaled)) / ALPHA_ONE;
    basis_scaled.saturating_add(delta)
}

/// The EWMA basis price2 uses: de-scaled and bounded to ±[`MAX_BASIS_BPS`] of the index
/// ([`bound_basis`]).
///
/// De-scaling ROUNDS half away from zero rather than truncating. Integer division in Rust
/// truncates toward zero, which is not symmetric about it: an EWMA converging on −100 sits at
/// −99.9999… and would report −99, while one converging on +50 reports +50. That would bias
/// every discount basis one unit toward zero and leave premiums untouched — a systematic tilt
/// in price2, not a rounding detail. (The WINDOW basis keeps its own truncation toward zero and
/// is bounded after it, v44 Q3: rounding stays EWMA-only.)
#[inline]
pub fn effective_basis(basis_scaled: i128, index_price: u64) -> i64 {
    let scale = INDEX_SCALE as i128;
    let half = scale / 2;
    let basis = if basis_scaled >= 0 {
        (basis_scaled + half) / scale
    } else {
        (basis_scaled - half) / scale
    };
    bound_basis(basis, index_price)
}

/// The largest |basis| price2 may carry at `index_price`: `⌊index · MAX_BASIS_BPS / 10_000⌋`, in
/// price units. 0 for an index below 34 (`⌊33 · 300 / 10_000⌋ = 0`), so price2 is the index there.
/// At most `⌊u64::MAX · 3 / 100⌋`, far inside `i64`.
#[inline]
pub fn basis_bound(index_price: u64) -> u64 {
    // Exact: `u64::MAX · 300` fits `u128`, and the quotient is below `u64::MAX`.
    ((index_price as u128) * MAX_BASIS_BPS as u128 / 10_000) as u64
}

/// Clamps a price2 basis to ±[`basis_bound`]`(index_price)` — the one bound both basis modes
/// share (v44 V1, Q1). `index_price` is the index the push PUBLISHES (v44 Q2): the ramp-blended
/// external value, or the book-derived one, as handed to the mark computation — not the historical
/// checkpoints a window average was taken against.
///
/// Idempotent, symmetric, inclusive: a basis of exactly ±bound passes unchanged, anything beyond
/// becomes ±bound. Total on every `i128` (an extreme saturates to the bound), and the result
/// always fits `i64` because the bound does.
#[inline]
pub fn bound_basis(basis: i128, index_price: u64) -> i64 {
    let bound = basis_bound(index_price) as i128;
    // `bound <= u64::MAX · 3 / 100 < i64::MAX`, so the clamped value narrows losslessly.
    basis.clamp(-bound, bound) as i64
}

/// EWMA weight for a gap of `dt_secs`: `1 − exp(−Δt/τ)`, linearised and capped.
///
/// `1 − e^(−x) ≈ x` for small `x`. At the 15 s cadence that is `8_333` against a true
/// `8_299` — 0.41% relative, and deterministic, which a floating-point `exp` would NOT be:
/// the index is consensus state, so every node must produce the same bits.
#[inline]
pub fn ewma_alpha(dt_secs: u64) -> i128 {
    let linear = (dt_secs as i128).saturating_mul(ALPHA_ONE) / EWMA_TAU_SECS;
    linear.clamp(0, ALPHA_CAP)
}

/// trade.xyz's impact-price difference, in the market's price units.
///
/// `best_bid`/`best_ask` of `0` mean that side of the book is EMPTY (a resting order can never
/// be priced 0), which must be special-cased or the `max(S − 0, 0)` term would read an empty
/// ask side as an infinitely low offer and drag the index to the floor. A one-sided book
/// collapses to that side's quote — the only price anyone is showing — and a book with no
/// quotes at all yields `0`, leaving the index exactly where it was.
#[inline]
pub fn book_impact_delta(best_bid: u64, best_ask: u64, index_price: u64) -> i128 {
    let (bid, ask) = match (best_bid, best_ask) {
        (0, 0) => return 0,
        (0, ask) => (ask, ask),
        (bid, 0) => (bid, bid),
        (bid, ask) => (bid, ask),
    };
    let s = index_price as i128;
    let above = (bid as i128 - s).max(0);
    let below = (s - ask as i128).max(0);
    above - below
}

/// One EWMA step on the scaled accumulator, clamped into `[1, max_price]` price units.
///
/// `alpha` is `ALPHA_ONE`-based and the accumulator is `INDEX_SCALE`-based, so the two bases
/// cancel and the arithmetic below folds to `index_scaled + alpha * ipd`. It is written out in
/// full anyway: the cancellation is an accident of the two constants being equal, and a future
/// change to either would otherwise silently rescale the oracle.
///
/// All of it runs in `i128` — `ipd` is SIGNED (a falling book gives a negative step, which
/// would wrap a `u128` straight to its ceiling), and `[profile.release]` sets no
/// `overflow-checks`, so a wrap here would be silent.
#[inline]
pub fn ewma_index_step(index_scaled: u128, alpha: i128, ipd: i128, max_price: u64) -> u128 {
    let delta = alpha
        .saturating_mul(ipd)
        .saturating_mul(INDEX_SCALE as i128)
        / ALPHA_ONE;
    let next = (index_scaled as i128).saturating_add(delta);
    let floor = INDEX_SCALE as i128;
    let ceiling = (max_price as i128).saturating_mul(INDEX_SCALE as i128);
    next.clamp(floor, ceiling.max(floor)) as u128
}

/// The index price a scaled accumulator exposes: truncate ONCE, at the boundary.
#[inline]
pub fn index_from_scaled(index_scaled: u128) -> u64 {
    (index_scaled / INDEX_SCALE).min(u64::MAX as u128) as u64
}

/// Scaled accumulator for an index price arriving from outside.
#[inline]
pub fn scaled_from_index(index_price: u64) -> u128 {
    (index_price as u128).saturating_mul(INDEX_SCALE)
}

/// Linear handover blend from the book-derived index back to the external feed.
///
/// `elapsed >= window` (or a zero window) yields `to` exactly, so the ramp always LANDS on the
/// external price rather than approaching it asymptotically.
#[inline]
pub fn index_ramp_blend(from: u64, to: u64, elapsed: u64, window: u64) -> u64 {
    if window == 0 || elapsed >= window {
        return to;
    }
    let from_i = from as i128;
    let delta = (to as i128 - from_i).saturating_mul(elapsed as i128) / window as i128;
    from_i.saturating_add(delta).max(0) as u64
}

/// Resolve a market's stored `price_band_bps` to the effective value:
/// `0` maps to [`DEFAULT_PRICE_BAND_BPS`], any other value is used verbatim. Through the ABI a
/// stored value is `0` or within `[MIN_PRICE_BAND_BPS, MAX_PRICE_BAND_BPS]` (v44 V2a); a
/// larger one (e.g. `>= 10_000`, which effectively disables the band's lower edge) is reachable
/// only from a `Market` struct literal in benches and tests.
#[inline]
pub fn effective_price_band_bps(price_band_bps: u32) -> u32 {
    if price_band_bps == 0 {
        DEFAULT_PRICE_BAND_BPS
    } else {
        price_band_bps
    }
}

/// Inclusive price-band bounds `(upper, lower)` around `mark`, in the u128 price space.
/// A price `P` is IN band iff `lower <= P <= upper`. The band is enforced at FILL time
/// (in the matching loop), not at placement: a resting order may sit anywhere in the
/// book, but a taker/liquidation fill never executes farther than ±band from the CURRENT
/// mark — which is immune to post-placement mark drift and lets harmless deep passive
/// orders rest. `mark == 0` (unset) returns `(u128::MAX, 0)` = no band. `bps >= 10_000`
/// widens the lower bound to `0` (matching [`effective_price_band_bps`] "disabled") — a branch
/// only a struct-literal `Market` can reach: the ABI accepts at most [`MAX_PRICE_BAND_BPS`]
/// (5_000), where both edges exist for every mark of at least 2 raw units.
#[inline]
pub fn mark_band_bounds(mark: u64, price_band_bps: u32) -> (u128, u128) {
    if mark == 0 {
        return (u128::MAX, 0);
    }
    let bps = effective_price_band_bps(price_band_bps) as u128;
    let m = mark as u128;
    let upper = m.saturating_mul(10_000 + bps) / 10_000;
    let lower = if bps >= 10_000 {
        0
    } else {
        m * (10_000 - bps) / 10_000
    };
    (upper, lower)
}

/// `market`'s fill-time band — [`mark_band_bounds`] around its stored mark — with the upper edge
/// held at `maxPrice`: no BOOK fill executes above the market's maximum price, whatever the band.
///
/// Every engine site that bounds a trade by the band goes through this one: the match walk and the
/// FOK pre-check, the out-of-band GC, the resting "too good best" gate and the cross episode's
/// IOC/ADL price clamp. In normal operation the cap changes nothing — placement refuses a price
/// above `maxPrice` and the mark is clamped to it on every oracle update. It bites after an
/// `updateMarket` LOWERS `maxPrice` under orders already resting above it: those can no longer
/// fill there (a stranded best bid is expired by the band GC like any bid above the band), so
/// every book fill — and every cross-episode ADL fill at the account's bankruptcy price, whose
/// price that clamp bounds — stays at or below `maxPrice`.
///
/// An ISOLATED ADL fill does not go through this band. It executes at the mark or at the loser's
/// bankruptcy price (`risk::adl::isolated_adl_price`), and since the owner decision of 2026-11-19
/// (D2; second-round review band-iso-adl-4) that price is held at `maxPrice` alone —
/// `min(price, maxPrice)`, no band clamp. A long opened above a lowered `maxPrice`, or one whose
/// funding debt lifted its bankruptcy price past an entry near it, is ADL'd AT `maxPrice`: the
/// winner pays `maxPrice`, and the gap up to the loser's own price is the loser's shortfall,
/// absorbed by the insurance fund — as a cross ADL leaves what the band's edge does not transfer.
///
/// A cross ADL at the MARK (the account still solvent, or a leg unpriced) does not go through this
/// band either, and between an `updateMarket` that lowers `maxPrice` under the stored mark and the
/// next oracle update that mark sits above `maxPrice`. It is held at `maxPrice` the same way (owner
/// decision 2026-11-19, `risk::adl::run_adl`): a long loser sells there and the gap stays in its
/// cross wallet — the receivable the band's edge leaves, cleared by the insurance fund once the
/// account holds no position. So no fill of any kind, book or ADL, executes above `maxPrice`.
#[inline]
pub fn market_band_bounds(market: &Market) -> (u128, u128) {
    let (upper, lower) = mark_band_bounds(market.mark_price, market.price_band_bps);
    (upper.min(market.max_price as u128), lower)
}

/// Whether a position of `amount` is worth at most `i64::MAX` quote units at `price` — the
/// magnitude every signed valuation of it is computed in ([`calc_value_i64`], a close's summed fill
/// value, the uPnL a `PositionChanged` reports). Monotone in `price` and in `|amount|`, so a
/// position that fits at `price` fits at every lower price too.
#[inline]
pub fn position_value_fits_i64(
    price: u64,
    amount: i64,
    base_decimals: u32,
    price_decimals: u32,
) -> bool {
    calc_value(price, amount.unsigned_abs(), base_decimals, price_decimals)
        .is_ok_and(|v| v <= i64::MAX as u64)
}

/// The position-size bound of `market` (Q7): a position of `amount` fits it when it is worth at
/// most `i64::MAX` quote units at `max(maxPrice, mark_price)`.
///
/// Every OPENING fill — taker and maker — is held to it (an order whose fill would pass it still
/// rests, and is cancelled at its first touch), and `updateMarket` refuses to raise `maxPrice` past
/// an open position that would break it. Every price a position is later valued or filled at is
/// at or below that ceiling: the mark is clamped to `maxPrice` on each oracle update (the `max`
/// covers the stored mark an `updateMarket` that LOWERS `maxPrice` leaves above it until the next
/// update), and no fill — book or ADL, isolated or cross — executes above `maxPrice`
/// ([`market_band_bounds`]). So no valuation of a position's NOTIONAL — at the mark, or as the
/// summed closing value of a liquidation that takes it through the book in one pass — can leave
/// the `i64` range the sweep would otherwise halt on.
///
/// What it does NOT bound (second-round review): the position's MARGIN, so its equity — added
/// margin or a funding credit can take `notional + vQuote + margin` past `i64` (the maintenance
/// verdict sums it in `i128`, [`is_above_maintenance_margin`]); its ENTRY BASIS after a lowering —
/// a position opened at the old ceiling keeps its `vQuote`, and a later opening fill can push that
/// past `i64` (refused like a K9 maker, or the taker's revert); and funding — a payment past `i64`
/// needs more than 100% of the notional accrued unsettled. Since T2 that payment is exact
/// ([`calc_funding_payment`] is `i128`): a DEBT that takes the silo below `−(2^63 − 1)` makes the
/// position bankrupt at every price, and the liquidation settles it with the silo floored there,
/// the excess to the insurance fund; a CREDIT past `i64::MAX` caps the silo, the excess to the
/// owner's wallet (`perp_engine::risk::funding::SiloOverflow`). Where another user's call reaches
/// such a holder in passing it is passed over (a maker cancelled, an ADL winner skipped).
#[inline]
pub fn position_fits_market(market: &Market, mark_price: u64, amount: i64) -> bool {
    position_value_fits_i64(
        market.max_price.max(mark_price),
        amount,
        market.base_decimals,
        market.price_decimals,
    )
}

#[inline]
fn pow10_u128(exp: u32) -> Result<u128, PerpError> {
    10u128
        .checked_pow(exp)
        .ok_or_else(|| perp_overflow("math: decimal exponent"))
}

#[inline]
fn pow10_i128(exp: u32) -> Result<i128, PerpError> {
    10i128
        .checked_pow(exp)
        .ok_or_else(|| perp_overflow("math: decimal exponent"))
}

/// `value` as an `i64`, or the arithmetic-overflow reject naming `context` as its site
/// (`arithmetic overflow (<context>)`, [`perp_overflow`]).
#[inline]
pub fn checked_u64_to_i64(value: u64, context: &str) -> Result<i64, PerpError> {
    i64::try_from(value).map_err(|_| perp_overflow(context))
}

/// `price * quantity * 10^QUOTE_DECIMALS / (10^price_decimals * 10^base_decimals)` in quote units.
#[inline]
pub fn calc_value(
    price: u64,
    quantity: u64,
    base_decimals: u32,
    price_decimals: u32,
) -> Result<u64, PerpError> {
    let quote_scale = pow10_u128(QUOTE_DECIMALS)?;
    let numerator = (price as u128)
        .checked_mul(quantity as u128)
        .and_then(|v| v.checked_mul(quote_scale))
        .ok_or_else(|| perp_overflow("math: value numerator"))?;
    let denominator = pow10_u128(price_decimals)?
        .checked_mul(pow10_u128(base_decimals)?)
        .ok_or_else(|| perp_overflow("math: value denominator"))?;
    let value = numerator / denominator;
    u64::try_from(value).map_err(|_| perp_overflow("math: value"))
}

/// Trading fee in quote units for a NON-NEGATIVE rate in ppm, rounded down.
#[inline]
pub fn calc_trading_fee(notional: u64, fee_ppm: u64) -> Result<u64, PerpError> {
    let fee = (notional as u128)
        .checked_mul(fee_ppm as u128)
        .ok_or_else(|| perp_overflow("math: trading fee"))?
        / FEE_PPM_DENOMINATOR as u128;
    u64::try_from(fee).map_err(|_| perp_overflow("math: trading fee"))
}

/// Maker fee (quote units) for `qty` of an order resting at `price`, at the order's snapshotted
/// NON-NEGATIVE maker rate in ppm. The fill path differences two of these (the whole order before
/// and after the fill), which is what makes a partially filled order's per-fill fees sum exactly
/// to its whole-order fee.
#[inline]
pub fn calc_maker_fee_for_order_qty(
    price: u64,
    qty: u64,
    maker_fee_ppm: u64,
    market: &Market,
) -> Result<u64, PerpError> {
    let notional = calc_value(price, qty, market.base_decimals, market.price_decimals)?;
    calc_trading_fee(notional, maker_fee_ppm)
}

/// Signed version of `calc_value` for negative quantities.
#[inline]
pub fn calc_value_i64(
    price: u64,
    quantity: i64,
    base_decimals: u32,
    price_decimals: u32,
) -> Result<i64, PerpError> {
    let quote_scale = pow10_i128(QUOTE_DECIMALS)?;
    let numerator = (price as i128)
        .checked_mul(quantity as i128)
        .and_then(|v| v.checked_mul(quote_scale))
        .ok_or_else(|| perp_overflow("math: signed value numerator"))?;
    let denominator = pow10_i128(price_decimals)?
        .checked_mul(pow10_i128(base_decimals)?)
        .ok_or_else(|| perp_overflow("math: signed value denominator"))?;
    let value = numerator / denominator;
    i64::try_from(value).map_err(|_| perp_overflow("math: signed value"))
}

/// Maintenance margin required for a position of `abs_notional` quote units under a
/// market's margin-tier table.
///
/// Spec (`perpdex-docs trading/margin-tiers.md`, Binance `leverageBracket`):
/// `maintenance_margin = notional * mmr(n) - deduction(n)`,
/// `deduction(n) = deduction(n-1) + B_n * (mmr(n) - mmr(n-1))` (Binance's `cum`), where
/// `mmr(n)` is tier `n`'s explicit `maint_margin_rate_ppm / 1e6` when that column is set and
/// `1 / (2*L_n)` when it is `0` (see [`tier_slice_maintenance`]).
///
/// # Why this is the SLICE form and not the spec's subtractive recursion
///
/// **Do not "correct" this back to `notional*mmr(n) - deduction(n)`.** Over the reals the
/// two are identical; over integers they are not. Evaluating the deduction term as one
/// floored rational `⌊B·(mmr_n − mmr_{n−1})⌋` is DISCONTINUOUS at 53.1% of two-tier
/// boundaries (exhaustive scan, L₀∈2..8, L₁<L₀, B∈1..400) — e.g. `[{0,3},{50e9,2}]` yields
/// 8_333_333_334 at the boundary where the previous tier's own rule yields 8_333_333_333.
/// A +1 step in the *liquidate-a-healthy-position* direction: precisely the discontinuity
/// the deduction exists to remove, and fully deterministic, so every node would agree on
/// the wrong number and it would never surface as a consensus fault.
///
/// The slice (marginal) form below charges each fully-crossed band `(B_{k+1} − B_k)/(2·L_k)`
/// with ONE floor per slice plus one on the partial slice. It is algebraically the same sum
/// over the reals, is 0% discontinuous at boundaries (the terms are shared verbatim by both
/// sides of a boundary — see `tier_boundaries_are_continuous`), and is monotone
/// non-decreasing in notional.
///
/// The same holds with an explicit rate column: each slice is still floored once,
/// `⌊slice · ppm / 1e6⌋`, so continuity and monotonicity do not depend on where a rate came from.
///
/// `abs_notional` must already be non-negative (callers pass `notional.checked_abs()?`);
/// a negative input is clamped to 0 rather than producing a negative requirement.
/// A tier's `max_leverage` is floored at 1 so a corrupt blob cannot divide by zero.
#[inline]
pub fn maintenance_margin(tiers: &MarginTiers, abs_notional: i64) -> Result<i64, PerpError> {
    let n = (abs_notional as i128).max(0);
    let table = tiers.as_slice();
    let mut acc: i128 = 0;
    let mut lo: i128 = 0;
    let mut cur = &table[0];
    for tier in &table[1..] {
        let bound = tier.lower_bound_notional as i128;
        if n < bound {
            break;
        }
        acc += tier_slice_maintenance(cur, bound - lo);
        lo = bound;
        cur = tier;
    }
    acc += tier_slice_maintenance(cur, n - lo);
    i64::try_from(acc).map_err(|_| perp_overflow("math: maintenance margin"))
}

/// Maintenance charged on `slice` quote units of notional inside `tier`'s band, floored once.
///
/// * Column `0` (DERIVED): `⌊slice / (2·L)⌋` — byte for byte the expression every table used
///   before the column existed, `L` floored at 1 so a corrupt blob cannot divide by zero.
/// * Column `m > 0` (EXPLICIT): `⌊slice · m / 1e6⌋`, `m` capped at [`MMR_PPM_ONE`] (100%). The cap
///   is unreachable through `setMarginTiers` (it admits only `m < 1e6 / L`); it keeps a corrupt
///   blob inside the `mmr <= 1` that [`calc_liquidation_price`]'s monotonicity argument needs.
///
/// `slice <= i64::MAX` and `m <= 1e6`, so the product stays far inside `i128`.
#[inline]
fn tier_slice_maintenance(tier: &MarginTier, slice: i128) -> i128 {
    match tier.maint_margin_rate_ppm {
        0 => slice / (2 * (tier.max_leverage as i128).max(1)),
        ppm => slice * ppm.min(MMR_PPM_ONE) as i128 / MMR_PPM_ONE as i128,
    }
}

/// A tier's EFFECTIVE maintenance-margin rate as the exact fraction `num / den` of one ppm
/// (rate `= num / (den · 1e6)`): an explicit column `m` is `(m, 1)` (capped at 100% like
/// [`tier_slice_maintenance`]); a derived tier is `1 / (2L) = (500_000 / L) ppm`, i.e.
/// `(500_000, L)`, which is generally NOT a whole number of ppm (`L = 3` is 166_666.67 ppm).
/// Kept as a fraction so validation compares rates exactly instead of through a rounding.
#[inline]
fn tier_mmr_fraction(tier: &MarginTier) -> (u128, u128) {
    match tier.maint_margin_rate_ppm {
        0 => (
            (MMR_PPM_ONE / 2) as u128,
            (tier.max_leverage as u128).max(1),
        ),
        ppm => (ppm.min(MMR_PPM_ONE) as u128, 1),
    }
}

/// `true` iff `lower`'s effective maintenance rate is `<=` `upper`'s — compared EXACTLY
/// (cross-multiplied fractions), so a derived `1/(2L)` meets an explicit ppm without rounding.
/// `setMarginTiers` requires this of every adjacent pair: Binance's rates never fall as the
/// bracket grows, which is also what keeps `cum >= 0` and `MM <= notional · mmr(n)`.
#[inline]
pub fn tier_mmr_not_above(lower: &MarginTier, upper: &MarginTier) -> bool {
    let (a, b) = tier_mmr_fraction(lower);
    let (c, d) = tier_mmr_fraction(upper);
    a * d <= c * b
}

/// `true` iff the tier's effective maintenance rate is STRICTLY below its initial-margin rate
/// `1 / max_leverage` — IM > MM inside the band. Always true of a derived tier
/// (`1/(2L) < 1/L`); for an explicit column `m` it is `m · L < 1e6`. `setMarginTiers` requires
/// it of every tier: together with non-decreasing rates it gives `MM(N) <= N · mmr(n) < N / L_n`
/// for any notional in tier `n`, so a position opened within its tier's leverage starts above
/// maintenance.
#[inline]
pub fn tier_mmr_below_initial(tier: &MarginTier) -> bool {
    let (num, den) = tier_mmr_fraction(tier);
    num * (tier.max_leverage as u128).max(1) < MMR_PPM_ONE as u128 * den
}

/// A tier's effective maintenance rate in WHOLE ppm, as `getMarginTiers` reports it: the
/// explicit column verbatim, a derived `1/(2L)` rounded UP (`L = 3` → 166_667). Rounding up is
/// the conservative direction for a consumer re-evaluating Binance's `N · MMR − cum`: it can
/// only over-state the requirement the engine enforces, never under-state it (see
/// [`leverage_brackets`]). The engine itself never reads this rounding — it uses
/// [`tier_slice_maintenance`].
#[inline]
pub fn effective_mmr_ppm(tier: &MarginTier) -> u32 {
    let (num, den) = tier_mmr_fraction(tier);
    num.div_ceil(den) as u32
}

/// One row of Binance's `GET /fapi/v1/leverageBracket` for a tier table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeverageBracket {
    /// `notionalFloor`: the tier's `lower_bound_notional`.
    pub notional_floor: u64,
    /// `notionalCap`: the NEXT tier's `lower_bound_notional`; for the last tier the table's
    /// [`MarginTiers::notional_cap`], or `u64::MAX` when that is `0` (the band is unbounded).
    pub notional_cap: u64,
    /// `initialLeverage`: the tier's `max_leverage`.
    pub initial_leverage: u32,
    /// `maintMarginRatio` in ppm: [`effective_mmr_ppm`].
    pub maint_margin_rate_ppm: u32,
    /// `cum` (the "maintenance amount"), quote units: Binance's recursion over the REPORTED
    /// rate column, `cum_0 = 0`, `cum_n = cum_{n−1} + floor_n · (mmr_n − mmr_{n−1})`, evaluated
    /// as one exact sum and floored once.
    pub cum: u64,
}

/// Binance's `leverageBracket` view of a tier table: per tier the effective rate, `cum` and
/// `notionalCap`, so `MM = notional · mmr / 1e6 − cum` can be evaluated off-chain.
///
/// How that formula relates to the requirement the engine ENFORCES ([`maintenance_margin`],
/// the slice form): over the reals the two are the same sum. In integers the engine is NEVER
/// ABOVE `N · mmr / 1e6 − cum` and may sit below it: it floors once per slice (under one quote
/// unit per tier reached), `cum` is floored too (which only raises the formula), and a derived
/// rate is reported rounded UP (which raises it by up to `N / 1e6`). For an explicit table with
/// whole-dollar bounds — every Binance table — the column and `cum` are exact and the only
/// residue is the partial slice's floor.
pub fn leverage_brackets(tiers: &MarginTiers) -> Vec<LeverageBracket> {
    let table = tiers.as_slice();
    let mut out = Vec::with_capacity(table.len());
    // Σ floor_k · (mmr_k − mmr_{k−1}) in ppm·quote units: each term <= u64::MAX · 1e6, so 16 of
    // them stay far inside i128. Signed only so a corrupt (non-monotone) blob cannot underflow.
    let mut cum_ppm: i128 = 0;
    let mut prev_mmr: i128 = 0;
    for (i, tier) in table.iter().enumerate() {
        let mmr = effective_mmr_ppm(tier);
        if i > 0 {
            cum_ppm += tier.lower_bound_notional as i128 * (mmr as i128 - prev_mmr);
        }
        prev_mmr = mmr as i128;
        out.push(LeverageBracket {
            notional_floor: tier.lower_bound_notional,
            notional_cap: table
                .get(i + 1)
                .map_or_else(|| last_band_upper_edge(tiers), |next| next.lower_bound_notional),
            initial_leverage: tier.max_leverage,
            maint_margin_rate_ppm: mmr,
            cum: (cum_ppm.max(0) / MMR_PPM_ONE as i128).min(u64::MAX as i128) as u64,
        });
    }
    out
}

/// Maximum leverage a market's tier table permits at `abs_notional` quote units: the
/// `max_leverage` of the last tier whose `lower_bound_notional` the notional reaches.
/// At notional 0 this is tier 0's `max_leverage` — the market's `setLeverage` cap.
///
/// **`0` at or above the table's [`MarginTiers::notional_cap`]**: no leverage admits a position
/// that large — Binance's `-2027` at its last bracket's `notionalCap`. Every caller compares a
/// leverage `>= 1` against this, so `0` refuses through the same comparison as any tier cap: the
/// per-open guards (taker and maker) and `setLeverage`. An uncapped table (`0`) never returns it.
#[inline]
pub fn max_leverage_for_notional(tiers: &MarginTiers, abs_notional: i64) -> u32 {
    let n = (abs_notional as i128).max(0);
    let cap = tiers.notional_cap();
    if cap != 0 && n >= cap as i128 {
        return 0;
    }
    let table = tiers.as_slice();
    let mut lev = table[0].max_leverage;
    for tier in &table[1..] {
        if n < tier.lower_bound_notional as i128 {
            break;
        }
        lev = tier.max_leverage;
    }
    lev
}

/// The upper edge of a tier table's LAST band, as the views report it: the table's
/// [`MarginTiers::notional_cap`], or `u64::MAX` when that is `0` (uncapped — the band runs to
/// infinity). Shared by [`leverage_brackets`] (the last row's `notionalCap`) and
/// [`max_notional_for_leverage`], so the two views cannot drift apart on it.
#[inline]
fn last_band_upper_edge(tiers: &MarginTiers) -> u64 {
    match tiers.notional_cap() {
        0 => u64::MAX,
        cap => cap,
    }
}

/// Largest `|notional|` a market's tier table permits AT `leverage` — the notional↔leverage
/// inversion of [`max_leverage_for_notional`]. **`u64::MAX` means UNBOUNDED; `0` means NONE** —
/// no tier admits `leverage` at all.
///
/// The chain enforces the table in the FORWARD direction: given a notional, which leverage is
/// still allowed (`max_leverage_for_notional`, the quantity `setLeverage` and every per-open guard
/// compare against). This is the same table read BACKWARDS: given a leverage, how large may the
/// position grow before the table itself refuses it. Nothing in the engine needs the inverse — it
/// exists so `getSymbolConfig` can report it from the code that owns the table instead of a
/// consumer re-deriving it from `getMarginTiers` and drifting.
///
/// `leverage` is admissible in tier `i` iff `table[i].max_leverage >= leverage`; `max_leverage` is
/// non-increasing across the table, so the admissible tiers are a prefix and the answer is the
/// upper bound of the LAST one:
///
/// * a tier `i` that is not the last → `table[i+1].lower_bound_notional`;
/// * the last tier → the table's [`MarginTiers::notional_cap`], or `u64::MAX` (unbounded) when the
///   table sets none — the same encoding as the last row of [`leverage_brackets`] and
///   `getMarginTiers`;
/// * NO tier (`leverage` above tier 0's cap) → `0`.
///
/// # When no tier admits the leverage
///
/// `setLeverage` caps a position's leverage at `max_leverage_for_notional` of its own notional,
/// which is `<= table[0].max_leverage` — but `setMarginTiers` replaces the table wholesale and
/// does NOT re-check what is stored (an over-levered position keeps running and is only refused
/// when it next tries to OPEN — see that selector's ABI doc). The stored leverage survives a flat
/// position too, so ANY user who ever called `setLeverage` above the new tier-0 cap lands here.
/// The table then permits no notional at all at that leverage: every opening fill is refused —
/// if nothing refuses it first, the per-open tier guard does, since it compares `leverage` against
/// `max_leverage_for_notional` and no notional raises that above tier 0's cap — until
/// `setLeverage` brings the leverage back under the cap. `0` is
/// the literal answer — the supremum of the empty set — and it keeps the inversion property: the
/// forward lookup already refuses `leverage` at notional `0`. (`0` once meant "unbounded", which
/// made this state unreportable; unbounded is `u64::MAX` now, like the bracket views.)
#[inline]
pub fn max_notional_for_leverage(tiers: &MarginTiers, leverage: u64) -> u64 {
    let table = tiers.as_slice();
    let Some(last) = table.iter().rposition(|t| t.max_leverage as u64 >= leverage) else {
        return 0;
    };
    table
        .get(last + 1)
        .map_or_else(|| last_band_upper_edge(tiers), |t| t.lower_bound_notional)
}

// ── Derived open-order initial margin (ooIM) ─────────────────────────────────────────────────
//
// The requirement a set of RESTING orders imposes, DERIVED from the position and the book
// instead of escrowed at placement. This is the quantity the derived-ooIM migration replaces
// `PerpPosition::margin_reserved` with; Phase 1 only computes it alongside the escrow.
//
//     PIM  = ROUND_UP( |N| / L )                        position initial margin
//     IM   = ROUND_UP( max(|N + Bid|, |N − Ask|) / L )  joint requirement
//     ooIM = IM − PIM
//
// with `N` the SIGNED position notional at MARK, `L` the position leverage, and `Bid`/`Ask` the
// per-side resting-order aggregates priced at each order's **Assuming Price** — the limit price for
// a BUY, `max(Last × 1.0015, Mark, limit)` for a SELL, in both cases FROZEN when the order came to
// rest (see [`crate::types::OrderEntry::assuming_price`]). The two branches are the exposure left
// if every buy fills and if every sell fills.
//
// ⚠️ `N` is the only LIVE input: `Bid`/`Ask` are frozen per order, but `N` is recomputed from the
// current mark at every evaluation, so `ooIM` still moves with the mark whenever `N != 0` (R10).
//
// Formula source: `misc/binance-margin-verified-model.md` §1.1 (formula set), its §1.6 /
// 2026-08-18 correction block (the Assuming-Price basis) and §2 (rounding), plus
// `misc/binance-v3-account-balance-field-reference.md` §2/§4. Every rounding decision below is the
// one those documents settled against mainnet samples; see the doc comments.

/// Numerator of Binance's Assuming-Price markup, `1.0015` as an exact rational.
///
/// Applies to SHORT (sell) orders and to market orders on both sides. Bounded from below by
/// mainnet run9 at `>= ~1.00135` (`misc/evidence/binance-run9-assuming-price-analysis.md` §5); the
/// exact coefficient comes from the vendor's own Cost FAQ, quoted verbatim in
/// `misc/binance-flip-and-admission.md` §1.6b.
pub const ASSUMING_PRICE_MARKUP_NUM: u128 = 10_015;
/// Denominator of [`ASSUMING_PRICE_MARKUP_NUM`].
pub const ASSUMING_PRICE_MARKUP_DEN: u128 = 10_000;

/// `T = max(ROUND_UP(lastTraded × 1.0015), mark)` — the price floor a SELL's margin basis is
/// FROZEN against **at placement**, whatever its own limit price.
///
/// Resolved once, when the order starts resting, and stored in
/// [`OrderEntry::assuming_price`](crate::types::OrderEntry::assuming_price) as `max(T, limit)`;
/// never re-resolved for an order that is already resting (R12 — see that field's doc comment).
/// The only other caller is the admission gate's hypothetical for an order about to rest, which is
/// the same instant.
///
/// # The vendor formula this implements
///
/// ```text
/// Initial Margin = (Assuming Price × Order Quantity) / Leverage
///   Long  order : Assuming Price = order price                              (no markup)
///   Short order : Assuming Price = max(Last Price × 1.0015, Mark, order price)
///   Market order: both sides at Last Price × 1.0015
/// ```
///
/// so a sell's Assuming Price is `max(T, limit)` with `T` as returned here, and a buy's is its
/// limit price — the buy side carries no markup at all. MEASURED: mainnet run9 (20 post-only
/// probes, 8 discriminating, all refused where the limit-price model predicted acceptance, the
/// strongest by 17× the noise floor) plus the vendor Cost FAQ; and mainnet R10 showed the
/// **escrow itself** is priced this way, not merely the admission predicate (reported
/// `askNotional / q = limit × 1.0015` to 1e-5). See `misc/binance-flip-and-admission.md` §1.6b and
/// §3.4, and `misc/evidence/binance-run10-flip-fill-analysis.md` §3(a).
///
/// # Rounding
///
/// ROUND_UP, matching the direction the doc measured for every REQUIREMENT-class field
/// (`initialMargin` / `positionInitialMargin`, 14/14 discriminating samples,
/// `binance-margin-verified-model.md` §2: "要求类字段向上取整偏交易所"). The docs do not resolve the
/// rounding of the `× 1.0015` product itself — it is far below their 1e-8 resolution — so the
/// conservative direction (a higher requirement) is chosen deliberately.
///
/// `last_traded == 0` means no trade has ever printed in this market; the term vanishes and `T`
/// degenerates to `mark`, which is exactly the `Mark` branch of the vendor's own `max()` and needs
/// no separate fallback.
#[inline]
pub fn assuming_price_floor(last_traded: u64, mark_price: u64) -> Result<u64, PerpError> {
    let bumped = (last_traded as u128)
        .checked_mul(ASSUMING_PRICE_MARKUP_NUM)
        .ok_or_else(|| perp_overflow("math: assuming price numerator"))?
        .div_ceil(ASSUMING_PRICE_MARKUP_DEN);
    let bumped = u64::try_from(bumped).map_err(|_| perp_overflow("math: assuming price"))?;
    Ok(bumped.max(mark_price))
}

/// `ROUND_UP(numerator / divisor)` — the rounding Binance uses for `initialMargin` and
/// `positionInitialMargin`.
///
/// Settled as ROUND_UP (not `HALF_UP`, not `trunc`, not `floor`) on 14/14 discriminating mainnet
/// samples (`binance-margin-verified-model.md` §2). Note this is the OPPOSITE direction from
/// [`maintenance_margin`], which truncates — the two are different requirements with
/// independently measured rounding, and neither should be "made consistent" with the other.
///
/// `divisor` is floored at 1, so a defaulted or corrupt `pos.leverage` of 0 cannot divide by
/// zero.
#[inline]
pub fn round_up_div(numerator: u128, divisor: u64) -> u128 {
    numerator.div_ceil(divisor.max(1) as u128)
}

/// The three derived margin quantities for one `(position, resting orders)` pair, plus the
/// leverage they were evaluated at. Output of [`open_order_margin`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OpenOrderMargin {
    /// `ROUND_UP(|N| / L)` — what the POSITION alone requires. `u64`: `PIM <= |N| <= 2^63`.
    pub position_initial_margin: u64,
    /// `ROUND_UP(max(|N + Bid|, |N − Ask|) / L)` — position and resting orders JOINTLY. `u128`
    /// (T2): at leverage 1 a branch reaches `2^63 + 2^64 − 1`, past `u64`.
    pub initial_margin: u128,
    /// `IM − PIM` — the marginal requirement the resting orders add. Zero when there are none.
    /// `u128` with `IM` (T2): it reaches `u64::MAX` exactly on a position at the bound with a full
    /// side resting, and a sum of them across markets passes it.
    pub open_order_initial_margin: u128,
    /// The leverage actually used (input floored at 1, and tier-capped by
    /// [`open_order_margin`]).
    pub effective_leverage: u64,
}

/// **The** open-order margin formula. There is exactly one; every ooIM in the engine comes from
/// here, at the POSITION'S OWN leverage, UNCAPPED by the tier table.
///
/// ```text
/// PIM  = ROUND_UP(|N| / L)
/// IM   = ROUND_UP( max(|N + Bid|, |N − Ask|) / L )
/// ooIM = IM − PIM
/// ```
///
/// # Why no tier cap
///
/// A tier-capped variant briefly existed (leverage clamped to
/// `max_leverage_for_notional(tiers, max(|N + Bid|, |N − Ask|))`, i.e. priced at the notional the
/// position would carry if the whole book filled) so the ADMISSION gate could not be dodged by
/// setting leverage while small and then resting orders past a tier boundary. It was rejected:
/// Binance prices open orders at the position's leverage, full stop, and the capped form is a
/// second, silently different ooIM whose discontinuity at a boundary re-prices the PRE-EXISTING
/// position too (a 10× jump from one extra lot — measured). Tiers still govern MAINTENANCE margin,
/// which is continuous, and `set_leverage` still caps against tier 0; an over-levered position is
/// refused when it next tries to OPEN (`max_leverage_for_notional` in the fill guards). Do not
/// reintroduce a second definition here.
///
/// Pure integer arithmetic over `(signed_notional, bid, ask, leverage)`; no storage, no floats.
/// `signed_notional` is `N` at MARK (negative for a short); `bid`/`ask` are the per-side
/// `Σ` [`crate::types::OrderEntry::margin_notional`] aggregates, i.e. each resting order at its
/// FROZEN Assuming Price. Mixing mark and order-price bases is deliberate: it is Binance's formula.
///
/// # ⚠️ The SHORT side of the joint `max()` is EXTRAPOLATED, not measured — and the docs call it
/// a BLOCKING open item
///
/// **Nobody has ever observed this formula on a short position.** All ten mainnet runs behind it
/// used a LONG (`signed_notional > 0`). `misc/binance-margin-verified-model.md` §6, the
/// 「空头侧符号」 row, is explicit and was UPGRADED to a blocker by docs commit `8d179c0`:
///
/// > 全部样本都是多头(十轮)…`BE = EP × (1−f)`、LP 分母符号、以及**联合 `max()` 在空头侧的形式**
/// > 全是外推。⚠️ **已从「低优先」升级为阻塞项**
///
/// (A ~0.064 USDT three-arm probe that would settle it is designed in
/// `misc/binance-flip-and-admission.md` §3.3. Until it runs, **the short side of this function is
/// our extrapolation and nothing else.** Do not cite it as Binance-measured behaviour, and do not
/// read the short-side tests in `open_order_margin_tests` as evidence about Binance — they are
/// CHARACTERISATION tests over our own choice.)
///
/// What we chose, and why: the **exact mirror** of the measured long side. `IM` — and therefore
/// `ooIM` — is invariant under `(N, Bid, Ask) → (−N, Ask, Bid)`, because
/// `|−N + Ask| = |N − Ask|` and `|−N − Bid| = |N + Bid|` swap the two branches while `PIM = |N|/L`
/// is already sign-free. So a short with resting buys is charged exactly what a long with
/// same-notional resting sells is charged (pinned by
/// `the_short_side_is_the_exact_mirror_of_the_long_side`). This is a decision, not a measurement:
/// the branch SEMANTICS force it (the two branches are "the exposure left if every buy fills" and
/// "…if every sell fills", which are sign-symmetric statements), and inventing an asymmetry with no
/// measurement to aim it at would be strictly worse than the honest mirror. **Do not "fix" the
/// short side until the probe reports.**
///
/// One asymmetry in the surrounding pipeline is NOT a sign-mirror and is deliberate: the
/// Assuming-Price uplift is keyed to the ORDER's side, not the position's, so `Ask` carries it and
/// `Bid` never does (`Assuming(buy) = limit` exactly — `misc/binance-flip-and-admission.md` §3.8).
/// That one IS measured. Consequence: the full `(position, book) → ooIM` map does not mirror even
/// though this function does, and hedging a short with buys is cheaper than hedging a long with
/// sells. That is Binance's shape, not an accident here.
///
/// # Rounding
///
/// `ooIM` is the DIFFERENCE OF TWO ROUND_UPs, never a single round-up of a difference: the
/// convenience form `ROUND_UP(max(0, Bid, Ask − 2N) / L)` is NOT equivalent at 1 ulp because
/// `ceil(a) − ceil(b) != ceil(a − b)` (`binance-margin-verified-model.md` §1.1).
///
/// # Overflow
///
/// `N ± Bid|Ask` is evaluated in `i128` and the branches in `u128`, so no intermediate can wrap
/// (`|N| <= 2^63`, `Bid, Ask < 2^64` ⟹ each branch `< 2^65`). Nothing narrows (T2): `IM` and
/// `ooIM` are `u128`, exact for every input, and `PIM <= |N|` fits `u64`. The function used to
/// narrow `IM` to `u64` and refuse ("initial margin exceeds u64") a leverage-1 account whose
/// resting notional passed it, which failed every gate and fold that priced the row — a withdraw,
/// a transfer, a margin removal, every order. The two branch errors below are unreachable
/// (`i64 ± u64` fits `i128`).
///
/// # Why `IM >= PIM` (so the subtraction cannot wrap)
///
/// Whichever branch shares `N`'s sign already dominates `|N|` for any `Bid, Ask >= 0`: for
/// `N >= 0`, `|N + Bid| >= N`; for `N < 0`, `|N − Ask| >= |N|`. The `saturating_sub` below is
/// belt-and-braces on that invariant, not a rounding decision.
pub fn open_order_margin(
    signed_notional: i64,
    bid: u64,
    ask: u64,
    leverage: u64,
) -> Result<OpenOrderMargin, PerpError> {
    let lev = leverage.max(1);
    let n = signed_notional as i128;

    let bid_branch = n
        .checked_add(bid as i128)
        .ok_or_else(|| perp_overflow("math: ooIM bid branch"))?
        .unsigned_abs();
    let ask_branch = n
        .checked_sub(ask as i128)
        .ok_or_else(|| perp_overflow("math: ooIM ask branch"))?
        .unsigned_abs();

    let position_initial_margin =
        u64::try_from(round_up_div(signed_notional.unsigned_abs() as u128, lev))
            .map_err(|_| perp_overflow("math: position initial margin"))?;
    let initial_margin = round_up_div(bid_branch.max(ask_branch), lev);

    Ok(OpenOrderMargin {
        position_initial_margin,
        initial_margin,
        open_order_initial_margin: initial_margin
            .saturating_sub(u128::from(position_initial_margin)),
        effective_leverage: lev,
    })
}

/// Returns `true` if the position is above the maintenance-margin threshold.
///
/// The position's value `notional + vQuote + margin` is summed in `i128`, where three `i64` terms
/// cannot overflow, and compared there against the `i64` threshold. So the verdict needs only the
/// notional and its requirement to be representable — and the market's position bound
/// ([`position_fits_market`]) keeps the notional so — not the EQUITY: a position's margin is not
/// bounded by its notional (added margin, a funding credit), and an equity past `i64` is simply far
/// above maintenance. It used to be summed in `i64` and fail there, which turned the maker fill's
/// K9 check on such a position into an `Err` that failed the whole match (and, inside a
/// liquidation's book leg, halted the sweep). A caller that needs the equity itself in `i64`
/// ([`calc_position_equity`]) still checks it.
#[inline]
pub fn is_above_maintenance_margin(
    tiers: &MarginTiers,
    mark_price: u64,
    amount: i64,
    v_quote_balance: i64,
    margin: i64,
    base_decimals: u32,
    price_decimals: u32,
) -> Result<bool, PerpError> {
    is_above_maintenance_margin_i128(
        tiers,
        mark_price,
        amount,
        v_quote_balance,
        i128::from(margin),
        base_decimals,
        price_decimals,
    )
}

/// [`is_above_maintenance_margin`] with the margin term in `i128` — the ONE predicate, which the
/// `i64` entry point above calls verbatim. [`calc_liquidation_price`] searches it directly, because
/// a CROSS leg's margin term is the account's effective margin `cWB + Σ_{j≠k} (uPnL_j − MM_j)`,
/// derived from the `i128` wallet (T1), and is not bounded by `i64`.
///
/// `notional + vQuote` is below `2^64` in magnitude; adding the margin SATURATES at the `i128`
/// bounds, which cannot change the verdict: a sum that saturates is more than `2^126` away from any
/// threshold (`< 2^63`), on the same side as the exact sum. For an `i64` margin nothing saturates
/// and the sum is the plain `i128` sum it always was.
///
/// Public since T2 (D5-c): the ISOLATED liquidation verdict (`perp_engine::risk::liquidation`)
/// judges the silo WITH its pending funding folded in, `margin + payment`, which a funding debt or
/// credit can take past `i64` either way — exactly, here, so a funding-bankrupt position is
/// liquidatable rather than unjudgeable.
#[inline]
pub fn is_above_maintenance_margin_i128(
    tiers: &MarginTiers,
    mark_price: u64,
    amount: i64,
    v_quote_balance: i64,
    margin: i128,
    base_decimals: u32,
    price_decimals: u32,
) -> Result<bool, PerpError> {
    let notional = calc_value_i64(mark_price, amount, base_decimals, price_decimals)?;
    let position_value = (notional as i128 + v_quote_balance as i128).saturating_add(margin);
    let threshold = maintenance_margin(
        tiers,
        notional
            .checked_abs()
            .ok_or_else(|| perp_overflow("math: maintenance margin abs"))?,
    )?;
    Ok(position_value >= threshold as i128)
}

/// Position equity at `mark_price`: isolated margin plus unrealized PnL.
#[inline]
pub fn calc_position_equity(
    mark_price: u64,
    amount: i64,
    v_quote_balance: i64,
    margin: i64,
    base_decimals: u32,
    price_decimals: u32,
) -> Result<i64, PerpError> {
    calc_value_i64(mark_price, amount, base_decimals, price_decimals)?
        .checked_add(v_quote_balance)
        .and_then(|v| v.checked_add(margin))
        .ok_or_else(|| perp_overflow("math: position equity"))
}

/// Proportionally scale `initial_margin` down by the unfilled portion.
#[inline]
pub fn calc_remaining_margin(
    total_quantity: u64,
    incoming_quantity: u64,
    initial_margin: i64,
) -> Result<i64, PerpError> {
    if incoming_quantity >= total_quantity {
        return Ok(0);
    }
    let remaining = (total_quantity - incoming_quantity) as i128;
    let scaled = remaining
        .checked_mul(initial_margin as i128)
        .ok_or_else(|| perp_overflow("math: remaining margin"))?
        / total_quantity as i128;
    i64::try_from(scaled).map_err(|_| perp_overflow("math: remaining margin"))
}

/// Entry price derived from position state. Returns 0 if `amount == 0`.
#[inline]
pub fn calc_entry_price(
    amount: i64,
    v_quote_balance: i64,
    base_decimals: u32,
    price_decimals: u32,
) -> Result<u64, PerpError> {
    if amount == 0 {
        return Ok(0);
    }
    let numerator = (-(v_quote_balance as i128))
        .checked_mul(pow10_i128(price_decimals)?)
        .and_then(|v| v.checked_mul(pow10_i128(base_decimals).ok()?))
        .ok_or_else(|| perp_overflow("math: entry price numerator"))?;
    let denominator = (amount as i128)
        .checked_mul(pow10_i128(QUOTE_DECIMALS)?)
        .ok_or_else(|| perp_overflow("math: entry price denominator"))?;
    let price = numerator / denominator;
    u64::try_from(price).map_err(|_| perp_overflow("math: entry price"))
}

/// Bankruptcy price: the price at which the position's equity is exactly zero
/// (`calc_value_i64(P_b, amount) + v_quote_balance + margin == 0`). This is the price at
/// which the position is EXACTLY bankrupt, i.e. the liquidation price WITHOUT the
/// maintenance-margin adjustment (equity == 0, not equity == maintenance). Returns 0 if
/// `amount == 0`.
///
/// **TOTAL on a listable market** (`base_decimals + price_decimals ≤`
/// [`MAX_MARKET_DECIMALS_SUM`]) **for every position the engine holds that can be insolvent at
/// some price the engine can value it at** — the only `Err` left there is a SHORT whose zero-equity
/// price, or its value, is past the representable range: solvent at every such price, so never an
/// ADL loser (the cross MM-share price falls back to the mark on it). "Holds": its `vQuote` has
/// the sign of its entry, `≤ 0` for a long and `≥ 0` for a short. Off that shape the `i64` equity
/// re-check can still refuse a long — `(1, i64::MAX, i64::MIN, 0, 0)` is "math: bankruptcy equity
/// overflow" — and no caller passes one: ADL passes positions, and the cross MM-share price passes
/// `margin = 0`, where a long's `vQuote > 0` is `credit > 0`, answered 0 first (review 2026-11-21,
/// round 2). 0 is also the answer whenever no positive bankruptcy price exists. With
/// `credit = vQuote + margin`, two states have none:
///
/// * a SHORT with `credit < 0` — its equity `credit − |notional(P)|` falls with `P`, so it is
///   underwater at every price. Only a funding DEBT gets it there: `margin` must have gone
///   negative by more than the entry proceeds `vQuote`, which funding can do (the engine's
///   `funding` module lets a charge run `margin` below zero);
/// * a LONG with `credit > 0` — fully funded beyond its entry cost, solvent at every price
///   (equity `credit + notional(P) > 0` already at `P = 0`).
///
/// Both used to fall through to a negative price and a `u64` conversion `Err`.
///
/// **`u64::MAX` is the answer for a LONG whose zero-equity price is past every price its value can
/// be computed at**: its `P_b` is past `u64`, or `calc_value_i64(P_b, amount)` is past `i64` (at a
/// listable pair the only way that call fails — the compile-time block at
/// [`MAX_MARKET_DECIMALS_SUM`]). `P_b` is the SMALLEST price whose notional reaches `−credit`, so
/// every lower price leaves the long underwater and no higher one has a representable value: it is
/// underwater at every price the engine can value it at. A funding DEBT gets it there, on a
/// position within that debt of the Q7 bound: bought at `maxPrice` to `|notional| ≈ i64::MAX`, a
/// negative `margin` takes `|credit|` past `i64` (review 2026-11-21: this used to be the equity
/// re-check's `Err` — at ADL the oracle sweep's panic, in `liquidate()` a commit-only
/// write-then-revert leak, before the undo backstop). The bound [`position_fits_market`] holds the
/// value at `maxPrice` inside `i64`, so such a `P_b` is above `maxPrice`, where ADL holds every
/// fill anyway (`perp_engine::risk::adl`).
///
/// Totality matters because the callers sit on the liquidation path, where an `Err` is a stuck
/// position at best and, inside the oracle's sweep, a skipped and QUARANTINED candidate (T4; a
/// panic before). ADL reaches the short's 0 and the
/// long's `u64::MAX` (on its insolvent branch a long's credit is below `−notional(mark) ≤ 0`, so
/// never the long's 0); the cross MM-share price takes the `u64::MAX` as the bound a long's target
/// points at, as it does a target past `i64`. Past the listable sums nothing saturates: the
/// numerator, `−credit · 10^sum`, overflows from 19 on a credit past `i128::MAX / 10^19`.
///
/// Used by ADL to close a liquidated residual against opposite-side holders as a
/// forced trade at `P_b`. Rounding is chosen so the LIQUIDATED position's equity at
/// `P_b` is `>= 0` (a long rounds the price UP, a short rounds it DOWN): closing the
/// residual AT `P_b` then never realizes a loss beyond the position's own margin, so a
/// fill at `P_b` produces no bad debt. An ADL fill is not always at `P_b`: an ISOLATED
/// long's is held at the market's `maxPrice` when `P_b` is above it (owner decision
/// 2026-11-19), and that fill's gap below `P_b` — less what the rest's margin covers on a
/// partial close — is bad debt for the Insurance Fund; so is a short's shortfall when `P_b`
/// is 0 (see `perp_engine::risk::adl`). The equity surplus
/// `S` left at `P_b` is a conserving credit from the ADL counterparty, never a mint.
///
/// ⚠️ `S` is bounded by one PRICE unit's worth of the position, NOT by one quote unit. With
/// `x = |amount| · 10^(6 − pd − bd)` (one price unit of the position, in quote units):
/// `0 ≤ S ≤ ⌈x⌉ − 1` for a long, `0 ≤ S ≤ ⌈x⌉` for a short — so `S ≤ calc_value(1, |amount|)`,
/// one more on a short — and `S ≤ calc_value(1, |amount|) − 1` on any market with `pd + bd ≤ 6`
/// (`x` integral), which is attained: 0.01 BTC at 3 / 2 decimals keeps up to 99. The liquidation
/// clearance fee is a fraction (`liquidationFeeRateBps / 10_000`) of what the close returns, so a
/// bankrupt liquidation pays that fraction of `S` to the insurance fund (49 of 99 at 5000 bps) —
/// see `perp_engine::risk::charge_clearance_fee`.
#[inline]
pub fn calc_bankruptcy_price(
    amount: i64,
    v_quote_balance: i64,
    margin: i64,
    base_decimals: u32,
    price_decimals: u32,
) -> Result<u64, PerpError> {
    if amount == 0 {
        return Ok(0);
    }
    let credit = v_quote_balance as i128 + margin as i128;
    if (amount < 0 && credit < 0) || (amount > 0 && credit > 0) {
        return Ok(0); // no positive bankruptcy price exists — see the doc
    }
    let numerator = (-(v_quote_balance as i128 + margin as i128))
        .checked_mul(pow10_i128(price_decimals)?)
        .and_then(|v| v.checked_mul(pow10_i128(base_decimals).ok()?))
        .ok_or_else(|| perp_overflow("math: bankruptcy price numerator"))?;
    let denominator = (amount as i128)
        .checked_mul(pow10_i128(QUOTE_DECIMALS)?)
        .ok_or_else(|| perp_overflow("math: bankruptcy price denominator"))?;
    // Integer division truncates toward zero. For a long (num>0, den>0) that floors,
    // so round UP to keep equity(P_b) >= 0; a short (num<0, den<0) yields a floored
    // positive, which is already the DOWN rounding we want.
    let mut price = numerator / denominator;
    if amount > 0 && numerator % denominator != 0 {
        price += 1;
    }
    // `calc_value_i64` truncates, but that cannot push the liquidated equity negative here:
    // `−credit` is an integer, so a long's `notional(P_b) ≥ −credit` survives the floor and a
    // short's floored `|notional(P_b)|` stays `≤ credit`. So the first check below never nudges;
    // the nudge (long: price up, short: price down) is a defensive guard. Bounded, deterministic.
    //
    // A LONG's price only rises from here, so a price past `u64`, or one whose value is past `i64`,
    // means no price with a representable value brings its equity to zero: `u64::MAX` (see the
    // doc). Only at a listable pair, where `calc_value_i64` fails on nothing else.
    let long_saturates = amount > 0
        && base_decimals.saturating_add(price_decimals) <= MAX_MARKET_DECIMALS_SUM;
    for _ in 0..2 {
        let p = match u64::try_from(price) {
            Ok(p) => p,
            Err(_) if long_saturates => return Ok(u64::MAX),
            Err(_) => return Err(perp_overflow("math: bankruptcy price")),
        };
        let notional = match calc_value_i64(p, amount, base_decimals, price_decimals) {
            Ok(v) => v,
            Err(_) if long_saturates => return Ok(u64::MAX),
            Err(e) => return Err(e),
        };
        let eq = notional
            .checked_add(v_quote_balance)
            .and_then(|v| v.checked_add(margin))
            .ok_or_else(|| perp_overflow("math: bankruptcy equity"))?;
        if eq >= 0 {
            return Ok(p);
        }
        price += if amount > 0 { 1 } else { -1 };
    }
    u64::try_from(price).map_err(|_| perp_overflow("math: bankruptcy price"))
}

/// Upper end of the mark-price domain [`calc_liquidation_price`] searches: the largest `P` at
/// which [`is_above_maintenance_margin`] is guaranteed to EVALUATE, not to hold.
///
/// `calc_value_i64` errors on a large enough `P` (an `i128` numerator overflow, then an `i64`
/// narrowing), so the search domain is NOT all of `u64` and an `Err` must never be silently read as
/// one side of the predicate. This bounds the domain from below the first failure instead.
///
/// The bound is `|notional(P)| <= i64::MAX`, i.e. `calc_value_i64` returned a value other than
/// `i64::MIN`. That single inequality discharges every failure mode inside the predicate at once,
/// whatever `v_quote_balance` and `margin` are:
///
/// * `calc_value_i64` itself — Ok by construction, since the search only accepts prices where it
///   returned a value.
/// * `notional.checked_abs()` — `notional != i64::MIN` by construction.
/// * `maintenance_margin` — its accumulator is bounded by `|notional|` (every rate is `<= 1`).
/// * `notional + v_quote_balance + margin` — summed in `i128` (saturating on an `i128` margin, see
///   [`is_above_maintenance_margin_i128`]), so it has no failure mode at all.
///
/// So the whole predicate is total on `[1, hi]`, and an `Err` from it inside the search is a
/// genuine bug rather than a domain edge.
///
/// The bound used to be `|notional(P)| <= i64::MAX − |v_quote_balance| − |margin|`: room reserved
/// for a `checked_add` of the three terms in `i64`. The predicate sums them in `i128` since
/// c6963025, so the reservation guarded nothing any more — but it still shrank the domain as the
/// margin grew and made it EMPTY (an `Err`) once `|v_quote_balance| + |margin|` passed `i64::MAX`.
/// A CROSS leg's margin term is the account's effective margin, derived from the `i128` wallet
/// (T1), so that made `getAccount` / `getPositionRisk` revert for an account whose wallet is past
/// `i64`. The domain now depends on the position alone; a price the old bound already admitted
/// gets the same answer, and only a flip (or a domain end) at `|notional| > i64::MAX − |vq| −
/// |margin|`, which the old bound cut off, now reads its true value.
///
/// The search is sound because "evaluable" is a PREFIX property of `P`: `|notional(P)|` is
/// non-decreasing in `P` (it is `⌊P·|amount|·10^6 / D⌋`), and the condition above is a threshold on
/// that magnitude, so once a price fails no larger price succeeds.
///
/// `P = 0` is deliberately NOT in the domain. A mark of zero is not a state this engine can be in
/// (`addMarket` rejects it and every mark component is floored at 1), so a liquidation price
/// reachable only at `P = 0` is not reachable at all.
///
/// The domain is empty (an `Err`) only when the notional at `P = 1` is already past `i64` — a
/// position the market's position bound ([`position_fits_market`]) does not admit.
fn liquidation_price_domain_hi(
    amount: i64,
    base_decimals: u32,
    price_decimals: u32,
) -> Result<u64, PerpError> {
    let evaluable = |p: u64| {
        matches!(
            calc_value_i64(p, amount, base_decimals, price_decimals),
            Ok(v) if v != i64::MIN
        )
    };
    if !evaluable(1) {
        return Err(perp_err("math: liquidation price domain empty"));
    }
    if evaluable(u64::MAX) {
        return Ok(u64::MAX);
    }
    // Invariant: `evaluable(lo)`, `!evaluable(hi)`. ~64 iterations, zero storage access.
    let (mut lo, mut hi) = (1u64, u64::MAX);
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        if evaluable(mid) {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    Ok(lo)
}

/// The mark price at which this position **IS** liquidatable — for a LONG the GREATEST such price,
/// for a SHORT the LEAST. `0` when there is none (see the two cases at the end).
///
/// Conservative by construction: at the returned price [`is_above_maintenance_margin`] is already
/// false, so liquidation FIRES there. One tick the other way (`P + 1` for a long, `P − 1` for a
/// short) it does not. `liquidation_price_is_the_exact_flip_of_the_predicate` pins both directions
/// for both signs.
///
/// # Found by EXACT SEARCH on the real predicate, never by algebra
///
/// The rule `liquidate()` enforces is [`is_above_maintenance_margin`]:
///
/// ```text
/// notional       = calc_value_i64(P, amount)              // SIGNED
/// position_value = notional + v_quote_balance + margin
/// threshold      = maintenance_margin(tiers, |notional|)
/// liquidatable  <=>  position_value < threshold
/// ```
///
/// Three separate things make a closed-form inversion of that treacherous, and all three are
/// properties of the code, not of the model:
///
/// 1. **It is a fixed point, not a formula.** `mmr` depends on the tier, the tier depends on
///    `|notional|`, and `|notional|` depends on the very price being solved for. The rate is the
///    tier's explicit column or, when unset, `mmr = 1 / (2 · max_leverage(tier))`; the published
///    `5/6` and `7/6` shortcuts are only the `mmr = 1/6` case, i.e. the default single tier.
/// 2. **[`maintenance_margin`] is the integer SLICE form**, floored once per crossed band. Its own
///    doc comment records that the algebraically-equivalent `N·mmr − cum` is integer-discontinuous
///    at 53.1% of two-tier boundaries, deterministically — so a re-derivation would agree on every
///    node and never surface as a consensus fault.
/// 3. **`calc_value_i64` truncates toward ZERO, not floor**, so the sign of `amount` reaches the
///    arithmetic and a hand-rolled inversion has two cases to get right rather than one.
///
/// The search has none of those exposures. `g(P) = position_value(P) − threshold(P)` is MONOTONE in
/// `P`, so it flips sign exactly once and the flip can be bisected using
/// `is_above_maintenance_margin` ITSELF as the oracle. The reported price is then literally the
/// flip point of the function `liquidate()` calls, not an algebraic model of it: exact by
/// construction, no rounding decision to make, no per-band case analysis, and correct for any tier
/// count. Cost is ~64 iterations of a few multiplications and a walk of a table bounded by
/// `MAX_MARGIN_TIERS = 16`, plus ~64 for the domain bound — with **zero storage loads**.
///
/// ## Why `g` is monotone
///
/// Let `Δ` be the change in `|notional|` produced by one step of `P`.
///
/// * `position_value` moves by exactly `±Δ` (`notional` is its only `P`-dependent term).
/// * `threshold` moves by at most `Δ`, and never the other way: `maintenance_margin` is
///   non-decreasing in `|notional|`, and one UNIT of `|notional|` moves it by 0 or 1 — inside a band
///   because `⌊(m+1)·r⌋ − ⌊m·r⌋ ∈ {0, 1}` for a rate `r <= 1` (`r = 1/(2L)` or `ppm / 1e6`), and
///   ACROSS a band because the slice form's crossed terms are shared verbatim by both sides of a
///   boundary (that is `tier_boundaries_are_continuous`). Telescoping unit steps gives
///   `Δthreshold <= Δ`.
///
/// So for a LONG (`amount > 0`) `notional` is non-decreasing in `P`, `position_value` rises by `Δ`,
/// `threshold` by at most `Δ`, and `g` is non-DEcreasing. For a SHORT `notional` is non-increasing,
/// so `position_value` falls while `|notional|` and therefore `threshold` rise, and `g` is
/// non-INcreasing. Either way one flip.
///
/// The `<= Δ` step needs `mmr <= 1`. A derived rate is at most `1/2`: `maintenance_margin` floors
/// `max_leverage` at 1 for exactly that reason. An explicit column is capped at 100% by the same
/// function (`setMarginTiers` admits only `ppm < 1e6 / L <= 1e6`). So the argument holds even on a
/// corrupt blob; the `debug_assert!` below surfaces a zero-leverage blob rather than protecting the
/// search from it. `liquidation_predicate_is_monotone_in_price` (derived rates) and
/// `liquidation_price_agrees_with_a_linear_scan_under_explicit_rates` (explicit rates up to 100%)
/// pin the property itself over randomised positions and tables rather than trusting this
/// paragraph.
///
/// # The two ways there is NO liquidation price
///
/// * **Flat** (`amount == 0`) — nothing to liquidate.
/// * **A fully-funded LONG.** As `P → 0` both `notional` and `threshold → 0`, so the position stays
///   solvent at every price iff `v_quote_balance + margin >= 0` — precisely a long whose silo
///   covers its entire entry cost, i.e. 1× or lower. (A short is the mirror case: it can outrun the
///   domain bound instead, when `|amount|` is small enough that `|notional|` stays below the
///   requirement across all of `[1, hi]`.)
///
/// ⚠️ **BOTH RETURN `0`, AND SO DOES THE FLAT CASE.** `0` is not a price here, it is the absence of
/// one, and it does not distinguish "flat" from "never liquidatable". A caller that needs them
/// apart has `positionAmt` in the same response (`getPositionRisk` returns it), which separates the
/// flat case; separating "never liquidatable" from "flat" any further would need a sentinel this
/// return type does not have.
///
/// # `margin` is `i128`
///
/// An ISOLATED position passes its silo (an `i64`, widened losslessly). A CROSS position passes the
/// account's effective margin `cWB + Σ_{j≠k} (uPnL_j − MM_j)`, which is derived from the `i128`
/// wallet (T1) and is not bounded by `i64` — narrowing it made the account views revert for a
/// wallet past `i64`. The search needs no bound on it: the predicate sums the margin in `i128`
/// ([`is_above_maintenance_margin_i128`]) and the domain depends on the position alone
/// ([`liquidation_price_domain_hi`]). A margin past `i64::MAX` on a LONG covers it at every price
/// (`vq + margin >= 0`, the fully-funded case: `0`); past it on a SHORT, or past `i64::MIN` on a
/// LONG, the flip is wherever the predicate puts it, or the domain end.
pub fn calc_liquidation_price(
    tiers: &MarginTiers,
    amount: i64,
    v_quote_balance: i64,
    margin: i128,
    base_decimals: u32,
    price_decimals: u32,
) -> Result<u64, PerpError> {
    if amount == 0 {
        return Ok(0);
    }
    debug_assert!(
        tiers.as_slice().iter().all(|t| t.max_leverage >= 1),
        "a tier with max_leverage 0 is a corrupt blob: {:?}",
        tiers.as_slice()
    );

    let hi = liquidation_price_domain_hi(amount, base_decimals, price_decimals)?;
    // The ORACLE — the exact predicate `liquidate()` and the sweep enforce, not a restatement of
    // it. Total on `[1, hi]` (see `liquidation_price_domain_hi`), so an `Err` here is a bug and is
    // propagated rather than folded into either side of the comparison.
    let above = |p: u64| {
        is_above_maintenance_margin_i128(
            tiers,
            p,
            amount,
            v_quote_balance,
            margin,
            base_decimals,
            price_decimals,
        )
    };

    if amount > 0 {
        // LONG: `above` is monotone false → true. Want the LAST false.
        if above(1)? {
            return Ok(0); // solvent across the whole domain — no liquidation price
        }
        if !above(hi)? {
            return Ok(hi); // liquidatable across the whole domain
        }
        // Invariant: `!above(lo)`, `above(hi)`.
        let (mut lo, mut hi) = (1u64, hi);
        while hi - lo > 1 {
            let mid = lo + (hi - lo) / 2;
            if above(mid)? {
                hi = mid;
            } else {
                lo = mid;
            }
        }
        Ok(lo)
    } else {
        // SHORT: `above` is monotone true → false. Want the FIRST false.
        if !above(1)? {
            return Ok(1); // liquidatable across the whole domain
        }
        if above(hi)? {
            return Ok(0); // solvent across the whole domain — no liquidation price
        }
        // Invariant: `above(lo)`, `!above(hi)`.
        let (mut lo, mut hi) = (1u64, hi);
        while hi - lo > 1 {
            let mid = lo + (hi - lo) / 2;
            if above(mid)? {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        Ok(hi)
    }
}

/// Compute the funding rate using Binance's formula:
///   F = P + clamp(interest_rate − P, CLAMP_LOWER_BOUND, CLAMP_UPPER_BOUND)
///   F_final = clamp(F, MIN_FUNDING_RATE, MAX_FUNDING_RATE)
///
/// TOTAL for every input (T2 D4-a; it used to be bare `i64` arithmetic, which wrapped silently in a
/// release build — `interestRate = i64::MIN` at `P = 1` gave `+501` instead of `−499` — and
/// panicked in a debug one). The arithmetic is `i128` with saturating ops, and the outcome is exact:
/// - a saturated `I − P` is more than `2^126` away from the ±500 band, on the same side as the exact
///   difference, so the inner clamp gives the same value;
/// - `P + c` with `|c| ≤ 500` saturates only within 500 of `i128`'s range, where the exact sum is far
///   outside ±7_500 on the same side, so the outer clamp gives the same value;
/// - the narrowing is exact: after the outer clamp `|F| ≤ 7_500`.
#[inline]
pub fn calc_funding_rate(average_premium_index: i128, interest_rate: i64) -> i64 {
    let p = average_premium_index;
    let c = i128::from(interest_rate)
        .saturating_sub(p)
        .clamp(i128::from(CLAMP_LOWER_BOUND), i128::from(CLAMP_UPPER_BOUND));
    let f = p
        .saturating_add(c)
        .clamp(i128::from(MIN_FUNDING_RATE), i128::from(MAX_FUNDING_RATE));
    // Exact: `f` is in [MIN_FUNDING_RATE, MAX_FUNDING_RATE] = [−7_500, 7_500].
    f as i64
}

/// The first funding boundary strictly after `now` on the grid `next + k · interval` (`k ≥ 0`):
/// `next` itself when it is already after `now`.
///
/// The O(1) form of `while next <= now { next += interval }` (Q2) — the loop ran once per missed
/// epoch, so a long-silent oracle (or a millisecond stamp) cost O(gap / interval) on every node.
/// Identical results: with `k = ⌊(now − next) / interval⌋ + 1`, `next + k · interval` is the
/// loop's last partial sum. `None` exactly when that loop would overflow `u64` (its partial sums
/// are increasing, so it overflows iff its last one does, and `k · interval` overflowing implies
/// it), or would spin forever (`interval == 0` with `next <= now`).
#[inline]
pub fn next_funding_boundary_after(next: u64, now: u64, interval: u64) -> Option<u64> {
    if next > now {
        return Some(next);
    }
    if interval == 0 {
        return None;
    }
    let k = ((now - next) / interval).checked_add(1)?;
    next.checked_add(k.checked_mul(interval)?)
}

/// Estimated settle price: the mark with one funding period's premium discounted out.
///
/// ```text
/// P = mark / (1 + r)  =  mark × FUNDING_RATE_ONE / (FUNDING_RATE_ONE + r)
/// ```
///
/// `r` is the PREDICTED rate for the current epoch (`MarkPriceUpdated.fundingRate`). A perp
/// trading at a premium has `r > 0`, and this backs that premium out — at settlement the premium
/// is what changes hands, so the ex-funding level is the estimate.
///
/// ⚠️ **The formula is OUR definition, not measured parity.** The `@markPrice` stream's `P` is
/// documented as "estimated settle price, only useful in the last hour before settlement", which is
/// a DELIVERY-contract field — a perpetual has no settlement — and the evidence base holds no
/// captured `markPrice` payload to say what a venue actually puts there. Do not cite this as
/// Binance behaviour.
///
/// # No division by zero, and no sign flip — structurally
///
/// `r` is clamped to ±[`MAX_FUNDING_RATE`] (±0.75%) by [`calc_funding_rate`], so the denominator
/// lives in `[992_500, 1_007_500]`: always positive, never zero, and never close to either. That is
/// a property of the clamp, so widening `MAX_FUNDING_RATE` past ±100% would break it — hence the
/// debug assertion rather than a silent trust.
#[inline]
pub fn calc_estimated_settle_price(mark_price: u64, funding_rate: i64) -> u64 {
    let denom = FUNDING_RATE_ONE as i128 + funding_rate as i128;
    debug_assert!(
        denom > 0,
        "estimated settle price: funding rate {funding_rate} inverted the denominator — the \
         ±MAX_FUNDING_RATE clamp is what keeps this positive"
    );
    if denom <= 0 {
        return mark_price;
    }
    let scaled = mark_price as u128 * FUNDING_RATE_ONE as u128;
    // Saturating, NOT checked: this feeds a LOG field on the oracle path, and that path also drives
    // the liquidation sweep. Reverting a price update over a display value would trade a real
    // failure for a cosmetic one. Only reachable at a mark within ~0.76% of `u64::MAX`, which is not
    // a market — so it is a debug assertion plus a floor, not a live branch.
    let out = scaled / denom as u128;
    debug_assert!(out <= u64::MAX as u128, "estimated settle price overflows u64");
    u64::try_from(out).unwrap_or(u64::MAX)
}

/// Funding payment (signed, quote units) accrued by a position between two
/// cumulative-funding-index checkpoints.
///
/// `index_delta = cumulative_funding_index_now - position.last_funding_index`,
/// where the per-market index accumulates `mark_price * funding_rate` at each
/// epoch boundary. The result is what should be ADDED to the wallet: positive =
/// credit (the position receives funding), negative = charge (it pays).
///
/// ```text
/// payment = floor( -(amount * index_delta * 10^QUOTE_DECIMALS)
///                  / (10^price_decimals * 10^base_decimals * FUNDING_RATE_ONE) )
///         = floor( -(amount * index_delta) / (10^price_decimals * 10^base_decimals) )
/// ```
///
/// A long (`amount > 0`) pays when the rate is positive (longs pay shorts); the
/// scaling matches `calc_value` so the payment is in 6-decimal quote units like
/// every other balance in the engine.
///
/// # Computed in the second form: the `10^6` pair is cancelled
///
/// `10^QUOTE_DECIMALS` (quote units) and `FUNDING_RATE_ONE` (the rate scale `index_delta` carries)
/// are both `10^6` (asserted at compile time below), so they cancel exactly, and the payment is
/// computed without them (owner decision 2026-11-20). Bit-identical on every input the first form
/// returned `Ok` for — `floor(−a·Δ·10^6 / (D·10^6)) == floor(−a·Δ / D)` — including the Q5 floor
/// below. `funding_payment_tests::cancelling_the_10e6_pair_is_bit_identical_wherever_the_old_form_was_ok`
/// pins the identity against a copy of the first form.
///
/// # TOTAL in `i128` (T2, D5-a): no `i64` limit, no product overflow
///
/// The payment is an `i128` and is not narrowed: a payment past `i64` used to be refused ("math:
/// funding payment exceeds i64"), and with it every settlement of the position — it is now settled
/// (or, for an ISOLATED silo it cannot land in, the caller decides: `perp_engine::risk::funding`).
/// When `amount · Δ` (or its negation) overflows `i128`, the payment is computed EXACTLY by
/// splitting the index delta on the denominator: with `Δ = q·D + r`, `0 ≤ r < D`,
///
/// ```text
/// floor(−a·Δ / D) = −a·q + floor(−a·r / D)          (−a·q is an integer)
/// ```
///
/// and `|a·r| < 2^63 · 10^18 < 2^123` on a listable market ([`MAX_MARKET_DECIMALS_SUM`]). The fast
/// path (the product fits) is the old computation verbatim, so it is bit-identical wherever the old
/// form returned `Ok`. What is left to refuse: a decimal field past 38 or a denominator past `i128`
/// (no listable market has either), and a payment within `2^63` of `i128`'s own range — about
/// `10^21` epochs of the largest rate away.
///
/// # Rounding: toward −∞, so funding can only BURN dust, never mint it
///
/// The exact amount is rarely a whole quote unit, and each position settles on its own touch,
/// so the two sides of an epoch are rounded separately. The signed payment is the FLOOR of the
/// exact value: a PAYER pays the ceiling of what it owes (rounds away from 0), a RECEIVER
/// receives the floor of what it is owed (rounds toward 0). An exact payment is unchanged and
/// zero stays zero. Each settlement is therefore off by less than one unit (`exact − 1 <
/// payment ≤ exact`), always against the position, and `payment(a) + payment(−a)` is `0` or
/// `−1`. Σ paid ≥ Σ received: the difference is dust left unattributed in USDC custody (custody
/// ≥ claims) — it is not routed to the insurance fund, since no single settlement can tell how
/// much of it is its own. (Truncating BOTH sides toward 0, the rule this replaced, let a payer
/// owing 0.6 pay 0 while a receiver owed 1.2 got 1: payers outnumbering receivers minted.)
///
/// Every reader of a position's pending or settled funding — the settlement itself, the views,
/// liquidation equity, ADL — goes through this one function (via
/// `perp_engine::risk::funding::pending_funding_of`), so they agree to the unit.
#[inline]
pub fn calc_funding_payment(
    amount: i64,
    index_delta: i128,
    base_decimals: u32,
    price_decimals: u32,
) -> Result<i128, PerpError> {
    let denominator = pow10_i128(price_decimals)?
        .checked_mul(pow10_i128(base_decimals)?)
        .ok_or_else(|| perp_overflow("math: funding payment denominator"))?;
    // `floor(−numerator / denominator)`. `div_euclid` is the floor ONLY for a positive divisor —
    // a negative one would round the other way without failing (`checked_div_euclid` refuses only
    // a zero divisor and `MIN / −1`) — so the sign is checked explicitly. The denominator is a
    // checked product of powers of ten, hence positive: the guard is unreachable, and with it in
    // place no division below can fail.
    if denominator <= 0 {
        return Err(perp_invariant_err("math: funding payment denominator is not positive"));
    }
    let a = i128::from(amount);
    // The fast path — the product and its negation fit: the old computation, bit-identical.
    if let Some(neg) = a.checked_mul(index_delta).and_then(i128::checked_neg) {
        return Ok(neg.div_euclid(denominator));
    }
    // `a·Δ` past `i128` (or exactly `i128::MIN`): split `Δ = q·D + r`, `0 ≤ r < D`, so
    // `floor(−a·Δ / D) = −a·q + floor(−a·r / D)` EXACTLY (`−a·q` is an integer). `|a·r| < 2^123`
    // on a listable market. The result is within `|a| ≤ 2^63` of `−a·q`, so an `Err` here means a
    // payment within `2^63` of `i128`'s range — never a settlement any market can accrue.
    let (q, r) = (index_delta.div_euclid(denominator), index_delta.rem_euclid(denominator));
    let head = a
        .checked_mul(q)
        .and_then(i128::checked_neg)
        .ok_or_else(|| perp_overflow("math: funding payment"))?;
    let tail = a
        .checked_mul(r)
        .and_then(i128::checked_neg)
        .ok_or_else(|| perp_overflow("math: funding payment"))?
        .div_euclid(denominator);
    head.checked_add(tail).ok_or_else(|| perp_overflow("math: funding payment"))
}

// `calc_funding_payment` cancels `10^QUOTE_DECIMALS` (numerator) against `FUNDING_RATE_ONE`
// (denominator): the two must stay equal, or the payment changes scale silently.
const _: () = assert!(
    10i128.pow(QUOTE_DECIMALS) == FUNDING_RATE_ONE as i128,
    "calc_funding_payment cancels 10^QUOTE_DECIMALS against FUNDING_RATE_ONE"
);

// ── Per-side resting-order aggregates (Binance `Bid` / `Ask`) ───────────────────────────────
//
// The flip-aware escrow reservation these primitives used to feed is GONE (derived-ooIM Phase 2):
// the open-order requirement is now derived on demand from `(N, Bid, Ask, L)` by
// [`open_order_margin`], so the only thing still needed off the order lists is each side's
// `(Σ qty, Σ margin notional)` — which IS `(·, Bid)` / `(·, Ask)`. The cover-prefix leg
// reconstruction (`side_leg_from_total`), the four-leg `max(S + B', B + S')` fold and their per-side
// helpers were deleted with the escrow; nothing computes an opening notional per side any more.

/// `(Σ amount, Σ` [`OrderEntry::margin_notional`]`)` over a side's order list — the ground-truth
/// fold the maintained `(total_*_qty, total_*_notional)` aggregates mirror.
///
/// The notional is at each entry's FROZEN [`assuming_price`](OrderEntry::assuming_price), not at its
/// limit price, so this is `Bid` on the buy side and `Ask` on the sell side outright — there is no
/// second basis and no re-pricing pass. Cold-rebuild / oracle helper; production maintains the
/// aggregates incrementally, so this full pass runs only on a cold first-touch or in a
/// `debug_assertions` check.
#[inline]
pub fn sum_side_totals(
    entries: impl Iterator<Item = OrderEntry>,
    base_decimals: u32,
    price_decimals: u32,
) -> Result<(u64, u64), PerpError> {
    let mut qty = 0u64;
    let mut notional = 0u64;
    for e in entries {
        qty = qty
            .checked_add(e.amount)
            .ok_or_else(|| perp_overflow("math: side total qty"))?;
        let v = e.margin_notional(base_decimals, price_decimals)?;
        notional = notional
            .checked_add(v)
            .ok_or_else(|| perp_overflow("math: side total notional"))?;
    }
    Ok((qty, notional))
}

#[cfg(test)]
mod bankruptcy_price_tests {
    use super::*;

    fn next(s: &mut u64) -> u64 {
        *s ^= *s << 13;
        *s ^= *s >> 7;
        *s ^= *s << 17;
        *s
    }

    /// For realistic longs AND shorts across many decimals/leverages, the bankruptcy
    /// price must satisfy `0 <= equity(P_b) <= dust` — i.e. closing the residual at
    /// `P_b` NEVER leaves the position insolvent (a fill AT `P_b` makes no bad debt), and
    /// `P_b` is tight (equity is within one PRICE unit's worth of the position above zero —
    /// about `calc_value(1, qty)`, not one quote unit — a conserving crumb, never a mint).
    #[test]
    fn bankruptcy_price_keeps_liquidated_equity_nonnegative_and_tight() {
        let mut s: u64 = 0xc0ffee_1234_5678;
        for _ in 0..20000 {
            let bd = (next(&mut s) % 5) as u32; // 0..=4
            let pd = (next(&mut s) % 5) as u32; // 0..=4
            let entry = (next(&mut s) % 10_000_000 + 1) as u64; // <= maxPrice (1e8)
            let qty = (next(&mut s) % 100_000 + 1) as u64;
            let lev = (next(&mut s) % 6 + 1) as i64; // 1..=6
            let notional = match calc_value(entry, qty, bd, pd) {
                Ok(v) if v > 0 && v <= i64::MAX as u64 => v as i64,
                _ => continue, // beyond realistic on-chain bounds (maxPrice/maxQuantity)
            };
            let margin = notional / lev;
            let is_long = next(&mut s) & 1 == 0;
            // Long: paid the notional (vq negative); short: received it (vq positive).
            let (amount, v_quote) = if is_long {
                (qty as i64, -notional)
            } else {
                (-(qty as i64), notional)
            };

            let p_b = calc_bankruptcy_price(amount, v_quote, margin, bd, pd).unwrap();
            // P_b == 0 is valid for a <=1x position (bankrupt only at price 0 => never
            // insolvent => never ADL'd). Only the equity invariant must hold.
            let eq = match calc_position_equity(p_b, amount, v_quote, margin, bd, pd) {
                Ok(e) => e,
                Err(_) => continue, // P_b*amount beyond i64 (unrealistic)
            };
            assert!(eq >= 0, "equity(P_b) < 0 => bad debt: eq={eq} P_b={p_b} amount={amount} vq={v_quote} m={margin} bd={bd} pd={pd}");
            // Tightness: equity at P_b is within one price sub-unit's worth of value.
            let one_tick = calc_value(1, qty, bd, pd).unwrap() as i64 + 2;
            assert!(eq <= one_tick, "equity(P_b) not tight: eq={eq} bound={one_tick} P_b={p_b}");
        }
    }

    #[test]
    fn bankruptcy_price_zero_amount_is_zero() {
        assert_eq!(calc_bankruptcy_price(0, -100, 10, 2, 2).unwrap(), 0);
    }

    // ── A funding DEBT (negative margin) ─────────────────────────────────────────────────────
    //
    // Funding lands on `margin` whole and may drive it below zero (the engine's `funding`
    // module). These pin `calc_bankruptcy_price` on that domain: TOTAL (never an `Err` — its
    // callers are the liquidation path and the oracle sweep, where an `Err` is a skipped and
    // quarantined candidate — T4; a panic before), and still
    // tight wherever a non-negative bankruptcy price exists. Market: `bd = 0`, `pd = 2`, so
    // `calc_value(p, q) = p · q · 1e4` exactly.

    /// A SHORT whose debt has outgrown its entry proceeds (`credit = vQuote + margin < 0`) is
    /// underwater at EVERY price — its equity `credit − |notional(P)|` only falls with `P` — so no
    /// non-negative bankruptcy price exists. It is `Ok(0)`, not the `Err("bankruptcy price exceeds
    /// u64")` it used to be: short 10 @ $100 (vQuote 1e9) carrying a 1.1e9 debt.
    #[test]
    fn a_short_whose_funding_debt_exceeds_its_entry_proceeds_has_bankruptcy_price_zero() {
        let (amount, vq, margin) = (-10i64, 1_000_000_000i64, -1_100_000_000i64);
        assert_eq!(calc_bankruptcy_price(amount, vq, margin, 0, 2).unwrap(), 0);
        // …and the reason is real: equity is negative at 0 and at every price above it.
        for p in [0u64, 1, 2, 10_000, 1_000_000] {
            assert!(calc_position_equity(p, amount, vq, margin, 0, 2).unwrap() < 0, "p = {p}");
        }
        assert_eq!(calc_position_equity(0, amount, vq, margin, 0, 2).unwrap(), -100_000_000);
        // One unit of debt past the proceeds is already the regime.
        assert_eq!(calc_bankruptcy_price(amount, vq, -1_000_000_001, 0, 2).unwrap(), 0);
    }

    /// The boundary, `credit == 0`: equity is exactly 0 at price 0 and negative above. `Ok(0)` — the
    /// one price that keeps it at zero — reached through the ordinary formula, not the debt guard.
    #[test]
    fn a_short_whose_funding_debt_exactly_eats_its_entry_proceeds_has_bankruptcy_price_zero() {
        let (amount, vq, margin) = (-10i64, 1_000_000_000i64, -1_000_000_000i64);
        assert_eq!(calc_bankruptcy_price(amount, vq, margin, 0, 2).unwrap(), 0);
        assert_eq!(calc_position_equity(0, amount, vq, margin, 0, 2).unwrap(), 0);
        assert!(calc_position_equity(1, amount, vq, margin, 0, 2).unwrap() < 0);
    }

    /// A LONG with a debt keeps a positive bankruptcy price — ABOVE its entry, by the debt spread
    /// over its size — and it is TIGHT: equity at `P_b` is ≥ 0 and at `P_b − 1` it is < 0. Long 10
    /// @ $100 (vQuote −1e9) with margin −50_000_001: `P_b = ceil(1_050_000_001 / 1e5) = 10_501`,
    /// equity there `1_050_100_000 − 1_050_000_001 = 99_999`, and at 10_500 exactly `−1`.
    #[test]
    fn a_long_with_a_funding_debt_has_a_tight_bankruptcy_price_above_entry() {
        let (amount, vq) = (10i64, -1_000_000_000i64);
        let entry = calc_entry_price(amount, vq, 0, 2).unwrap();
        assert_eq!(entry, 10_000);

        let margin = -50_000_001i64;
        let p_b = calc_bankruptcy_price(amount, vq, margin, 0, 2).unwrap();
        assert_eq!(p_b, 10_501);
        assert!(p_b > entry, "a debt lifts a long's bankruptcy price above its entry");
        assert_eq!(calc_position_equity(p_b, amount, vq, margin, 0, 2).unwrap(), 99_999);
        assert_eq!(calc_position_equity(p_b - 1, amount, vq, margin, 0, 2).unwrap(), -1);

        // Exactly divisible: the debt of 50M lands P_b on 10_500 with equity exactly 0.
        let p_b = calc_bankruptcy_price(amount, vq, -50_000_000, 0, 2).unwrap();
        assert_eq!(p_b, 10_500);
        assert_eq!(calc_position_equity(p_b, amount, vq, -50_000_000, 0, 2).unwrap(), 0);
        assert!(calc_position_equity(p_b - 1, amount, vq, -50_000_000, 0, 2).unwrap() < 0);
    }

    /// **A LONG whose zero-equity price is past every price its value can be computed at gets
    /// `u64::MAX`** (review 2026-11-21) — not the equity re-check's
    /// `Err("math: signed value exceeds i64")`, on the liquidation path the oracle sweep's panic.
    ///
    /// * The review's three positions: the largest the Q7 bound admits, bought at `maxPrice` (so
    ///   its value there is at most `i64::MAX`), with a funding debt of 1% of the cost past its
    ///   silo. Valued at `maxPrice` it is `Ok` and underwater; its credit is past `i64`.
    /// * The rounding edge, `(6, 0)`, 9,223,372 units: the largest price whose value fits is
    ///   1,000,000,003,995 (value 9,223,372,036,847,371,140). A credit of exactly minus that value
    ///   is bankrupt there; one unit more needs 1,000,000,003,996, worth
    ///   9,223,372,036,856,594,512 — past `i64` although the credit itself is not: `u64::MAX`.
    /// * Past `u64`, `(18, 0)`, one base unit: a credit of −18,446,744 is bankrupt at
    ///   18,446,744·10^12; −18,446,745 would need a price past `u64::MAX`: `u64::MAX`.
    /// * Unchanged: a SHORT is never saturated (its unrepresentable price is a SOLVENT one), and
    ///   past a listable decimals sum nothing is — `(10, 9)` refuses the review's first long.
    #[test]
    fn a_long_whose_credit_is_past_every_representable_value_gets_u64_max() {
        for (amount, vq, margin, bd, pd, max_price) in [
            (i64::MAX, -i64::MAX, -92_233_720_368_547_765i64, 18u32, 0u32, 1_000_000_000_000u64),
            (
                9_223_372,
                -9_223_372_000_000_000_000,
                -92_233_720_000_000_007,
                6,
                0,
                1_000_000_000_000,
            ),
            (
                9_223_372_036_854,
                -9_223_372_036_854_000_000,
                -92_233_720_368_540_001,
                9,
                9,
                1_000_000_000_000_000_000,
            ),
        ] {
            let at_max = calc_position_equity(max_price, amount, vq, margin, bd, pd).unwrap();
            assert!(at_max < 0, "({bd}, {pd}): underwater at maxPrice");
            assert!(vq as i128 + (margin as i128) < i64::MIN as i128, "({bd}, {pd})");
            let p_b = calc_bankruptcy_price(amount, vq, margin, bd, pd);
            assert_eq!(p_b.ok(), Some(u64::MAX), "({bd}, {pd})");
        }

        let a = 9_223_372i64;
        let fits = 9_223_372_036_847_371_140i64;
        assert_eq!(calc_value_i64(1_000_000_003_995, a, 6, 0).unwrap(), fits);
        assert!(calc_value_i64(1_000_000_003_996, a, 6, 0).is_err());
        assert_eq!(calc_bankruptcy_price(a, -fits, 0, 6, 0).unwrap(), 1_000_000_003_995);
        assert_eq!(calc_bankruptcy_price(a, -fits, -1, 6, 0).unwrap(), u64::MAX);
        assert_eq!(calc_bankruptcy_price(a, -i64::MAX, 0, 6, 0).unwrap(), u64::MAX);

        let p = 18_446_744_000_000_000_000u64;
        assert_eq!(calc_bankruptcy_price(1, -18_446_744, 0, 18, 0).unwrap(), p);
        assert_eq!(calc_bankruptcy_price(1, -18_446_745, 0, 18, 0).unwrap(), u64::MAX);

        let short = calc_bankruptcy_price(-1, i64::MAX, 0, 18, 0).unwrap_err();
        assert!(short.is_overflow(), "{short}");
        assert_eq!(short.to_string(), "arithmetic overflow (math: bankruptcy price)");
        let past = calc_bankruptcy_price(i64::MAX, -i64::MAX, -92_233_720_368_547_765, 10, 9);
        assert!(past.is_err(), "{past:?}");
    }

    /// The property, over random positions carrying a random funding debt, both sides, many
    /// decimals: never an `Err`; a short with `credit ≤ 0` gets 0; everything else gets a price at
    /// which equity is ≥ 0 and within one price unit's value of 0 — and, for a long, one unit
    /// BELOW which equity is < 0, i.e. the exact flip.
    /// The other state with no positive bankruptcy price: a LONG funded beyond its entry cost
    /// (`vQuote + margin > 0` — a ×1 long plus funding credits or added margin) is solvent at every
    /// price. It used to fall through to a negative price and a conversion `Err`; it gets 0.
    #[test]
    fn an_over_funded_long_has_bankruptcy_price_zero_not_an_error() {
        // 10 @ $100.00 (base 0, price 2): vQuote −1e9, margin 1.1e9 ⇒ credit +1e8.
        assert_eq!(calc_bankruptcy_price(10, -1_000_000_000, 1_100_000_000, 0, 2).unwrap(), 0);
        assert!(calc_position_equity(0, 10, -1_000_000_000, 1_100_000_000, 0, 2).unwrap() > 0);
        // Exactly funded (credit 0): equity is 0 at price 0, which is its bankruptcy price.
        assert_eq!(calc_bankruptcy_price(10, -1_000_000_000, 1_000_000_000, 0, 2).unwrap(), 0);
        // One unit short of it: the ordinary positive answer.
        assert_eq!(calc_bankruptcy_price(10, -1_000_000_000, 999_999_999, 0, 2).unwrap(), 1);
    }

    #[test]
    fn bankruptcy_price_is_total_and_tight_with_a_funding_debt() {
        let mut s: u64 = 0xdeb7_0ff0_0d5e_ed01;
        let (mut shorts_in_debt, mut checked) = (0u32, 0u32);
        for _ in 0..20_000 {
            let bd = (next(&mut s) % 5) as u32;
            let pd = (next(&mut s) % 5) as u32;
            let entry = next(&mut s) % 10_000_000 + 1;
            let qty = next(&mut s) % 100_000 + 1;
            let notional = match calc_value(entry, qty, bd, pd) {
                Ok(v) if v > 0 && v <= (i64::MAX / 4) as u64 => v as i64,
                _ => continue,
            };
            // A debt anywhere from a sliver to twice the notional.
            let margin = -((next(&mut s) % (2 * notional as u64)) as i64) - 1;
            let is_long = next(&mut s) & 1 == 0;
            let (amount, vq) = if is_long {
                (qty as i64, -notional)
            } else {
                (-(qty as i64), notional)
            };
            let p_b = calc_bankruptcy_price(amount, vq, margin, bd, pd)
                .expect("total on a funding debt");
            let eq = |p: u64| calc_position_equity(p, amount, vq, margin, bd, pd).ok();
            if !is_long && vq + margin <= 0 {
                shorts_in_debt += 1;
                assert_eq!(p_b, 0, "short with credit {} must get 0", vq + margin);
                continue;
            }
            let Some(at) = eq(p_b) else { continue };
            assert!(at >= 0, "equity(P_b) < 0: {at} P_b={p_b} a={amount} vq={vq} m={margin}");
            let one_unit = calc_value(1, qty, bd, pd).unwrap() as i64 + 2;
            assert!(at <= one_unit, "not tight: {at} > {one_unit} P_b={p_b}");
            if is_long {
                // A debt-laden long's `P_b` is ≥ 1 and is the exact flip: the ceil + upward nudge
                // land on the FIRST price with equity ≥ 0. (A short's floor-rounded `P_b` need not
                // be the last such price — flooring `calc_value` can leave one more unit solvent —
                // which is why tightness above is stated in value, as in the property test above.)
                assert!(p_b >= 1);
                if let Some(e) = eq(p_b - 1) {
                    assert!(e < 0, "P_b={p_b} is not the flip: equity one unit below is {e}");
                }
            }
            checked += 1;
        }
        assert!(shorts_in_debt > 1_000 && checked > 1_000, "{shorts_in_debt} / {checked}");
    }
}

/// [`calc_entry_price`] is the notional→price inverse of [`calc_value`], and it became
/// load-bearing when `PositionChanged` started publishing `entryPrice` (= `ACCOUNT_UPDATE.a.P[].ep`)
/// — it had no test coverage at all before that. These pin the two properties the event depends on:
/// the DECIMALS convention (the answer is a price in the market's `priceDecimals` scale, not quote
/// micro-units) and the flat case.
#[cfg(test)]
mod entry_price_tests {
    use super::*;

    /// Hand-computed, no round trip. Market: `base_decimals = 8`, `price_decimals = 9` (so 1 unit
    /// of price = 1e-9 dollars and 1 BTC = 1e8 base units), long 0.01 BTC bought at $100.
    ///
    ///   `calc_value(100e9, 1e6, 8, 9) = 100e9 · 1e6 · 1e6 / (1e9 · 1e8) = 1e6` quote units
    ///     ($1, since QUOTE_DECIMALS = 6) → `v_quote_balance = -1e6`
    ///   `calc_entry_price(1e6, -1e6, 8, 9) = 1e6 · 1e9 · 1e8 / (1e6 · 1e6) = 100e9`
    ///
    /// The answer is `100_000_000_000` — the SAME integer a `price` field on this ABI carries for
    /// $100 — and emphatically not `100_000_000` (the value in quote micro-units).
    #[test]
    fn entry_price_is_a_price_in_the_markets_price_scale() {
        let (bd, pd) = (8, 9);
        let price = 100_000_000_000u64; // $100 at price_decimals = 9
        let qty = 1_000_000u64; // 0.01 BTC at base_decimals = 8
        assert_eq!(calc_value(price, qty, bd, pd).unwrap(), 1_000_000);
        assert_eq!(
            calc_entry_price(qty as i64, -1_000_000, bd, pd).unwrap(),
            price
        );
    }

    /// The exact inverse property, both signs: for any `(price, qty)` whose notional is exact,
    /// `calc_entry_price(±qty, ∓calc_value(price, qty)) == price`. A short's `v_quote_balance` is
    /// POSITIVE (it received the quote) and `amount` negative, so the two sign flips cancel — the
    /// same entry price, which is what makes one helper serve both sides.
    #[test]
    fn entry_price_inverts_calc_value_for_both_signs() {
        for (bd, pd, price, qty) in [
            (8u32, 9u32, 100_000_000_000u64, 1_000_000u64), // $100, 0.01 BTC
            (8, 9, 250_000_000_000, 4_000_000),             // $250, 0.04 BTC
            (0, 2, 10_000, 10),                             // $100, 10 whole units
            (6, 6, 1_500_000, 2_000_000),                   // $1.5, 2 units
        ] {
            let notional = calc_value(price, qty, bd, pd).unwrap() as i64;
            assert_eq!(
                calc_entry_price(qty as i64, -notional, bd, pd).unwrap(),
                price,
                "long inverse failed for ({bd},{pd},{price},{qty})"
            );
            assert_eq!(
                calc_entry_price(-(qty as i64), notional, bd, pd).unwrap(),
                price,
                "short inverse failed for ({bd},{pd},{price},{qty})"
            );
        }
    }

    /// ROUNDING. `calc_value` FLOORS, so a `(price, qty)` whose exact notional is fractional in
    /// quote units loses that fraction, and inverting the floored notional lands BELOW the true
    /// price. This is not a bug to fix by rounding differently — it is the honest statement that
    /// the position genuinely paid the floored notional, and it is why `unrealizedProfit` is
    /// computed as `signedNotional + vQuoteBalance` rather than re-derived through this function
    /// (which would round a second time).
    ///
    /// `base_decimals = 8`, `price_decimals = 9`, qty = 3 base units (3e-8 BTC), price =
    /// `100_000_000_001` ($100.000000001):
    ///   exact notional = `100_000_000_001 · 3 · 1e6 / (1e9 · 1e8) = 3.00000000003` → floors to 3.
    ///   Inverting 3 gives `3 · 1e9 · 1e8 / (3 · 1e6) = 100e9` exactly — one sub-unit BELOW the
    ///   $100.000000001 that was quoted. The gap is bounded by one price sub-unit per base unit.
    #[test]
    fn entry_price_of_a_floored_notional_lands_one_sub_unit_low() {
        let (bd, pd) = (8u32, 9u32);
        let price = 100_000_000_001u64;
        let qty = 3u64;
        let notional = calc_value(price, qty, bd, pd).unwrap();
        assert_eq!(notional, 3, "calc_value floors 3.00000000003 to 3");
        let recovered = calc_entry_price(qty as i64, -(notional as i64), bd, pd).unwrap();
        assert_eq!(recovered, 100_000_000_000);
        assert!(
            recovered < price,
            "inverting a floored notional must never round UP past the price actually paid"
        );
    }

    /// A flat position has NO entry price: `P[].ep` must be `"0"`, and the early return is what
    /// delivers that instead of a division by zero.
    #[test]
    fn entry_price_of_a_flat_position_is_zero() {
        assert_eq!(calc_entry_price(0, 0, 8, 9).unwrap(), 0);
        // Even with a (transiently) non-zero vQuote — `amount == 0` is the whole test.
        assert_eq!(calc_entry_price(0, -1_000_000, 8, 9).unwrap(), 0);
    }
}

#[cfg(test)]
mod funding_payment_tests {
    use super::*;

    // amount=10 (base_decimals=0), mark=$100 (10000 @ price_decimals=2),
    // one epoch at rate 7500 (0.75%): index_delta = mark*rate = 75_000_000.
    // notional = $1000 = 1e9 quote units; funding = 1e9 * 0.0075 = 7_500_000.
    const DELTA_ONE_EPOCH: i128 = 10_000 * 7_500; // 75_000_000

    #[test]
    fn long_pays_funding_when_rate_positive() {
        // Long (amount > 0) pays → negative (debit).
        assert_eq!(
            calc_funding_payment(10, DELTA_ONE_EPOCH, 0, 2).unwrap(),
            -7_500_000
        );
    }

    #[test]
    fn short_receives_funding_when_rate_positive() {
        // Short (amount < 0) receives → positive (credit).
        assert_eq!(
            calc_funding_payment(-10, DELTA_ONE_EPOCH, 0, 2).unwrap(),
            7_500_000
        );
    }

    #[test]
    fn zero_position_pays_nothing() {
        assert_eq!(calc_funding_payment(0, DELTA_ONE_EPOCH, 0, 2).unwrap(), 0);
    }

    #[test]
    fn accrual_scales_linearly_across_epochs() {
        // Two epochs of accrued index → twice the payment.
        assert_eq!(
            calc_funding_payment(10, DELTA_ONE_EPOCH * 2, 0, 2).unwrap(),
            -15_000_000
        );
    }

    #[test]
    fn long_receives_when_rate_negative() {
        // Negative funding rate flips the direction: long receives.
        assert_eq!(
            calc_funding_payment(10, -DELTA_ONE_EPOCH, 0, 2).unwrap(),
            7_500_000
        );
    }

    // ── Rounding (review Q5, owner 2026-11-19): the signed payment is floor(exact) ──────────
    //
    // On `base_decimals = 3`, `price_decimals = 2` the payment is `−amount · Δ / 10^5`, so
    // `Δ = 60_000` makes one contract (0.001) owe exactly 0.6 quote units.
    const DELTA_0_6: i128 = 60_000;

    /// The review's example. Two longs of 1 owe 0.6 each and a short of −2 is owed 1.2. Each
    /// long pays 1 (the ceiling — truncation toward 0 made it 0) and the short receives 1 (the
    /// floor, as before): Σ = −1, one unit of dust burned. Truncating both sides gave
    /// `0 + 0 + 1 = +1`, one unit minted out of nothing.
    #[test]
    fn a_payer_rounds_away_from_zero_and_a_receiver_toward_it() {
        let long = calc_funding_payment(1, DELTA_0_6, 3, 2).unwrap();
        let short = calc_funding_payment(-2, DELTA_0_6, 3, 2).unwrap();
        assert_eq!(long, -1, "a long owing 0.6 pays 1 (was 0)");
        assert_eq!(short, 1, "a short owed 1.2 receives 1 (unchanged)");
        assert_eq!(2 * long + short, -1, "Σ burns one unit; the old rule minted one");
        // A receiver's sub-unit credit still rounds to nothing; a payer's never does.
        assert_eq!(calc_funding_payment(-1, DELTA_0_6, 3, 2).unwrap(), 0);
        assert_eq!(calc_funding_payment(1, 1, 3, 2).unwrap(), -1, "owes 0.00001, pays 1");
        assert_eq!(calc_funding_payment(-1, 1, 3, 2).unwrap(), 0);
        // Larger payers: −1.8 → −2, −3.0 → −3 (exact), −3.6 → −4.
        assert_eq!(calc_funding_payment(3, DELTA_0_6, 3, 2).unwrap(), -2);
        assert_eq!(calc_funding_payment(5, DELTA_0_6, 3, 2).unwrap(), -3);
        assert_eq!(calc_funding_payment(6, DELTA_0_6, 3, 2).unwrap(), -4);
        // And the mirrored receivers: 1.8 → 1, 3.0 → 3, 3.6 → 3.
        assert_eq!(calc_funding_payment(-3, DELTA_0_6, 3, 2).unwrap(), 1);
        assert_eq!(calc_funding_payment(-5, DELTA_0_6, 3, 2).unwrap(), 3);
        assert_eq!(calc_funding_payment(-6, DELTA_0_6, 3, 2).unwrap(), 3);
    }

    /// A payment that is a whole number of quote units is not rounded at all, either side.
    #[test]
    fn an_exact_payment_is_unchanged() {
        assert_eq!(calc_funding_payment(10, 100_000, 3, 2).unwrap(), -10);
        assert_eq!(calc_funding_payment(-10, 100_000, 3, 2).unwrap(), 10);
        assert_eq!(calc_funding_payment(10, -100_000, 3, 2).unwrap(), 10);
        assert_eq!(calc_funding_payment(-10, -100_000, 3, 2).unwrap(), -10);
        assert_eq!(calc_funding_payment(10, DELTA_ONE_EPOCH, 0, 2).unwrap(), -7_500_000);
    }

    #[test]
    fn zero_stays_zero() {
        assert_eq!(calc_funding_payment(0, DELTA_0_6, 3, 2).unwrap(), 0);
        assert_eq!(calc_funding_payment(7, 0, 3, 2).unwrap(), 0);
        assert_eq!(calc_funding_payment(-7, 0, 3, 2).unwrap(), 0);
        assert_eq!(calc_funding_payment(0, 0, 0, 0).unwrap(), 0);
    }

    /// The payment depends on the sign of `amount · Δ` only: flipping both signs changes
    /// nothing, flipping one turns a payer into a receiver — and a non-exact pair then nets to
    /// −1, an exact pair to 0.
    #[test]
    fn sign_symmetry() {
        for (a, d) in [(1, DELTA_0_6), (3, DELTA_0_6), (5, DELTA_0_6), (7, 12_345), (10, 100_000)] {
            let p = calc_funding_payment(a, d, 3, 2).unwrap();
            assert_eq!(calc_funding_payment(-a, -d, 3, 2).unwrap(), p, "({a}, {d})");
            let q = calc_funding_payment(-a, d, 3, 2).unwrap();
            assert_eq!(calc_funding_payment(a, -d, 3, 2).unwrap(), q, "({a}, {d})");
            let exact = (a as i128 * d) % 100_000 == 0;
            assert_eq!(p + q, if exact { 0 } else { -1 }, "({a}, {d})");
        }
    }

    /// There is no `i64` bound any more (T2, D5-a): the payment is an `i128`, returned EXACTLY on
    /// both sides of where `i64` used to refuse it. On `(base_decimals 0, price_decimals 1)` the
    /// payment is `floor(−amount · Δ / 10)`, so `5 · Δ` at `Δ = 2^64` is exactly `∓2^63` and one more
    /// unit of `Δ` adds 0.5:
    ///
    /// * a payer owing exactly `2^63` pays `i64::MIN`; owing `2^63 + 0.5` it pays `2^63 + 1` (was
    ///   "math: funding payment exceeds i64");
    /// * a receiver owed `2^63 − 0.5` receives `i64::MAX`; owed `2^63 + 0.5`, `2^63` (was refused).
    #[test]
    fn a_payment_past_i64_is_returned_exactly() {
        const TWO_64: i128 = 1 << 64;
        assert_eq!(calc_funding_payment(5, TWO_64, 0, 1).unwrap(), i128::from(i64::MIN));
        assert_eq!(calc_funding_payment(5, TWO_64 + 1, 0, 1).unwrap(), i128::from(i64::MIN) - 1);
        assert_eq!(calc_funding_payment(-5, TWO_64 - 1, 0, 1).unwrap(), i128::from(i64::MAX));
        assert_eq!(calc_funding_payment(-5, TWO_64 + 1, 0, 1).unwrap(), i128::from(i64::MAX) + 1);
        // The spec's pins (T2 E6), including the split path (the product past `i128`).
        let e20_7: i128 = 100_000_000_000_000_000_007;
        assert_eq!(
            calc_funding_payment(i64::MAX, e20_7, 9, 9).unwrap(),
            -922_337_203_685_477_580_765
        );
        assert!((i128::from(i64::MAX)).checked_mul(e20_7).is_none(), "the split path");
        assert_eq!(
            calc_funding_payment(i64::MAX, -e20_7, 9, 9).unwrap(),
            922_337_203_685_477_580_764
        );
        assert_eq!(
            calc_funding_payment(i64::MIN, e20_7, 9, 9).unwrap(),
            922_337_203_685_477_580_864
        );
        assert_eq!(calc_funding_payment(10, 100_000_000_000_000_000_000, 0, 2).unwrap(), -10i128.pow(19));
        assert_eq!(
            calc_funding_payment(2, -(1 << 126) + 1, 3, 2).unwrap(),
            1_701_411_834_604_692_317_316_873_037_158_841
        );
    }

    /// The overflow refusals left name their site (`perp_overflow`, T2) and stay clean rejects.
    #[test]
    fn overflow_is_still_a_perp_err() {
        // A payment past `i128` itself: the split's own refusal.
        let err = calc_funding_payment(i64::MAX, i128::MAX, 0, 0).unwrap_err();
        assert_eq!(err, perp_overflow("math: funding payment"));
        let err = calc_funding_payment(i64::MIN, i128::MAX, 0, 0).unwrap_err();
        assert_eq!(err, perp_overflow("math: funding payment"));
        let err = calc_funding_payment(1, 1, 20, 20).unwrap_err();
        assert_eq!(err, perp_overflow("math: funding payment denominator"));
        for err in [
            calc_funding_payment(i64::MAX, i128::MAX, 0, 0).unwrap_err(),
            calc_funding_payment(1, 1, 20, 20).unwrap_err(),
            calc_funding_payment(1, 1, 0, 39).unwrap_err(),
        ] {
            assert!(err.is_overflow(), "{err}");
            assert!(!err.to_string().contains("[INVARIANT]"), "{err}");
        }
    }

    /// Which refusal each overflow reports, in the function's order (T2) — pinned here because the
    /// harness mirror (perpdex-perf `margin_math.calcFundingPayment`) copies it:
    ///
    /// * the FIELDS first (38 is the last `10^n` that fits `i128`: `math: decimal exponent`), then
    ///   the denominator — both before the product is even formed;
    /// * the product `amount · Δ` is no refusal any more: past `i128` (or exactly `i128::MIN`, whose
    ///   negation does not fit) the split computes the payment exactly;
    /// * the only refusal of the split is a payment within `2^63` of `i128`'s range (`math: funding
    ///   payment`).
    ///
    /// Before T2 the product came first (`numerator overflow` even with a field past 38), and
    /// `(−2^62, 2^66)`, `(2, −2^126)` and `(−2, 2^126)` at `(3, 2)` were refused: they are `Ok` now.
    #[test]
    fn the_overflow_refusals_in_order() {
        let says = |r: Result<i128, PerpError>, site: &str| {
            let err = r.unwrap_err();
            assert!(err.is_overflow(), "{site}: {err}");
            assert_eq!(err, perp_overflow(site), "{site}");
        };
        const EXP: &str = "math: decimal exponent";
        const DEN: &str = "math: funding payment denominator";
        // A field past 38, whatever the product: the field's refusal, first.
        says(calc_funding_payment(i64::MAX, i128::MAX, 0, 39), EXP);
        says(calc_funding_payment(1 << 62, 1 << 66, 0, 39), EXP);
        says(calc_funding_payment(1, 1, 0, 39), EXP);
        // 38 fits.
        assert_eq!(calc_funding_payment(1, 1, 0, 38).unwrap(), -1);
        assert_eq!(calc_funding_payment(1, 1, 38, 0).unwrap(), -1);
        // Then the denominator (`10^40`), still before the product.
        says(calc_funding_payment(1 << 62, 1 << 66, 20, 20), DEN);
        says(calc_funding_payment(2, -(1 << 126), 20, 20), DEN);
        // The product past `i128`: exact, through the split. `−(−2^62 · 2^66) = 2^128`.
        assert_eq!(
            calc_funding_payment(-(1 << 62), 1 << 66, 3, 2).unwrap(),
            3_402_823_669_209_384_634_633_746_074_317_682
        );
        // A product of exactly `i128::MIN` (its negation does not fit): exact too.
        for (a, d) in [(2, -(1i128 << 126)), (-2, 1 << 126)] {
            assert_eq!(
                calc_funding_payment(a, d, 3, 2).unwrap(),
                1_701_411_834_604_692_317_316_873_037_158_841,
                "({a}, {d})"
            );
        }
        // One unit inside it, the fast path: `2^127 − 2` over `10^5`.
        assert_eq!(
            calc_funding_payment(2, -(1 << 126) + 1, 3, 2).unwrap(),
            1_701_411_834_604_692_317_316_873_037_158_841
        );
        // A payment past `i128`: the split's refusal.
        says(calc_funding_payment(i64::MAX, i128::MAX, 0, 0), "math: funding payment");
        says(calc_funding_payment(i64::MIN, i128::MIN, 0, 0), "math: funding payment");
    }

    /// Deterministic xorshift (no rng dependency in this crate).
    fn next(s: &mut u64) -> u64 {
        *s ^= *s << 13;
        *s ^= *s >> 7;
        *s ^= *s << 17;
        *s
    }

    /// The exact rational's denominator, `10^pd · 10^bd · FUNDING_RATE_ONE`:
    /// `exact = −amount · Δ · 10^QUOTE_DECIMALS / den`.
    fn den(bd: u32, pd: u32) -> i128 {
        10i128.pow(pd) * 10i128.pow(bd) * FUNDING_RATE_ONE as i128
    }

    /// **Property, over many `(amount, Δ, base_decimals, price_decimals)`**: with
    /// `exact = −amount · Δ · 10^6 / den` (a rational),
    ///
    /// * `payment ≤ exact` and `exact − payment < 1` — the floor, never in the position's favour;
    /// * `payment(a) + payment(−a) ∈ {0, −1}` — `0` exactly when the payment is exact;
    /// * against the old rule (truncation toward 0): equal for a receiver or an exact payment,
    ///   one unit more for a non-exact payer — and never less;
    /// * always `Ok`, past `i64` included (T2: the payment is `i128`).
    ///
    /// Inequalities are checked multiplied through by `den > 0`, in `i128`; magnitudes are
    /// drawn on a log scale so small, sub-unit and `i64`-edge payments all occur.
    #[test]
    fn property_the_payment_is_the_floor_of_the_exact_value() {
        let mut s = 0x9E37_79B9_7F4A_7C15u64;
        let (mut exact_seen, mut payer_rounded, mut receiver_rounded, mut past_i64) = (0, 0, 0, 0u32);
        for _ in 0..200_000 {
            let bd = (next(&mut s) % 9) as u32;
            let pd = (next(&mut s) % 9) as u32;
            // |amount| < 2^(k+1) for k in 0..40, |Δ| < 2^(j+1) for j in 0..56: the numerator
            // `amount · Δ · 10^6` stays below 2^117 — no numerator overflow in this sweep.
            let a_mag = (next(&mut s) >> (64 - 1 - (next(&mut s) % 40))) as i64;
            let d_mag = (next(&mut s) >> (64 - 1 - (next(&mut s) % 56))) as i128;
            let a = if next(&mut s) & 1 == 0 { a_mag } else { -a_mag };
            let d = if next(&mut s) & 1 == 0 { d_mag } else { -d_mag };
            let den = den(bd, pd);
            let neg_num = -(a as i128 * d * 1_000_000); // `exact · den`

            // Independent floor / trunc of `neg_num / den` (den > 0).
            let trunc = neg_num / den;
            let is_exact = neg_num % den == 0;
            let floor = if !is_exact && neg_num < 0 { trunc - 1 } else { trunc };

            let p = calc_funding_payment(a, d, bd, pd)
                .unwrap_or_else(|e| panic!("({a}, {d}, {bd}, {pd}): {e}"));
            assert_eq!(p, floor, "({a}, {d}, {bd}, {pd})");
            assert!(p * den <= neg_num, "payment above exact: ({a}, {d}, {bd}, {pd})");
            assert!(neg_num - p * den < den, "off by ≥ 1: ({a}, {d}, {bd}, {pd})");
            // Old rule: truncation toward 0.
            if is_exact {
                exact_seen += 1;
                assert_eq!(p, trunc);
            } else if neg_num < 0 {
                payer_rounded += 1;
                assert_eq!(p, trunc - 1, "a non-exact payer pays one unit more");
            } else {
                receiver_rounded += 1;
                assert_eq!(p, trunc, "a receiver is unchanged");
            }
            // Past `i64`: returned (T2), where the `i64` form refused.
            past_i64 += i64::try_from(p).is_err() as u32;
            let m = calc_funding_payment(-a, d, bd, pd).unwrap();
            assert_eq!(
                p + m,
                if is_exact { 0 } else { -1 },
                "payment(a) + payment(−a): ({a}, {d}, {bd}, {pd})"
            );
        }
        // The sweep really exercised every branch.
        assert!(exact_seen > 1_000, "exact: {exact_seen}");
        assert!(payer_rounded > 10_000, "payer: {payer_rounded}");
        assert!(receiver_rounded > 10_000, "receiver: {receiver_rounded}");
        assert!(past_i64 > 100, "past i64: {past_i64}");
    }

    /// The formula before the `10^6` pair was cancelled (owner decision 2026-11-20), verbatim: the
    /// reference [`calc_funding_payment`] must equal wherever this returns `Ok`.
    fn old_calc_funding_payment(
        amount: i64,
        index_delta: i128,
        base_decimals: u32,
        price_decimals: u32,
    ) -> Result<i64, PerpError> {
        let numerator = (amount as i128)
            .checked_mul(index_delta)
            .and_then(|v| v.checked_mul(pow10_i128(QUOTE_DECIMALS).ok()?))
            .ok_or_else(|| perp_err("math: funding payment numerator overflow"))?;
        let denominator = pow10_i128(price_decimals)?
            .checked_mul(pow10_i128(base_decimals)?)
            .and_then(|v| v.checked_mul(FUNDING_RATE_ONE as i128))
            .ok_or_else(|| perp_err("math: funding payment denominator overflow"))?;
        if denominator <= 0 {
            return Err(perp_invariant_err("math: funding payment denominator is not positive"));
        }
        let payment = numerator
            .checked_neg()
            .ok_or_else(|| perp_err("math: funding payment numerator overflow"))?
            .div_euclid(denominator);
        i64::try_from(payment).map_err(|_| perp_err("math: funding payment exceeds i64"))
    }

    /// `floor(−amount · Δ / 10^sum)` from the MAGNITUDE `|amount| · |Δ|` in `U256` (exact for every
    /// input: `< 2^190`), `None` when the floor is past `i128`: a third, independent derivation.
    fn wide_floor(amount: i64, delta: i128, sum: u32) -> Option<i128> {
        use primitives::U256;
        let m = U256::from(amount.unsigned_abs()) * U256::from(delta.unsigned_abs());
        let d = U256::from(10u8).pow(U256::from(sum));
        let negative = (amount < 0) != (delta < 0) && !m.is_zero();
        // −amount·Δ is ≤ 0 when amount·Δ ≥ 0: floor(−m / d) = −ceil(m / d).
        if negative {
            i128::try_from(u128::try_from(m / d).ok()?).ok()
        } else {
            let c = u128::try_from(m.div_ceil(d)).ok()?;
            if c == 1u128 << 127 {
                Some(i128::MIN)
            } else {
                i128::try_from(c).ok()?.checked_neg()
            }
        }
    }

    /// Cancelling the `10^6` pair changes no result the old form produced, and the `i128` form (T2)
    /// returns the exact floor wherever the old one refused. Over every split of every decimals sum
    /// `0..=32` (the listable `0..=18` and the old `19..=32`) and a grid of amounts and index moves —
    /// both signs, every magnitude from 0 to the type's edge, fixed and xorshift-drawn:
    ///
    /// * wherever the old form returned `Ok` the new one returns the SAME value;
    /// * wherever the old one refused — its numerator, or a payment past `i64` — and the new one
    ///   does not, the new value is the floor the `U256` reference derives;
    /// * at a listable sum the new form refuses ONLY a payment past `i128` or within `2^63` of it
    ///   (the split's own bound), with "math: funding payment" — never a product overflow.
    #[test]
    fn cancelling_the_10e6_pair_is_bit_identical_wherever_the_old_form_was_ok() {
        let mut amounts: Vec<i64> = vec![0, i64::MIN, i64::MIN + 1, i64::MAX, i64::MAX - 1];
        let mut deltas: Vec<i128> = vec![0, i128::MIN, i128::MIN + 1, i128::MAX, i128::MAX - 1];
        for k in 0..=18 {
            let t = 10i64.pow(k);
            let odd = 3 * (t / 2) + 7;
            amounts.extend([t, -t, t + 1, -(t + 1), t - 1, -(t - 1), odd, -odd]);
        }
        for k in 0..=38 {
            let t = 10i128.pow(k);
            deltas.extend([t, -t, t + 1, -(t + 1), t - 1, -(t - 1), t / 3 + 1, -(t / 3 + 1)]);
        }
        let mut s = 0xD1B5_4A32_D192_ED03u64;
        for _ in 0..100 {
            let bits = (next(&mut s) % 64) as u32;
            let a = (next(&mut s) >> (63 - bits.min(62))) as i64;
            amounts.push(if next(&mut s) & 1 == 0 { a } else { -a });
            let bits = (next(&mut s) % 127) as u32;
            let hi = next(&mut s) as u128;
            let lo = next(&mut s) as u128;
            let d = (((hi << 64) | lo) >> (127 - bits)) as i128;
            deltas.push(if next(&mut s) & 1 == 0 { d } else { -d });
        }
        // The split's bound: a payment within `2^63` of `i128`'s range may be refused.
        let near_edge = |w: Option<i128>| w.is_none_or(|w| w.unsigned_abs() > (i128::MAX as u128) - (1 << 63));
        let (mut same, mut same_past_18) = (0u64, 0u64);
        let (mut window, mut past_i64, mut refused) = (0u64, 0u64, 0u64);
        for sum in 0..=32u32 {
            // The formula sees `10^pd · 10^bd` only: the full grid on one split, a sample on the
            // others.
            let splits = crate::math::decimals_sum_bound_tests::splits(sum);
            for (n, (bd, pd)) in splits.into_iter().enumerate() {
                for (i, &a) in amounts.iter().enumerate() {
                    for (j, &d) in deltas.iter().enumerate() {
                        if n > 0 && (i + j) % 16 != 0 {
                            continue;
                        }
                        let new = calc_funding_payment(a, d, bd, pd);
                        match old_calc_funding_payment(a, d, bd, pd) {
                            Ok(old) => {
                                assert_eq!(
                                    new.as_ref().ok(),
                                    Some(&i128::from(old)),
                                    "({a}, {d}, {bd}, {pd})"
                                );
                                same += 1;
                                same_past_18 += (sum > MAX_MARKET_DECIMALS_SUM) as u64;
                            }
                            Err(old) => {
                                if let Ok(p) = new {
                                    assert_eq!(Some(p), wide_floor(a, d, sum), "({a}, {d}, {bd}, {pd}): old {old}");
                                    if sum <= MAX_MARKET_DECIMALS_SUM {
                                        window += 1;
                                        past_i64 += i64::try_from(p).is_err() as u64;
                                    }
                                }
                            }
                        }
                        if sum <= MAX_MARKET_DECIMALS_SUM {
                            let w = wide_floor(a, d, sum);
                            match calc_funding_payment(a, d, bd, pd) {
                                Ok(p) => assert_eq!(Some(p), w, "({a}, {d}, {bd}, {pd})"),
                                Err(e) => {
                                    assert_eq!(e, perp_overflow("math: funding payment"), "({a}, {d}, {bd}, {pd})");
                                    assert!(near_edge(w), "({a}, {d}, {bd}, {pd}): refused {w:?}");
                                    refused += 1;
                                }
                            }
                        }
                    }
                }
            }
        }
        // Non-vacuous: millions of equal results, half a million at sums only the old bound listed;
        // the window the `i128` form opens is real at a listable sum, past `i64` included; refusals
        // (payments past `i128`) still occur.
        assert!(same > 1_000_000 && same_past_18 > 500_000, "{same} / {same_past_18}");
        assert!(window > 10_000, "window: {window}");
        assert!(past_i64 > 10_000, "past i64: {past_i64}");
        assert!(refused > 1_000, "refused: {refused}");
    }
}

/// [`MAX_MARKET_DECIMALS_SUM`] = 18 (owner decision 2026-11-20). The compile-time block next to it
/// proves each row of its table from the integer types; these pin the same rows on the functions
/// themselves — at the bound, on the widest operands the types allow, and past it, where each row
/// breaks.
#[cfg(test)]
mod decimals_sum_bound_tests {
    use super::*;

    /// The pairs with each field `<= 18` summing to `sum`: both extreme splits and the even one.
    pub(super) fn splits(sum: u32) -> Vec<(u32, u32)> {
        let hi = sum.min(18);
        let mut v = vec![(hi, sum - hi), (sum - hi, hi), (sum / 2, sum - sum / 2)];
        v.sort_unstable();
        v.dedup();
        v
    }

    /// `r` is exactly the arithmetic-overflow reject of `site` (`perp_overflow`, T2).
    fn says<T: core::fmt::Debug>(r: &Result<T, PerpError>, site: &str) -> bool {
        matches!(r, Err(e) if e.is_overflow() && *e == perp_overflow(site))
    }

    /// The largest `|amount|` the Q7 bound admits at `price` on a market of decimals sum
    /// `sum >= 6`: `price · |amount| · 10^6 < (i64::MAX + 1) · 10^sum`, i.e. the value floors to
    /// `<= i64::MAX`.
    pub(super) fn q7_max_amount(price: u64, sum: u32) -> i64 {
        let cap = (1u128 << 63) * 10u128.pow(sum - 6) - 1;
        i64::try_from(cap / price as u128).unwrap_or(i64::MAX)
    }

    /// The bankruptcy price's numerator `−(vQuote + margin) · 10^sum` is the only scaled product
    /// sized by TWO `i64`s (`|credit| <= 2^64`), and the bound is where it stops being total. At
    /// every pair up to 18 even the widest credits — a long's `i64::MIN + i64::MIN`, a short's
    /// `i64::MAX + i64::MAX` — get past it, and the function decides them itself: such a credit is
    /// past `i64`, so the LONG is underwater at every price its value can be computed at and gets
    /// `u64::MAX` (review 2026-11-21), the SHORT (solvent below a price past `u64`, never insolvent
    /// at a mark ADL could see) is refused by the price's `u64` or the equity re-check's `i64`. At
    /// every pair summing to 19 the same inputs are the numerator's own overflow — for the long an
    /// `Err` where 18 answers. And the largest position the Q7 bound admits, bought at the market's
    /// ceiling with no margin, is bankrupt exactly at that ceiling.
    #[test]
    fn the_bound_is_the_bankruptcy_price_numerators_i128_edge() {
        assert_eq!(MAX_MARKET_DECIMALS_SUM, 18);
        const OVERFLOW: &str = "math: bankruptcy price numerator";
        let widest = [
            (1, i64::MIN, i64::MIN),
            (i64::MAX, i64::MIN, i64::MIN),
            (-1, i64::MAX, i64::MAX),
            (i64::MIN + 1, i64::MAX, i64::MAX),
        ];
        for sum in 0..=MAX_MARKET_DECIMALS_SUM {
            for (bd, pd) in splits(sum) {
                for (a, vq, m) in widest {
                    let r = calc_bankruptcy_price(a, vq, m, bd, pd);
                    if a > 0 {
                        assert_eq!(r.as_ref().ok(), Some(&u64::MAX), "({bd}, {pd}) a {a}");
                    } else {
                        assert!(r.is_err() && !says(&r, OVERFLOW), "({bd}, {pd}) a {a}: {r:?}");
                    }
                }
            }
        }
        for (bd, pd) in splits(MAX_MARKET_DECIMALS_SUM + 1) {
            for (a, vq, m) in widest {
                let r = calc_bankruptcy_price(a, vq, m, bd, pd);
                assert!(says(&r, OVERFLOW), "({bd}, {pd}) a {a}: {r:?}");
            }
        }
        // The Q7-largest position at the ceiling `max_price`, both sides, three splits of 18:
        // `(18, 0)` at $10^12 is `i64::MAX` base units worth exactly `i64::MAX`.
        for (bd, pd, max_price, amount) in [
            (18, 0, 1_000_000_000_000u64, i64::MAX),
            (9, 9, 1_000_000_000_000_000_000, 9_223_372_036_854),
            (0, 18, 9_000_000_000_000_000_000, 1_024_819_115_206),
        ] {
            assert_eq!(q7_max_amount(max_price, bd + pd), amount, "({bd}, {pd})");
            assert!(position_value_fits_i64(max_price, amount, bd, pd));
            if amount < i64::MAX {
                assert!(!position_value_fits_i64(max_price, amount + 1, bd, pd), "({bd}, {pd})");
            }
            let v = calc_value(max_price, amount as u64, bd, pd).unwrap() as i64;
            assert_eq!(calc_bankruptcy_price(amount, -v, 0, bd, pd).unwrap(), max_price);
            assert_eq!(calc_bankruptcy_price(-amount, v, 0, bd, pd).unwrap(), max_price);
            assert_eq!(calc_entry_price(amount, -v, bd, pd).unwrap(), max_price);
        }
    }

    /// Exact `floor(p · q · 10^6 / 10^sum)` in `u128`, or `None` past `u128` (`p · q` itself always
    /// fits: two `u64`s).
    fn exact_value(p: u64, q: u64, sum: u32) -> Option<u128> {
        let m = p as u128 * q as u128;
        if sum >= 6 {
            Some(m / 10u128.pow(sum - 6))
        } else {
            m.checked_mul(10u128.pow(6 - sum))
        }
    }

    fn grid_u64() -> Vec<u64> {
        let mut v = vec![0, 1, 2, 3, 7, 9, u64::MAX, u64::MAX - 1, i64::MAX as u64, 1 << 63];
        for k in 1..=19 {
            let t = 10u64.pow(k);
            v.extend([t - 1, t, t + 1, t / 3 * 2 + 1]);
        }
        for k in [31, 40, 48, 53, 60, 62] {
            v.push(1u64 << k);
        }
        v
    }

    fn grid_i64() -> Vec<i64> {
        let mut v = vec![i64::MIN, i64::MIN + 1];
        for x in grid_u64() {
            if let Ok(x) = i64::try_from(x) {
                v.extend([x, -x]);
            }
        }
        v
    }

    /// The other three rows, on every split of every sum up to 18 and the widest operands: a
    /// numerator overflow is never the first refusal — [`calc_value`]'s and [`calc_value_i64`]'s
    /// only where the exact value is past `u64` / `i64` anyway (checked against an exact `u128`
    /// reference, which every `Ok` also matches), [`calc_entry_price`]'s never at all. At a sum of
    /// 20 each has an input in range that its numerator refuses: the windows the bound closes.
    #[test]
    fn at_the_bound_no_scaled_numerator_is_the_first_refusal() {
        let (prices, qtys) = (grid_u64(), grid_i64());
        let (mut value_overflows, mut signed_overflows) = (0u32, 0u32);
        for sum in 0..=MAX_MARKET_DECIMALS_SUM {
            for (bd, pd) in splits(sum) {
                for &p in &prices {
                    for &q in &qtys {
                        let mag = q.unsigned_abs();
                        let exact = exact_value(p, mag, sum);
                        let at = format!("({bd}, {pd}) {p} {q}");
                        // calc_value
                        match calc_value(p, mag, bd, pd) {
                            Ok(v) => assert_eq!(Some(v as u128), exact, "{at}"),
                            Err(e) => {
                                let past = exact.is_none_or(|x| x > u64::MAX as u128);
                                assert!(past, "{at}: {e}");
                                let numerator = e == perp_overflow("math: value numerator");
                                value_overflows += numerator as u32;
                            }
                        }
                        // calc_value_i64 (truncates toward 0: the magnitude is `exact`)
                        match calc_value_i64(p, q, bd, pd) {
                            Ok(v) => assert_eq!(Some(v.unsigned_abs() as u128), exact, "{at}"),
                            Err(e) => {
                                let edge = if q < 0 { 1u128 << 63 } else { i64::MAX as u128 };
                                assert!(exact.is_none_or(|x| x > edge), "{at}: {e}");
                                let numerator = e == perp_overflow("math: signed value numerator");
                                signed_overflows += numerator as u32;
                            }
                        }
                        // calc_entry_price: `−vQuote · 10^sum`, at the widest `vQuote` of each sign
                        for vq in [i64::MIN, i64::MAX] {
                            let r = calc_entry_price(q, vq, bd, pd);
                            let numerator = says(&r, "math: entry price numerator");
                            assert!(!numerator, "{at} {vq}: {r:?}");
                        }
                    }
                }
            }
        }
        // The sweep reached both numerator overflows (each past range, as asserted above).
        assert!(value_overflows > 100, "{value_overflows}");
        assert!(signed_overflows > 100, "{signed_overflows}");

        // At 20, `(10, 10)`: each numerator refuses an input whose result is in range.
        let (bd, pd) = (10, 10);
        // 5·10^4 units at $10^8: worth 5·10^18 µUSDC (fits u64 and i64), numerator 5·10^38.
        let (p, q) = (1_000_000_000_000_000_000u64, 500_000_000_000_000u64);
        assert_eq!(exact_value(p, q, 20), Some(5_000_000_000_000_000_000));
        const SIGNED: &str = "math: signed value numerator";
        assert!(says(&calc_value(p, q, bd, pd), "math: value numerator"));
        assert!(says(&calc_value_i64(p, q as i64, bd, pd), SIGNED));
        assert!(says(&calc_value_i64(p, -(q as i64), bd, pd), SIGNED));
        // A long of ≈ 922,337 units bought for `i64::MAX` µUSDC, at $10^7 a unit (raw 10^17):
        // numerator 9.2·10^38. One decimal less, at 19, it fits.
        let r = calc_entry_price(9_223_372_036_854_775, -i64::MAX, bd, pd);
        assert!(says(&r, "math: entry price numerator"), "{r:?}");
        assert!(calc_entry_price(9_223_372_036_854_775, -i64::MAX, 9, 10).is_ok());
    }
}

#[cfg(test)]
mod funding_rate_tests {
    use super::*;

    /// Binance's rule with our bounds, all in ppm (1e6 = 100 %), written out by hand
    /// (engine-v39 `fees-funding.md` §5a):
    ///
    /// ```text
    /// F = clamp(P + clamp(I − P, −500, +500), −7_500, +7_500)
    /// ```
    ///
    /// Literal expectations only. The engine tests call it either against itself or at `P = 0`
    /// inside the inner band, where no sign or bound error shows.
    #[test]
    fn the_funding_rate_matches_the_hand_computed_table() {
        // (avg premium P, interest I, F)
        let table: &[(i128, i64, i64)] = &[
            (0, 0, 0),
            (0, 100, 100),          // no premium: F = I
            (300, 0, 0),            // |I − P| = 300 ≤ 500: F = P + (I − P) = I
            (300, 100, 100),        // I − P = −200, inside the band: F = I
            (-300, 0, 0),           // I − P = +300: F = I
            (600, 100, 100),        // I − P = −500, exactly the lower bound: F = I
            (601, 100, 101),        // I − P = −501 → −500: F = 601 − 500
            (-400, 100, 100),       // I − P = +500, exactly the upper bound: F = I
            (-401, 100, 99),        // I − P = +501 → +500: F = −401 + 500
            (2_000, 100, 1_500),    // −1_900 → −500: F = 2_000 − 500
            (-2_000, 100, -1_500),  // +2_100 → +500: F = −2_000 + 500
            (3_000, 100, 2_500),    // −2_900 → −500
            (8_000, 0, 7_500),      // 8_000 − 500 = 7_500: exactly the cap
            (8_001, 0, 7_500),      // 7_501 → capped
            (10_000, 100, 7_500),   // 9_500 → capped
            (-8_001, 0, -7_500),    // −7_501 → capped
            (-10_000, 100, -7_500), // −9_500 → capped
        ];
        for &(p, i, f) in table {
            assert_eq!(calc_funding_rate(p, i), f, "calc_funding_rate(P = {p}, I = {i})");
        }
    }

    /// T2 D4-a: the rate is TOTAL — no input wraps (release) or panics (debug) — and still exact.
    /// The first row is probe K: `interestRate = i64::MIN` at `P = 1` used to wrap `I − P` in a
    /// release build to `i64::MAX`, clamped to `+500`, for a rate of `+501` instead of `−499`; a
    /// debug build panicked. The rest are the extremes of both operands, each far outside the bands
    /// on a known side.
    #[test]
    fn the_funding_rate_cannot_wrap() {
        let table: &[(i128, i64, i64)] = &[
            (1, i64::MIN, -499),                     // probe K: I − P → −500, F = 1 − 500
            (i128::from(i64::MAX), 500, 7_500),      // I − P → −500, F = i64::MAX − 500 → cap
            (i128::from(i64::MAX), -500, 7_500),     // the same with a negative I
            (i128::from(i64::MIN), 500, -7_500),     // I − P → +500, F = i64::MIN + 500 → floor
            (1 << 70, 0, 7_500),                     // a premium past i64 (TP-pi's cap)
            (-1_000_000, 500, -7_500),               // the lowest reachable premium sample
            (i128::MAX, i64::MIN, 7_500),            // I − P saturates at i128::MIN → −500
            (i128::MIN, i64::MAX, -7_500),           // I − P saturates at i128::MAX → +500
            (i128::MAX, i64::MAX, 7_500),            // P + c saturates at i128::MAX
            (i128::MIN, i64::MIN, -7_500),           // P + c saturates at i128::MIN
            (0, i64::MAX, 500),                      // |I| past the band at P = 0: F = ±500
            (0, i64::MIN, -500),
        ];
        for &(p, i, f) in table {
            assert_eq!(calc_funding_rate(p, i), f, "calc_funding_rate(P = {p}, I = {i})");
        }
        // Wherever the old `i64` form did not overflow, the result is bit-identical.
        let old = |p: i64, i: i64| -> Option<i64> {
            let d = i.checked_sub(p)?.clamp(CLAMP_LOWER_BOUND, CLAMP_UPPER_BOUND);
            Some(p.checked_add(d)?.clamp(MIN_FUNDING_RATE, MAX_FUNDING_RATE))
        };
        let edges = [i64::MIN, i64::MIN + 1, -8_001, -7_500, -501, -500, -1, 0, 1, 500, 501, 7_500];
        let edges: Vec<i64> =
            edges.iter().flat_map(|&e| [e, e.checked_neg().unwrap_or(i64::MAX)]).collect();
        for &p in &edges {
            for &i in &edges {
                if let Some(want) = old(p, i) {
                    assert_eq!(calc_funding_rate(i128::from(p), i), want, "P = {p}, I = {i}");
                }
            }
        }
    }
}

#[cfg(test)]
mod mark_band_bounds_tests {
    use super::{mark_band_bounds, DEFAULT_PRICE_BAND_BPS};

    #[test]
    fn unset_mark_disables_band() {
        // mark == 0: cannot evaluate a band -> (MAX, 0) = no bound either way.
        assert_eq!(mark_band_bounds(0, 1_000), (u128::MAX, 0));
        assert_eq!(mark_band_bounds(0, 0), (u128::MAX, 0));
    }

    #[test]
    fn zero_bps_uses_default_ten_percent() {
        assert_eq!(DEFAULT_PRICE_BAND_BPS, 1_000);
        // mark 100 -> [90, 110].
        assert_eq!(mark_band_bounds(100, 0), (110, 90));
    }

    #[test]
    fn configured_bps_is_used_verbatim() {
        // 500 bps = +-5%. mark 100 -> [95, 105].
        assert_eq!(mark_band_bounds(100, 500), (105, 95));
    }

    #[test]
    fn large_bps_widens_lower_bound_to_zero() {
        // bps >= 10_000: lower clamps to 0; upper still grows with bps.
        assert_eq!(mark_band_bounds(100, 10_000), (200, 0));
        let (upper, lower) = mark_band_bounds(100, 1_000_000);
        assert_eq!(lower, 0);
        assert_eq!(upper, 100 * (10_000 + 1_000_000) / 10_000);
    }

    /// v44 V2a: the ABI's valid range is 0 or [100, 5_000], and at its widest both edges exist:
    /// `⌊mark/2⌋` below and `⌊mark × 1.5⌋` above, for every mark of at least 2 raw units.
    #[test]
    fn the_widest_valid_band_keeps_both_edges() {
        use super::{MAX_PRICE_BAND_BPS, MIN_PRICE_BAND_BPS};
        assert_eq!((MIN_PRICE_BAND_BPS, MAX_PRICE_BAND_BPS), (100, 5_000));
        const { assert!(DEFAULT_PRICE_BAND_BPS >= MIN_PRICE_BAND_BPS) };
        const { assert!(DEFAULT_PRICE_BAND_BPS <= MAX_PRICE_BAND_BPS) };
        assert_eq!(mark_band_bounds(100, MIN_PRICE_BAND_BPS), (101, 99));
        assert_eq!(mark_band_bounds(100, MAX_PRICE_BAND_BPS), (150, 50));
        assert_eq!(mark_band_bounds(2, MAX_PRICE_BAND_BPS), (3, 1));
        assert_eq!(mark_band_bounds(3, MAX_PRICE_BAND_BPS), (4, 1));
        for mark in [2u64, 3, 7, 101, 99_999, 1 << 40, u64::MAX] {
            let (upper, lower) = mark_band_bounds(mark, MAX_PRICE_BAND_BPS);
            let m = u128::from(mark);
            assert_eq!(lower, m / 2, "mark {mark}");
            assert_eq!(upper, m * 3 / 2, "mark {mark}");
            assert!(lower > 0, "mark {mark}: the lower edge exists");
        }
    }

    /// v44 V4 (spec Q25 / Q26): a new market's minimum order notional is 10 USDC and the setter's
    /// cap 100_000 USDC, both in quote units (6 decimals).
    #[test]
    fn the_min_notional_default_and_cap_are_pinned() {
        use super::{DEFAULT_MIN_NOTIONAL, MAX_MIN_NOTIONAL, QUOTE_DECIMALS};
        assert_eq!(QUOTE_DECIMALS, 6);
        assert_eq!(DEFAULT_MIN_NOTIONAL, 10 * 10u64.pow(QUOTE_DECIMALS));
        assert_eq!(MAX_MIN_NOTIONAL, 100_000 * 10u64.pow(QUOTE_DECIMALS));
        const { assert!(DEFAULT_MIN_NOTIONAL <= MAX_MIN_NOTIONAL) };
        // A minimum at the cap is representable as a notional `calc_value` can produce.
        assert!(MAX_MIN_NOTIONAL < i64::MAX as u64);
    }

    #[test]
    fn no_overflow_at_extremes() {
        // huge mark * huge bps must saturate, not panic.
        let (upper, lower) = mark_band_bounds(u64::MAX, u32::MAX);
        assert_eq!(lower, 0);
        assert!(upper > 0);
    }

    fn market(mark_price: u64, price_band_bps: u32, max_price: u64) -> crate::types::Market {
        crate::types::Market {
            market_id: 1,
            base_decimals: 0,
            price_decimals: 2,
            tick_size: 1,
            step_size: 1,
            min_quantity: 1,
            max_quantity: 1_000_000,
            max_price,
            price_update_interval: 15,
            status: 0,
            funding_interval: 0,
            interest_rate: 0,
            liquidation_fee_rate_bps: 0,
            price_band_bps,
            mark_price,
            tiers: crate::types::MarginTiers::default(),
            basis_mode: 0,
            deferred_work: 0,
            cumulative_funding_index: 0,
            maker_fee_ppm: 0,
            taker_fee_ppm: 0,
            min_notional: 0,
            mark_ts: 0,
        }
    }

    /// The market band is the mark band with its upper edge held at `maxPrice`: unchanged below it
    /// (the normal case), cut at it when the band reaches past it — a wide band, an unset mark, or
    /// a stored mark an `updateMarket` left above a lowered `maxPrice` (the lower edge then sits
    /// above the upper one, and nothing is in band until the next oracle update).
    #[test]
    fn the_market_band_never_reaches_above_max_price() {
        use super::market_band_bounds;
        assert_eq!(market_band_bounds(&market(100, 0, 1_000)), (110, 90));
        assert_eq!(market_band_bounds(&market(100, 0, 105)), (105, 90));
        assert_eq!(market_band_bounds(&market(100, 1_000_000, 150)), (150, 0));
        assert_eq!(market_band_bounds(&market(0, 0, 150)), (150, 0));
        assert_eq!(market_band_bounds(&market(200, 0, 150)), (150, 180));
    }

    /// The position bound at `max(maxPrice, mark)`, at its edge on both sides, and its saturation:
    /// `i64::MIN`'s magnitude and a value past `u64` are both out, never a panic.
    #[test]
    fn the_position_bound_is_the_i64_value_at_the_ceiling() {
        use super::{calc_value, position_fits_market, position_value_fits_i64};
        let m = market(100, 0, 900_000_000);
        let per_contract = calc_value(900_000_000, 1, 0, 2).unwrap();
        let edge = (i64::MAX as u64 / per_contract) as i64;
        for a in [edge, -edge, 0] {
            assert!(position_fits_market(&m, 100, a), "{a}");
        }
        for a in [edge + 1, -(edge + 1), i64::MAX, i64::MIN] {
            assert!(!position_fits_market(&m, 100, a), "{a}");
        }
        assert!(!position_fits_market(&m, 1_800_000_000, edge), "a mark above maxPrice lifts it");
        assert!(position_value_fits_i64(1, i64::MAX, 0, 6));
        assert!(!position_value_fits_i64(u64::MAX, i64::MAX, 0, 0), "past u64: out, no panic");
    }
}

// ── Margin tiers ──────────────────────────────────────────────────────────────

#[cfg(test)]
mod margin_tier_tests {
    use super::*;
    use crate::types::{MarginTier, MarginTiers, DEFAULT_MAX_LEVERAGE};

    fn table(rows: &[(u64, u32)]) -> MarginTiers {
        let v: Vec<MarginTier> = rows
            .iter()
            .map(|&(lower_bound_notional, max_leverage)| MarginTier {
                lower_bound_notional,
                max_leverage,
                maint_margin_rate_ppm: 0,
            })
            .collect();
        MarginTiers::from_tiers(&v).expect("valid tier count")
    }

    /// Deterministic xorshift (no rng dependency in this crate).
    fn next(s: &mut u64) -> u64 {
        *s ^= *s << 13;
        *s ^= *s >> 7;
        *s ^= *s << 17;
        *s
    }

    /// v1 BEHAVIOUR-PRESERVATION PROOF: the default single tier `{0, 3}` has
    /// `mmr = 1/(2*3) = 1/6`, i.e. exactly the deleted `MAINTENANCE_MARGIN_DENOMINATOR`.
    /// Every reachable notional must reproduce the old `notional / 6` byte for byte.
    #[test]
    fn single_default_tier_is_notional_over_six() {
        let t = MarginTiers::default();
        assert_eq!(t.as_slice(), table(&[(0, 3)]).as_slice());

        assert_eq!(maintenance_margin(&t, 0).unwrap(), 0);
        for n in 0..5_000i64 {
            assert_eq!(maintenance_margin(&t, n).unwrap(), n / 6, "n={n}");
        }
        // Dense sweep across the magnitude range, plus the i64 extremes.
        let mut s: u64 = 0x51ed_270b_d772_1e6f;
        for _ in 0..20_000 {
            let n = (next(&mut s) % (i64::MAX as u64 / 2)) as i64;
            assert_eq!(maintenance_margin(&t, n).unwrap(), n / 6, "n={n}");
        }
        for n in [
            i64::MAX,
            i64::MAX - 1,
            i64::MAX - 2,
            i64::MAX - 3,
            i64::MAX - 4,
            i64::MAX - 5,
            i64::MAX / 6,
            1_000_000_000_000_000_000,
        ] {
            assert_eq!(maintenance_margin(&t, n).unwrap(), n / 6, "n={n}");
        }
    }

    /// THE LOAD-BEARING TEST. At a tier boundary the two adjacent tiers' rules must agree
    /// EXACTLY: the requirement at `B_n` computed from the full table must equal the
    /// requirement at `B_n` computed from the table truncated just before tier `n` (i.e.
    /// still under the previous tier's rule). Any +1 step here liquidates a healthy
    /// position on a negligible size increase — deterministically, on every node.
    ///
    /// This test FAILS on the spec's literal subtractive recursion (a single floored
    /// `⌊B*(mmr_n - mmr_{n-1})⌋` deduction) and PASSES on the slice form. That is its
    /// entire purpose — see [`maintenance_margin`]'s doc comment.
    #[test]
    fn tier_boundaries_are_continuous() {
        // Exhaustive small 2-tier grid.
        for l0 in 2u32..=8 {
            for l1 in 1u32..l0 {
                for b in 1u64..=400 {
                    let full = table(&[(0, l0), (b, l1)]);
                    let truncated = table(&[(0, l0)]);
                    assert_eq!(
                        maintenance_margin(&full, b as i64).unwrap(),
                        maintenance_margin(&truncated, b as i64).unwrap(),
                        "discontinuity at 2-tier boundary l0={l0} l1={l1} b={b}"
                    );
                }
            }
        }

        // Randomised 3..=8-tier tables, checked at EVERY boundary.
        let mut s: u64 = 0x9e37_79b9_7f4a_7c15;
        for _ in 0..4_000 {
            let n_tiers = 3 + (next(&mut s) % 6) as usize; // 3..=8
            let mut rows: Vec<(u64, u32)> = Vec::with_capacity(n_tiers);
            let mut bound = 0u64;
            let mut lev = 1 + (next(&mut s) % 100) as u32;
            rows.push((0, lev));
            for _ in 1..n_tiers {
                // Strictly increasing bounds spanning several magnitudes.
                bound += 1 + next(&mut s) % 10_000_000_000;
                // Non-increasing leverage.
                lev = 1 + next(&mut s) as u32 % lev;
                rows.push((bound, lev));
            }
            let full = table(&rows);
            for k in 1..rows.len() {
                let b = rows[k].0 as i64;
                let truncated = table(&rows[..k]);
                assert_eq!(
                    maintenance_margin(&full, b).unwrap(),
                    maintenance_margin(&truncated, b).unwrap(),
                    "discontinuity at boundary {k} of {rows:?}"
                );
            }
        }
    }

    /// The exact counter-example the slice form exists for: at the boundary of
    /// `[{0,3},{50e9,2}]` the previous tier's rule gives 8_333_333_333 (= 50e9/6) while the
    /// spec's literal recursion gives 8_333_333_334 — a +1 step in the
    /// liquidate-a-healthy-position direction.
    #[test]
    fn documented_counter_example_stays_on_the_slice_value() {
        let b: i64 = 50_000_000_000;
        let full = table(&[(0, 3), (b as u64, 2)]);
        assert_eq!(maintenance_margin(&full, b).unwrap(), 8_333_333_333);
        assert_eq!(maintenance_margin(&table(&[(0, 3)]), b).unwrap(), 8_333_333_333);

        // What the spec's literal recursion produces, spelled out so the divergence is
        // visible in the source and nobody "fixes" the implementation back to it:
        //   notional*mmr(1) - deduction(1),  deduction(1) = floor(B * (mmr(1) - mmr(0)))
        //                                                 = floor(B * (1/4 - 1/6)) = floor(B/12)
        let literal = b as i128 / 4 - b as i128 / 12;
        assert_eq!(
            literal, 8_333_333_334,
            "the literal recursion is the +1 the slice form exists to avoid"
        );
    }

    /// Maintenance margin must never decrease as the position grows — otherwise a trader
    /// could shed a requirement by adding size.
    #[test]
    fn maintenance_margin_is_monotone_in_notional() {
        let tables = [
            table(&[(0, 3)]),
            table(&[(0, 3), (1_000, 2), (5_000, 1)]),
            table(&[(0, 100), (7, 50), (13, 9), (101, 3), (1_000_003, 1)]),
            table(&[
                (0, 20),
                (1_000_000, 10),
                (5_000_000, 5),
                (25_000_000, 4),
                (100_000_000, 3),
                (500_000_000, 2),
                (2_500_000_000, 1),
                (10_000_000_000, 1),
            ]),
        ];
        for t in &tables {
            let mut prev = 0i64;
            for n in 0..30_000i64 {
                let mm = maintenance_margin(t, n).unwrap();
                assert!(mm >= prev, "mm dropped at n={n} in {t:?}");
                prev = mm;
            }
            // And across the boundaries at scale.
            let mut prev = maintenance_margin(t, 0).unwrap();
            let mut n = 0i64;
            while n < 12_000_000_000 {
                n += 999_331;
                let mm = maintenance_margin(t, n).unwrap();
                assert!(mm >= prev, "mm dropped at n={n} in {t:?}");
                prev = mm;
            }
        }
    }

    // ── Explicit maintenance-rate column ───────────────────────────────────

    const USD: u64 = 1_000_000;

    /// `(lower_bound, max_leverage, maint_margin_rate_ppm)` rows.
    fn rated(rows: &[(u64, u32, u32)]) -> MarginTiers {
        let v: Vec<MarginTier> = rows
            .iter()
            .map(
                |&(lower_bound_notional, max_leverage, maint_margin_rate_ppm)| MarginTier {
                    lower_bound_notional,
                    max_leverage,
                    maint_margin_rate_ppm,
                },
            )
            .collect();
        MarginTiers::from_tiers(&v).expect("valid tier count")
    }

    /// Binance BTCUSDT `leverageBracket` (the 10-bracket table of the cross-margin research; the 3x
    /// bracket's 15% was read off an image — re-check before loading it live). `(floor $, lev, ppm)`.
    const BTCUSDT: [(u64, u32, u32); 10] = [
        (0, 125, 4_000),
        (50_000, 100, 5_000),
        (250_000, 50, 10_000),
        (3_000_000, 20, 25_000),
        (15_000_000, 10, 50_000),
        (30_000_000, 5, 100_000),
        (80_000_000, 4, 125_000),
        (100_000_000, 3, 150_000),
        (200_000_000, 2, 250_000),
        (300_000_000, 1, 500_000),
    ];
    /// Binance's published `cum` column for it, USDT.
    const BTCUSDT_CUM: [u64; 10] = [
        0,
        50,
        1_300,
        46_300,
        421_300,
        1_921_300,
        3_921_300,
        6_421_300,
        26_421_300,
        101_421_300,
    ];

    fn btcusdt() -> MarginTiers {
        let rows: Vec<(u64, u32, u32)> = BTCUSDT.iter().map(|&(f, l, r)| (f * USD, l, r)).collect();
        rated(&rows)
    }

    /// `cum` is Binance's: `leverage_brackets` reproduces the published column, the recursion
    /// `cum_n = cum_{n−1} + floor_n·(MMR_n − MMR_{n−1})` holds row by row, the table passes both
    /// validation predicates, and `notionalCap` is the next floor (unbounded last).
    #[test]
    fn binance_btcusdt_brackets_reproduce_the_published_cum() {
        let t = btcusdt();
        let b = leverage_brackets(&t);
        assert_eq!(b.len(), 10);
        for (i, row) in b.iter().enumerate() {
            assert_eq!(row.notional_floor, BTCUSDT[i].0 * USD);
            assert_eq!(row.initial_leverage, BTCUSDT[i].1);
            assert_eq!(
                row.maint_margin_rate_ppm, BTCUSDT[i].2,
                "explicit = effective"
            );
            assert_eq!(row.cum, BTCUSDT_CUM[i] * USD, "cum of bracket {}", i + 1);
            let cap = BTCUSDT.get(i + 1).map_or(u64::MAX, |n| n.0 * USD);
            assert_eq!(row.notional_cap, cap);
            if i > 0 {
                let step = (BTCUSDT[i].0 * USD) as u128 * (BTCUSDT[i].2 - BTCUSDT[i - 1].2) as u128
                    / MMR_PPM_ONE as u128;
                assert_eq!(
                    row.cum as u128,
                    b[i - 1].cum as u128 + step,
                    "recursion at bracket {}",
                    i + 1
                );
                assert!(tier_mmr_not_above(&t.as_slice()[i - 1], &t.as_slice()[i]));
            }
            assert!(tier_mmr_below_initial(&t.as_slice()[i]));
        }
    }

    /// Binance BTCUSDT `leverageBracket` as `GET /fapi/v1/leverageBracket` returned it on
    /// 2026-10-14 (internal-docs `misc/evidence/binance-run21-upnl.json`, request 11):
    /// `(notionalFloor $, initialLeverage, maintMarginRatio ppm, cum $, notionalCap $)`, row for
    /// row. Twelve brackets, 150x first, the 3x bracket's 15% confirmed, a FINITE last cap.
    const BTCUSDT_LIVE: [(u64, u32, u32, u64, u64); 12] = [
        (0, 150, 4_000, 0, 300_000),
        (300_000, 100, 5_000, 300, 800_000),
        (800_000, 75, 6_500, 1_500, 3_000_000),
        (3_000_000, 50, 10_000, 12_000, 12_000_000),
        (12_000_000, 25, 20_000, 132_000, 70_000_000),
        (70_000_000, 20, 25_000, 482_000, 100_000_000),
        (100_000_000, 10, 50_000, 2_982_000, 230_000_000),
        (230_000_000, 5, 100_000, 14_482_000, 480_000_000),
        (480_000_000, 4, 125_000, 26_482_000, 600_000_000),
        (600_000_000, 3, 150_000, 41_482_000, 800_000_000),
        (800_000_000, 2, 250_000, 121_482_000, 1_200_000_000),
        (1_200_000_000, 1, 500_000, 421_482_000, 1_800_000_000),
    ];

    /// Binance's CURRENT BTCUSDT table, loaded with its last `notionalCap`, IS Binance's
    /// `leverageBracket` response: every row's floor, leverage, rate, `cum` and `notionalCap`
    /// (the last one the finite $1.8B), and it passes both validation predicates.
    #[test]
    fn binance_live_btcusdt_brackets_reproduce_the_response() {
        let rows: Vec<(u64, u32, u32)> =
            BTCUSDT_LIVE.iter().map(|&(f, l, r, _, _)| (f * USD, l, r)).collect();
        let t = rated(&rows).with_notional_cap(1_800_000_000 * USD);
        let b = leverage_brackets(&t);
        assert_eq!(b.len(), 12);
        for (i, (row, live)) in b.iter().zip(BTCUSDT_LIVE).enumerate() {
            let (floor, lev, mmr, cum, cap) = live;
            assert_eq!(
                (
                    row.notional_floor,
                    row.initial_leverage,
                    row.maint_margin_rate_ppm,
                    row.cum,
                    row.notional_cap
                ),
                (floor * USD, lev, mmr, cum * USD, cap * USD),
                "bracket {}",
                i + 1
            );
            assert!(tier_mmr_below_initial(&t.as_slice()[i]));
            if i > 0 {
                assert!(tier_mmr_not_above(&t.as_slice()[i - 1], &t.as_slice()[i]));
            }
        }
        // getSymbolConfig's inverse at the extremes: 150x up to $300k, 1x up to the cap.
        assert_eq!(max_notional_for_leverage(&t, 150), 300_000 * USD);
        assert_eq!(max_notional_for_leverage(&t, 1), 1_800_000_000 * USD);
    }

    /// Binance's `MM = N·MMR − cum` against the engine's slice form on the BTCUSDT table: EXACT at
    /// whole-dollar notionals in every bracket (hand values), and on random notionals the engine is
    /// never above the formula and below it by under one quote unit (only the partial slice is
    /// floored — every crossed band is a whole-dollar multiple of a ppm rate).
    #[test]
    fn binance_mm_formula_matches_the_slice_form_on_btcusdt() {
        let t = btcusdt();
        // (notional $, N·MMR − cum $), one or more per bracket plus every boundary.
        for (n, mm) in [
            (10_000u64, 40u64),
            (50_000, 200),
            (100_000, 450),
            (250_000, 1_200),
            (1_000_000, 8_700),
            (3_000_000, 28_700),
            (10_000_000, 203_700),
            (15_000_000, 328_700),
            (20_000_000, 578_700),
            (50_000_000, 3_078_700),
            (90_000_000, 7_328_700),
            (150_000_000, 16_078_700),
            (250_000_000, 36_078_700),
            (400_000_000, 98_578_700),
        ] {
            assert_eq!(
                maintenance_margin(&t, (n * USD) as i64).unwrap(),
                (mm * USD) as i64,
                "N = ${n}"
            );
        }

        let b = leverage_brackets(&t);
        let mut s: u64 = 0x2545_f491_4f6c_dd1d;
        for _ in 0..20_000 {
            // Spread over ~0..$600M, with a heavy share near the bracket floors.
            let n = match next(&mut s) % 3 {
                0 => next(&mut s) % (600_000_000 * USD),
                _ => {
                    let f = BTCUSDT[(next(&mut s) % 10) as usize].0 * USD;
                    f + next(&mut s) % 1_000_000 - f.min(500_000)
                }
            };
            let k = b.iter().rposition(|r| r.notional_floor <= n).unwrap();
            // In ppm·quote units, exactly: N·MMR − cum·1e6.
            let formula = n as i128 * b[k].maint_margin_rate_ppm as i128
                - b[k].cum as i128 * MMR_PPM_ONE as i128;
            let mm = maintenance_margin(&t, n as i64).unwrap() as i128 * MMR_PPM_ONE as i128;
            assert!(mm <= formula, "engine above Binance at N={n}");
            assert!(
                formula - mm < MMR_PPM_ONE as i128,
                "residue >= 1 unit at N={n}"
            );
        }
    }

    /// An explicit column that EQUALS the derived rate computes exactly what the zero column does —
    /// at every notional, on every tier mix. Uses the BTCUSDT leverages, which (except 3x, whose
    /// `1/6` is not a whole ppm) all divide 500_000: there Binance's rate IS our derived one.
    #[test]
    fn an_explicit_column_equal_to_the_derived_rate_changes_nothing() {
        let levs: Vec<(u64, u32)> = BTCUSDT
            .iter()
            .filter(|r| r.1 != 3)
            .map(|r| (r.0 * USD, r.1))
            .collect();
        let derived = rated(&levs.iter().map(|&(f, l)| (f, l, 0)).collect::<Vec<_>>());
        let explicit = rated(
            &levs
                .iter()
                .map(|&(f, l)| (f, l, (MMR_PPM_ONE / 2) / l))
                .collect::<Vec<_>>(),
        );
        // ... and every alternating mix of the two.
        let mixed = rated(
            &levs
                .iter()
                .enumerate()
                .map(|(i, &(f, l))| (f, l, if i % 2 == 0 { 0 } else { (MMR_PPM_ONE / 2) / l }))
                .collect::<Vec<_>>(),
        );
        assert_eq!(leverage_brackets(&derived), leverage_brackets(&explicit));
        assert_eq!(leverage_brackets(&derived), leverage_brackets(&mixed));

        let mut probe: Vec<i64> = vec![0, 1, 2, 199, 200, 201, i64::MAX];
        for &(f, _) in &levs {
            let f = f as i64;
            probe.extend([f - 1, f, f + 1, f + 7_777]);
        }
        let mut s: u64 = 0xdead_beef_cafe_f00d;
        for _ in 0..20_000 {
            probe.push((next(&mut s) % (2 * 300_000_000 * USD)) as i64);
        }
        for n in probe {
            let d = maintenance_margin(&derived, n).unwrap();
            assert_eq!(
                d,
                maintenance_margin(&explicit, n).unwrap(),
                "explicit N={n}"
            );
            assert_eq!(d, maintenance_margin(&mixed, n).unwrap(), "mixed N={n}");
        }
        // And the default single tier (column 0) is still `n / 6`, byte for byte.
        let d = MarginTiers::default();
        assert_eq!(d.as_slice()[0].maint_margin_rate_ppm, 0);
        for n in [0i64, 5, 6, 7, 1_000_003, i64::MAX] {
            assert_eq!(maintenance_margin(&d, n).unwrap(), n / 6);
        }
    }

    /// Random VALID explicit/mixed tables, up to MAX_MARGIN_TIERS = 16 rows: the slice form stays
    /// continuous at every boundary and monotone in notional, and the engine is never above the
    /// `leverage_brackets` formula. This is `tier_boundaries_are_continuous` and
    /// `maintenance_margin_is_monotone_in_notional` with the rate column populated.
    #[test]
    fn explicit_rate_tables_stay_continuous_monotone_and_under_the_formula() {
        let mut s: u64 = 0x0123_4567_89ab_cdef;
        for _ in 0..3_000 {
            let n_tiers = 1 + (next(&mut s) % crate::types::MAX_MARGIN_TIERS as u64) as usize;
            let mut rows: Vec<MarginTier> = Vec::with_capacity(n_tiers);
            let mut bound = 0u64;
            let mut lev = 1 + (next(&mut s) % 125) as u32;
            for i in 0..n_tiers {
                if i > 0 {
                    bound += 1 + next(&mut s) % 10_000_000_000;
                    lev = 1 + next(&mut s) as u32 % lev;
                }
                // Highest admissible explicit rate (m·L < 1e6) and the lowest that does not fall
                // below the previous tier's effective rate.
                let top = (MMR_PPM_ONE - 1) / lev;
                let floor = rows.last().map_or(1, effective_mmr_ppm).max(1);
                assert!(
                    floor <= top,
                    "generator: no admissible rate {rows:?} lev={lev}"
                );
                let derived = MarginTier {
                    lower_bound_notional: bound,
                    max_leverage: lev,
                    maint_margin_rate_ppm: 0,
                };
                let use_derived = next(&mut s).is_multiple_of(3)
                    && rows.last().is_none_or(|p| tier_mmr_not_above(p, &derived));
                rows.push(MarginTier {
                    maint_margin_rate_ppm: if use_derived {
                        0
                    } else {
                        floor + (next(&mut s) % (top - floor + 1) as u64) as u32
                    },
                    ..derived
                });
            }
            // The generator only builds what setMarginTiers admits.
            assert!(rows.iter().all(tier_mmr_below_initial), "{rows:?}");
            assert!(
                rows.windows(2).all(|w| tier_mmr_not_above(&w[0], &w[1])),
                "{rows:?}"
            );

            let full = MarginTiers::from_tiers(&rows).unwrap();
            for k in 1..rows.len() {
                let b = rows[k].lower_bound_notional as i64;
                let truncated = MarginTiers::from_tiers(&rows[..k]).unwrap();
                assert_eq!(
                    maintenance_margin(&full, b).unwrap(),
                    maintenance_margin(&truncated, b).unwrap(),
                    "discontinuity at boundary {k} of {rows:?}"
                );
            }

            let brackets = leverage_brackets(&full);
            let top_bound = rows.last().unwrap().lower_bound_notional;
            let mut prev = 0i64;
            let mut n = 0u64;
            for _ in 0..64 {
                n += next(&mut s) % (top_bound / 32 + 1_000);
                let mm = maintenance_margin(&full, n as i64).unwrap();
                assert!(mm >= prev, "mm dropped at n={n} in {rows:?}");
                prev = mm;
                let k = brackets
                    .iter()
                    .rposition(|r| r.notional_floor <= n)
                    .unwrap();
                let formula = n as i128 * brackets[k].maint_margin_rate_ppm as i128
                    - brackets[k].cum as i128 * MMR_PPM_ONE as i128;
                assert!(
                    mm as i128 * MMR_PPM_ONE as i128 <= formula,
                    "engine above N·MMR − cum at n={n} in {rows:?}"
                );
            }
        }
    }

    /// The exact-fraction predicates and the reported rounding, on the cases that decide them.
    #[test]
    fn rate_predicates_compare_exactly_and_report_derived_rates_rounded_up() {
        let t = |lev: u32, ppm: u32| MarginTier {
            lower_bound_notional: 0,
            max_leverage: lev,
            maint_margin_rate_ppm: ppm,
        };
        // IM > MM: explicit `ppm · L < 1e6`, equality refused; derived always passes.
        assert!(tier_mmr_below_initial(&t(4, 249_999)));
        assert!(!tier_mmr_below_initial(&t(4, 250_000)));
        assert!(tier_mmr_below_initial(&t(1, 999_999)));
        assert!(!tier_mmr_below_initial(&t(1, 1_000_000)));
        assert!(!tier_mmr_below_initial(&t(125, 8_000)));
        assert!(tier_mmr_below_initial(&t(125, 7_999)));
        for lev in 1..=125 {
            assert!(tier_mmr_below_initial(&t(lev, 0)), "derived at {lev}x");
        }
        // Derived 3x is 166_666.67 ppm: 166_666 is below it, 166_667 above — no rounding.
        assert!(!tier_mmr_not_above(&t(3, 0), &t(2, 166_666)));
        assert!(tier_mmr_not_above(&t(3, 0), &t(2, 166_667)));
        assert!(tier_mmr_not_above(&t(3, 166_666), &t(3, 0)));
        assert!(!tier_mmr_not_above(&t(3, 166_667), &t(3, 0)));
        // Derived vs derived follows leverage; equal explicit rates are admitted.
        assert!(tier_mmr_not_above(&t(3, 0), &t(2, 0)));
        assert!(!tier_mmr_not_above(&t(2, 0), &t(3, 0)));
        assert!(tier_mmr_not_above(&t(5, 100_000), &t(4, 100_000)));
        // Reported effective rate: explicit verbatim, derived rounded UP, corrupt rows bounded.
        assert_eq!(effective_mmr_ppm(&t(3, 0)), 166_667);
        assert_eq!(effective_mmr_ppm(&t(4, 0)), 125_000);
        assert_eq!(effective_mmr_ppm(&t(7, 0)), 71_429);
        assert_eq!(effective_mmr_ppm(&t(3, 150_000)), 150_000);
        assert_eq!(effective_mmr_ppm(&t(0, 0)), 500_000);
        assert_eq!(effective_mmr_ppm(&t(1, 2_000_000)), 1_000_000);
    }

    /// A corrupt explicit rate above 100% is capped there, so `mmr <= 1` — the bound the
    /// liquidation search's monotonicity argument needs — holds on any blob.
    #[test]
    fn a_corrupt_explicit_rate_is_capped_at_one_hundred_percent() {
        let t = rated(&[(0, 1, 2_000_000)]);
        assert_eq!(maintenance_margin(&t, 100).unwrap(), 100);
        assert_eq!(maintenance_margin(&t, i64::MAX).unwrap(), i64::MAX);
    }

    #[test]
    fn maintenance_margin_clamps_negative_input_and_survives_a_zero_leverage_blob() {
        let t = table(&[(0, 3)]);
        assert_eq!(maintenance_margin(&t, -1).unwrap(), 0);
        // A corrupt max_leverage of 0 must not divide by zero (floored to 1 → mmr 1/2).
        let corrupt = table(&[(0, 0)]);
        assert_eq!(maintenance_margin(&corrupt, 100).unwrap(), 50);
    }

    #[test]
    fn max_leverage_for_notional_picks_the_reached_tier() {
        let t = table(&[(0, 5), (1_000, 3), (10_000, 1)]);
        assert_eq!(max_leverage_for_notional(&t, 0), 5);
        assert_eq!(max_leverage_for_notional(&t, 999), 5);
        assert_eq!(max_leverage_for_notional(&t, 1_000), 3);
        assert_eq!(max_leverage_for_notional(&t, 9_999), 3);
        assert_eq!(max_leverage_for_notional(&t, 10_000), 1);
        assert_eq!(max_leverage_for_notional(&t, i64::MAX), 1);
        // Default table: constant, equal to the setLeverage cap.
        let d = MarginTiers::default();
        assert_eq!(max_leverage_for_notional(&d, 0), 3);
        assert_eq!(max_leverage_for_notional(&d, i64::MAX), 3);
    }

    /// Every market TODAY ships the single default tier `{0, DEFAULT_MAX_LEVERAGE}`, whose band
    /// runs to infinity — so `maxNotionalValue` is `u64::MAX` (UNBOUNDED) at every leverage the
    /// table admits, and `0` (NONE) above it. The piecewise structure this function exists for is
    /// invisible in that configuration, which is exactly why the bounded case below is a separate
    /// test.
    #[test]
    fn max_notional_for_leverage_is_unbounded_on_a_single_tier_table() {
        let d = MarginTiers::default();
        for leverage in 1..=u64::from(DEFAULT_MAX_LEVERAGE) {
            assert_eq!(
                max_notional_for_leverage(&d, leverage),
                u64::MAX,
                "single-tier table has no upper band edge at leverage {leverage}"
            );
        }
        assert_eq!(
            max_notional_for_leverage(&d, u64::from(DEFAULT_MAX_LEVERAGE) + 1),
            0,
            "above tier 0's cap no tier admits the leverage"
        );
    }

    /// The BOUNDED case: a real three-tier table, checked at every leverage in `1..=3`.
    ///
    /// `[{0, 3}, {$200, 2}, {$400, 1}]` (quote units, `1e6` per dollar). "Admissible at
    /// `leverage`" is `max_leverage >= leverage`, so the admissible prefix shrinks as the
    /// leverage rises and the reported bound is the upper edge of the LAST admissible tier:
    ///
    /// ```text
    /// leverage 1 -> tiers 0,1,2 admit it; tier 2 is the last, and it is FINAL -> u64::MAX (unbounded)
    /// leverage 2 -> tiers 0,1   admit it; tier 1 is the last  -> table[2].lower = $400 = 400e6
    /// leverage 3 -> tier  0     admits it; tier 0 is the last -> table[1].lower = $200 = 200e6
    /// leverage 4 -> no tier admits it                         -> 0 (none)
    /// ```
    #[test]
    fn max_notional_for_leverage_reports_the_band_edge_on_a_bounded_table() {
        let t = table(&[(0, 3), (200_000_000, 2), (400_000_000, 1)]);
        assert_eq!(max_notional_for_leverage(&t, 3), 200_000_000);
        assert_eq!(max_notional_for_leverage(&t, 2), 400_000_000);
        assert_eq!(max_notional_for_leverage(&t, 1), u64::MAX);
        // Above tier 0's cap — a stored leverage `setMarginTiers` lowered the table under.
        assert_eq!(max_notional_for_leverage(&t, 4), 0);
        assert_eq!(max_notional_for_leverage(&t, u64::MAX), 0);
    }

    /// A terminal `notionalCap` closes the last band: the forward lookup admits NO leverage at or
    /// above it (`0`, Binance's `-2027`) and the last tier's below it, the inverse reports it for
    /// every leverage the last tier admits instead of "unbounded", and `leverage_brackets` reports
    /// it as the last row's `notionalCap`. Uncapped, all three are as before.
    #[test]
    fn a_notional_cap_closes_the_last_band() {
        let open = table(&[(0, 3), (200_000_000, 2), (400_000_000, 1)]);
        let t = open.with_notional_cap(900_000_000);
        assert_eq!(max_leverage_for_notional(&t, 0), 3);
        assert_eq!(max_leverage_for_notional(&t, 400_000_000), 1);
        assert_eq!(max_leverage_for_notional(&t, 899_999_999), 1);
        assert_eq!(max_leverage_for_notional(&t, 900_000_000), 0, "AT the cap");
        assert_eq!(max_leverage_for_notional(&t, i64::MAX), 0);
        assert_eq!(max_leverage_for_notional(&open, i64::MAX), 1, "uncapped: unchanged");

        assert_eq!(max_notional_for_leverage(&t, 3), 200_000_000);
        assert_eq!(max_notional_for_leverage(&t, 2), 400_000_000);
        assert_eq!(max_notional_for_leverage(&t, 1), 900_000_000);
        assert_eq!(max_notional_for_leverage(&open, 1), u64::MAX, "uncapped: unbounded");
        assert_eq!(max_notional_for_leverage(&t, 4), 0, "capped, and no tier admits it");

        let caps: Vec<u64> = leverage_brackets(&t).iter().map(|b| b.notional_cap).collect();
        assert_eq!(caps, [200_000_000, 400_000_000, 900_000_000]);
        let caps: Vec<u64> = leverage_brackets(&open).iter().map(|b| b.notional_cap).collect();
        assert_eq!(caps, [200_000_000, 400_000_000, u64::MAX]);

        // A single-tier table: the cap is tier 0's own upper edge.
        let one = MarginTiers::default().with_notional_cap(5_000);
        assert_eq!(max_leverage_for_notional(&one, 4_999), DEFAULT_MAX_LEVERAGE);
        assert_eq!(max_leverage_for_notional(&one, 5_000), 0);
        assert_eq!(max_notional_for_leverage(&one, 1), 5_000);
        assert_eq!(max_notional_for_leverage(&one, 4), 0, "above tier 0's cap");
    }

    /// The inversion agrees with the FORWARD lookup it inverts, which is the property that makes it
    /// safe for a consumer to stop re-deriving one from the other: at any notional strictly below
    /// the reported bound the forward lookup must still permit `leverage`, and AT the bound it must
    /// not — `u64::MAX` (unbounded) permitted everywhere, `0` (none) refused already at notional
    /// `0`. Randomised over `2..=8`-tier tables, at every leverage up to two above tier 0's cap.
    #[test]
    fn max_notional_for_leverage_inverts_max_leverage_for_notional() {
        let mut s: u64 = 0x2545_f491_4f6c_dd1d;
        for _ in 0..4_000 {
            let n_tiers = 2 + (next(&mut s) % 7) as usize; // 2..=8
            let mut rows: Vec<(u64, u32)> = Vec::with_capacity(n_tiers);
            let mut bound = 0u64;
            let mut lev = 1 + (next(&mut s) % 20) as u32;
            rows.push((0, lev));
            for _ in 1..n_tiers {
                bound += 1 + next(&mut s) % 1_000_000_000;
                lev = 1 + next(&mut s) as u32 % lev;
                rows.push((bound, lev));
            }
            // Half the tables carry a terminal `notionalCap` above the last floor.
            let cap = if next(&mut s) % 2 == 0 {
                bound + 1 + next(&mut s) % 1_000_000_000
            } else {
                0
            };
            let t = table(&rows).with_notional_cap(cap);
            // Every leverage `setLeverage` could have written (`<=` tier 0's cap), and two above
            // it — a stored leverage `setMarginTiers` has since lowered the table under.
            for leverage in 1..=u64::from(rows[0].1) + 2 {
                let max_notional = max_notional_for_leverage(&t, leverage);
                if max_notional == 0 {
                    // None: exactly the leverages above tier 0's cap, and the forward lookup
                    // refuses them already at notional 0.
                    assert!(leverage > u64::from(rows[0].1), "none at {leverage}: {rows:?}");
                    assert!(
                        u64::from(max_leverage_for_notional(&t, 0)) < leverage,
                        "none at leverage {leverage} but notional 0 permits it: {rows:?}"
                    );
                    continue;
                }
                assert!(leverage <= u64::from(rows[0].1), "tier 0 refuses {leverage}: {rows:?}");
                if max_notional == u64::MAX {
                    // Unbounded: the forward lookup must permit `leverage` everywhere, including
                    // at the largest notional the table can be asked about.
                    assert_eq!(cap, 0, "a capped table reported unbounded: {rows:?}");
                    assert!(
                        u64::from(max_leverage_for_notional(&t, i64::MAX)) >= leverage,
                        "unbounded at leverage {leverage} but the top tier refuses it: {rows:?}"
                    );
                    continue;
                }
                assert!(
                    u64::from(max_leverage_for_notional(&t, max_notional as i64 - 1)) >= leverage,
                    "leverage {leverage} refused one unit BELOW its own bound {max_notional}: \
                     {rows:?}"
                );
                assert!(
                    u64::from(max_leverage_for_notional(&t, max_notional as i64)) < leverage,
                    "leverage {leverage} still permitted AT its own bound {max_notional}: {rows:?}"
                );
            }
        }
    }

    /// **When `calc_bankruptcy_price` returns 0, and that it is REACHABLE.**
    ///
    /// A `0` means no representable price makes this position's equity zero, so `run_adl` cannot
    /// fill at the bankruptcy price and falls back to ONE price unit with the shortfall going to
    /// the insurance fund. That guard was documented as probably-unreachable speculation. It is
    /// not:
    ///
    /// `p_b = floor((vQuote + margin) * 10^(pd+bd) / (|amount| * 10^6))` for a short, so it floors
    /// to 0 exactly when the position's whole remaining credit is worth less than ONE price unit
    /// spread over its size. Two ways in:
    ///
    ///   * opened at the smallest representable price with no margin left (`margin == 0`) — the
    ///     case below;
    ///   * whittled down until the REMAINING notional floors `vQuote` to literally 0, which lands
    ///     here at any entry price once the residual is small enough.
    ///
    /// ⚠️ What does NOT get you here, and an earlier version of this comment wrongly said did: a
    /// PROPORTIONAL partial close. `p_b` is the per-unit credit, so halving both `vQuote` and
    /// `|amount|` leaves it unchanged — it tracks the entry price. Only the flooring of `vQuote`
    /// all the way to 0 breaks that invariance.
    ///
    /// ⚠️ The position is simultaneously INSOLVENT at any mark >= 2, which is what routes it to
    /// the bankruptcy-price branch in the first place. Equity is exactly 0 at mark 1 (solvent,
    /// fills at mark) and negative above — so the window where both hold is real, not vacuous.
    #[test]
    fn bankruptcy_price_floors_to_zero_for_a_sub_unit_short() {
        const BD: u32 = 8;
        const PD: u32 = 9;
        let q: i64 = 150_000_000_000;
        let v_quote = calc_value(1, q as u64, BD, PD).unwrap() as i64;
        assert_eq!(v_quote, 1, "the open floors to one quote unit — the slack this depends on");

        assert_eq!(
            calc_bankruptcy_price(-q, v_quote, 0, BD, PD).unwrap(),
            0,
            "no representable price zeroes this position's equity"
        );
        // Solvent exactly at the floor, insolvent above it: the bankruptcy-price branch IS reached.
        assert_eq!(
            calc_position_equity(1, -q, v_quote, 0, BD, PD).unwrap(),
            0
        );
        assert!(calc_position_equity(2, -q, v_quote, 0, BD, PD).unwrap() < 0);

        // One unit of margin is enough to lift it back out — the regime really is this narrow.
        assert_eq!(calc_bankruptcy_price(-q, v_quote, 1, BD, PD).unwrap(), 1);
    }

    /// `is_above_maintenance_margin` under the default table must reproduce the pre-tier
    /// `>= notional/6` comparison verbatim — including the exact `>=` boundary.
    #[test]
    fn is_above_maintenance_margin_matches_the_legacy_rate() {
        let t = MarginTiers::default();
        let (bd, pd) = (8u32, 2u32);
        let mut s: u64 = 0xdead_beef_1234_5678;
        for _ in 0..20_000 {
            let mark = next(&mut s) % 1_000_000 + 1;
            let amount = (next(&mut s) % 2_000_000) as i64 - 1_000_000;
            let vq = (next(&mut s) % 4_000_000) as i64 - 2_000_000;
            let margin = (next(&mut s) % 2_000_000) as i64;
            let got = is_above_maintenance_margin(&t, mark, amount, vq, margin, bd, pd).unwrap();
            let notional = calc_value_i64(mark, amount, bd, pd).unwrap();
            let want = notional + vq + margin >= notional.abs() / 6;
            assert_eq!(got, want, "mark={mark} a={amount} vq={vq} m={margin}");
        }
    }

    /// The verdict is TOTAL in the equity: a position whose `notional + vQuote + margin` leaves
    /// `i64` gets the comparison's answer, not an `Err` (second-round review, bound-k9-1). The
    /// reviewer's maker: short 1,010,000 at a $8.7M mark with `vQuote` and margin both near `9e18`
    /// — equity `≈ 9.3e18`, which `calc_position_equity` cannot hold — is above maintenance; the
    /// mirror image, a long whose `vQuote + margin` sits below `i64::MIN`, is not. Both used to be
    /// `Err("math: maintenance margin value overflow")`.
    #[test]
    fn the_maintenance_verdict_is_total_in_the_equity() {
        let t = MarginTiers::default();
        let (bd, pd) = (0u32, 2u32);
        let mark = 870_000_000; // $8.7M
        let (amount, vq, margin): (i64, i64, i64) =
            (-1_010_000, 9_087_000_000_000_000_000, 9_029_000_000_000_000_000);
        assert!(calc_position_equity(mark, amount, vq, margin, bd, pd).is_err());
        assert!(is_above_maintenance_margin(&t, mark, amount, vq, margin, bd, pd).unwrap());

        let (amount, vq, margin): (i64, i64, i64) =
            (1_000, -9_000_000_000_000_000_000, -500_000_000_000_000_000);
        assert!(calc_position_equity(1, amount, vq, margin, bd, pd).is_err());
        assert!(!is_above_maintenance_margin(&t, 1, amount, vq, margin, bd, pd).unwrap());
    }
}

// ── Liquidation price ─────────────────────────────────────────────────────────

#[cfg(test)]
mod liquidation_price_tests {
    use super::*;
    use crate::types::{MarginTier, MarginTiers};

    /// Deterministic xorshift (no rng dependency in this crate).
    fn next(s: &mut u64) -> u64 {
        *s ^= *s << 13;
        *s ^= *s >> 7;
        *s ^= *s << 17;
        *s
    }

    fn table(rows: &[(u64, u32)]) -> MarginTiers {
        let v: Vec<MarginTier> = rows
            .iter()
            .map(|&(lower_bound_notional, max_leverage)| MarginTier {
                lower_bound_notional,
                max_leverage,
                maint_margin_rate_ppm: 0,
            })
            .collect();
        MarginTiers::from_tiers(&v).expect("valid tier count")
    }

    /// The EXACT grid: `base_decimals = 0`, `price_decimals = 2`, so
    /// `calc_value_i64(P, A) = P · A · 10^4` with no truncation at all. Every hand-computed
    /// expectation below is therefore unambiguous arithmetic rather than a rounding claim.
    const EXACT_BD: u32 = 0;
    const EXACT_PD: u32 = 2;

    /// A FRACTIONAL grid: `calc_value_i64(P, A) = P · A / 100`, so the notional truncates and the
    /// sign of `A` reaches the arithmetic.
    const FRAC_BD: u32 = 0;
    const FRAC_PD: u32 = 8;

    /// The three-tier table both hand-computed cases use. Quote units, `1e6` per dollar:
    /// `[{$0, 3x}, {$200, 2x}, {$400, 1x}]`.
    fn three_tiers() -> MarginTiers {
        table(&[(0, 3), (200_000_000, 2), (400_000_000, 1)])
    }

    fn above(
        tiers: &MarginTiers,
        p: u64,
        amount: i64,
        vq: i64,
        margin: i64,
        bd: u32,
        pd: u32,
    ) -> bool {
        is_above_maintenance_margin(tiers, p, amount, vq, margin, bd, pd).unwrap()
    }

    /// Assert the returned price is the EXACT FLIP of the predicate: liquidatable AT it, solvent one
    /// tick the other way. This is the conservatism claim in the doc comment — at the reported
    /// price, liquidation fires.
    fn assert_is_the_flip(
        tiers: &MarginTiers,
        amount: i64,
        vq: i64,
        margin: i64,
        bd: u32,
        pd: u32,
        p: u64,
    ) {
        assert!(
            !above(tiers, p, amount, vq, margin, bd, pd),
            "reported liquidation price {p} is NOT liquidatable (a={amount} vq={vq} m={margin})"
        );
        // A long is liquidatable BELOW its price, a short ABOVE it, so "one tick the other way" is
        // `+1` for a long and `-1` for a short. They are not symmetric and are asserted separately.
        let other = if amount > 0 { p + 1 } else { p - 1 };
        assert!(
            above(tiers, other, amount, vq, margin, bd, pd),
            "price {other}, one tick past the reported {p}, is ALSO liquidatable — the reported \
             price is not the flip (a={amount} vq={vq} m={margin})"
        );
    }

    /// THE MULTI-TIER TEST. With today's single-tier tables the piecewise structure collapses and a
    /// tier-blind implementation passes every case written against the current config, so the
    /// expectation here is hand-computed on a table whose answer lands strictly INSIDE a non-zero
    /// band.
    ///
    /// Table `[{$0, 3x}, {$200, 2x}, {$400, 1x}]`, i.e. `2·L` of 6, 4, 2. The integer SLICE form of
    /// `maintenance_margin` is then, in quote units:
    ///
    /// ```text
    ///                n <  200e6 :  mm = ⌊n/6⌋
    ///     200e6  <=  n <  400e6 :  mm = ⌊200e6/6⌋ + ⌊(n − 200e6)/4⌋ = 33_333_333 + ⌊(n−200e6)/4⌋
    ///     400e6  <=  n          :  mm = 33_333_333 + 50_000_000     + ⌊(n−400e6)/2⌋
    /// ```
    ///
    /// LONG 3 @ $100 (`vq = −3e8`) with a $100 silo, on the exact grid so `n(P) = 30_000·P` and
    /// `30_000·P − 200e6` is divisible by 4 (`30_000 = 4·7_500`, `200e6 = 4·50e6`) — the middle
    /// band's floor is exact, `⌊(n−200e6)/4⌋ = 7_500·P − 50e6`:
    ///
    /// ```text
    ///     g(P) = n + vq + margin − mm
    ///          = 30_000P − 300e6 + 100e6 − 33_333_333 − (7_500P − 50e6)
    ///          = 22_500P − 183_333_333
    ///     g(P) < 0  <=>  P < 183_333_333 / 22_500 = 8148.148…
    ///  => greatest liquidatable P = 8148   (n = 244_440_000, inside [200e6, 400e6) ✓)
    ///     g(8148) = 183_330_000 − 183_333_333 = −3_333  < 0   liquidatable
    ///     g(8149) = 183_352_500 − 183_333_333 = +19_167 >= 0  solvent
    /// ```
    ///
    /// SHORT 3 @ $100 (`vq = +3e8`), same silo, `|n(P)| = 30_000·P`:
    ///
    /// ```text
    ///     g(P) = −30_000P + 300e6 + 100e6 − 33_333_333 − (7_500P − 50e6)
    ///          = −37_500P + 416_666_667
    ///     g(P) < 0  <=>  P > 416_666_667 / 37_500 = 11111.111…
    ///  => least liquidatable P = 11112     (n = 333_360_000, inside [200e6, 400e6) ✓)
    ///     g(11112) = −416_700_000 + 416_666_667 = −33_333 < 0   liquidatable
    ///     g(11111) = −416_662_500 + 416_666_667 =  +4_167 >= 0  solvent
    /// ```
    ///
    /// The tier-BLIND answers are 7999 and 11429 (`mm = ⌊n/6⌋` everywhere, i.e. tier 0's rate
    /// applied to a position sitting in tier 1), asserted below as the values this test rules out.
    #[test]
    fn liquidation_price_on_a_multi_tier_table_matches_the_hand_computed_band() {
        let t = three_tiers();
        let (bd, pd) = (EXACT_BD, EXACT_PD);
        let margin = 100_000_000i64;

        let long = calc_liquidation_price(&t, 3, -300_000_000, margin.into(), bd, pd).unwrap();
        assert_eq!(
            long, 8148,
            "long: see the arithmetic in this test's doc comment"
        );
        assert_is_the_flip(&t, 3, -300_000_000, margin, bd, pd, long);
        assert_eq!(
            30_000 * long as i64,
            244_440_000,
            "the answer must land INSIDE the middle band, or the table is not being exercised"
        );

        let short = calc_liquidation_price(&t, -3, 300_000_000, margin.into(), bd, pd).unwrap();
        assert_eq!(
            short, 11112,
            "short: see the arithmetic in this test's doc comment"
        );
        assert_is_the_flip(&t, -3, 300_000_000, margin, bd, pd, short);
        assert_eq!(30_000 * short as i64, 333_360_000, "inside the middle band");

        // What a tier-blind implementation would return — flooring the WHOLE notional at tier 0's
        // 1/6 instead of walking the bands. These are the values the assertions above rule out.
        let flat = MarginTiers::default();
        assert_eq!(
            calc_liquidation_price(&flat, 3, -300_000_000, margin.into(), bd, pd).unwrap(),
            7999
        );
        assert_eq!(
            calc_liquidation_price(&flat, -3, 300_000_000, margin.into(), bd, pd).unwrap(),
            11429
        );
    }

    /// The boundary on a FRACTIONAL grid, both signs. `calc_value_i64(P, A) = P·A/100` truncated
    /// toward zero, so the notional no longer moves one-for-one with the price and the flip sits at
    /// a price whose notional is not on a band edge.
    ///
    /// Default single tier, so `mm = ⌊|n|/6⌋`, and with `A = ±3`, `N = ⌊3P/100⌋`:
    ///
    /// ```text
    ///  LONG  (vq = −370, margin = 100):  g = N − 270 − ⌊N/6⌋
    ///        N = 322 -> 322 − 270 − 53 = −1  < 0   liquidatable
    ///        N = 323 -> 323 − 270 − 53 =  0 >= 0   solvent
    ///        greatest P with N <= 322 : 3P < 32_300  =>  P = 10_766  (3·10_766/100 = 322.98 -> 322)
    ///                                                    P = 10_767 -> 323.01 -> 323  solvent
    ///  SHORT (vq = +370, margin = 100):  g = 470 − N − ⌊N/6⌋
    ///        N = 403 -> 470 − 403 − 67 =  0 >= 0   solvent
    ///        N = 404 -> 470 − 404 − 67 = −1  < 0   liquidatable
    ///        least P with N >= 404    : 3P >= 40_400 =>  P = 13_467  (3·13_467/100 = 404.01 -> 404)
    ///                                                    P = 13_466 -> 403.98 -> 403  solvent
    /// ```
    #[test]
    fn liquidation_price_is_the_exact_flip_of_the_predicate() {
        let t = MarginTiers::default();
        let (bd, pd) = (FRAC_BD, FRAC_PD);

        let long = calc_liquidation_price(&t, 3, -370, 100, bd, pd).unwrap();
        assert_eq!(long, 10_766);
        assert_is_the_flip(&t, 3, -370, 100, bd, pd, long);

        let short = calc_liquidation_price(&t, -3, 370, 100, bd, pd).unwrap();
        assert_eq!(short, 13_467);
        assert_is_the_flip(&t, -3, 370, 100, bd, pd, short);
    }

    /// A FLAT position has no liquidation price. `0`, not an error, and not a price.
    #[test]
    fn liquidation_price_is_zero_for_a_flat_position() {
        for tiers in [MarginTiers::default(), three_tiers()] {
            assert_eq!(
                calc_liquidation_price(&tiers, 0, 0, 0, EXACT_BD, EXACT_PD).unwrap(),
                0
            );
            // Non-zero vq/margin on a flat position (a residual, or a silo not yet swept) still has
            // nothing to liquidate.
            assert_eq!(
                calc_liquidation_price(&tiers, 0, -500, 1_000, EXACT_BD, EXACT_PD).unwrap(),
                0
            );
        }
    }

    /// A FULLY-FUNDED LONG has NO liquidation price, and this is the case a closed-form inversion
    /// most easily reports as a spurious positive number.
    ///
    /// Long 3 @ $100 with the whole $300 entry cost in the silo: `vq + margin = 0`. As the price
    /// falls, `notional` and the maintenance requirement go to zero TOGETHER — `mm(0) = 0` — so
    /// `position_value = notional >= 0 >= mm` at every price and the position is never liquidatable.
    /// `1×` or lower is exactly this condition.
    ///
    /// ⚠️ It shares the `0` return with the flat case above. `0` is the ABSENCE of a liquidation
    /// price, and `amount` is what separates the two.
    ///
    /// The test also pins where the never-liquidatable region actually ENDS, which is NOT at
    /// `vq + margin == 0`. The searched domain starts at `P = 1` (a mark of 0 is not a state this
    /// engine can be in), so the real condition is "solvent at `P = 1`". On this fixture
    /// `g(1) = 30_000 − 300e6 + M − ⌊30_000/6⌋ = M − 299_975_000`, so the last silo with no
    /// liquidation price is `M = 299_975_000` — twenty-five thousand quote units BELOW fully
    /// funded — and one unit less than that flips at `P = 1` exactly.
    #[test]
    fn a_fully_funded_long_has_no_liquidation_price() {
        for tiers in [MarginTiers::default(), three_tiers()] {
            let price = |margin: i64| {
                calc_liquidation_price(&tiers, 3, -300_000_000, margin.into(), EXACT_BD, EXACT_PD)
                    .unwrap()
            };
            assert_eq!(
                price(300_000_000),
                0,
                "vq + margin == 0: never liquidatable"
            );
            assert_eq!(price(400_000_000), 0, "over-funded: same story");

            // A 3x long (silo = one third of the entry cost) DOES have a price — so the zeros above
            // are a property of full funding, not of this fixture.
            assert!(price(100_000_000) > 0);

            // The exact edge of the never-liquidatable region, which is the DOMAIN edge `P = 1`:
            assert_eq!(
                price(299_975_000),
                0,
                "g(1) == 0 — solvent at every reachable mark"
            );
            assert_eq!(
                price(299_974_999),
                1,
                "g(1) == −1 — liquidatable at the lowest mark"
            );
            assert!(
                above(&tiers, 1, 3, -300_000_000, 299_975_000, EXACT_BD, EXACT_PD),
                "the 0 above must mean SOLVENT AT P=1, not a flip hiding below the domain"
            );
        }
    }

    /// THE ASSUMPTION THE WHOLE SEARCH RESTS ON: `above(P)` flips at most once over the price
    /// domain — monotone false→true for a long, true→false for a short. Pinned rather than trusted,
    /// over randomised tables, decimals and positions.
    ///
    /// Two sweeps per case, because a violation can hide at either scale: a COARSE geometric sweep
    /// over the whole domain `[1, hi]`, and a DENSE unit sweep of consecutive prices centred on the
    /// reported liquidation price, which is where an off-by-one non-monotonicity (a `mm` step of 2
    /// for a `notional` step of 1, say) would live.
    #[test]
    fn liquidation_predicate_is_monotone_in_price() {
        let mut s: u64 = 0x1234_5678_9abc_def1;
        for _ in 0..2_000 {
            let n_tiers = 1 + (next(&mut s) % 4) as usize; // 1..=4
            let mut rows: Vec<(u64, u32)> = Vec::with_capacity(n_tiers);
            let mut bound = 0u64;
            let mut lev = 1 + (next(&mut s) % 10) as u32;
            rows.push((0, lev));
            for _ in 1..n_tiers {
                bound += 1 + next(&mut s) % 500_000_000;
                lev = 1 + next(&mut s) as u32 % lev;
                rows.push((bound, lev));
            }
            let t = table(&rows);
            let bd = (next(&mut s) % 5) as u32;
            let pd = (next(&mut s) % 5) as u32;
            let qty = (next(&mut s) % 1_000 + 1) as i64;
            let is_long = next(&mut s) & 1 == 0;
            let amount = if is_long { qty } else { -qty };
            let vq = (next(&mut s) % 1_000_000_000) as i64 - 500_000_000;
            let margin = (next(&mut s) % 500_000_000) as i64;

            let hi = match liquidation_price_domain_hi(amount, bd, pd) {
                Ok(h) => h,
                Err(_) => continue, // no evaluable domain for this draw
            };
            let p_liq = calc_liquidation_price(&t, amount, vq, margin.into(), bd, pd).unwrap();

            // A tiny closure so both sweeps assert the identical rule.
            let check = |prices: &mut dyn Iterator<Item = u64>| {
                let mut prev: Option<bool> = None;
                for p in prices {
                    let a = above(&t, p, amount, vq, margin, bd, pd);
                    if let Some(pv) = prev {
                        if is_long {
                            assert!(
                                !pv || a,
                                "LONG: solvent then liquidatable again at P={p} — not monotone \
                                 (a={amount} vq={vq} m={margin} bd={bd} pd={pd} {rows:?})"
                            );
                        } else {
                            assert!(
                                pv || !a,
                                "SHORT: liquidatable then solvent again at P={p} — not monotone \
                                 (a={amount} vq={vq} m={margin} bd={bd} pd={pd} {rows:?})"
                            );
                        }
                    }
                    prev = Some(a);
                }
            };

            // Coarse: 128 points spread geometrically over the whole domain.
            let mut coarse = (0..128u32).map(|k| {
                let num = hi as u128 * (k as u128 + 1);
                (num / 128).max(1) as u64
            });
            check(&mut coarse);

            // Dense: 200 consecutive prices around the reported flip (or around 1 when there is no
            // flip, which is still a stretch of the domain worth checking).
            let centre = if p_liq == 0 { 1 } else { p_liq };
            let lo = centre.saturating_sub(100).max(1);
            let mut dense = (lo..=lo.saturating_add(200).min(hi)).chain(core::iter::empty());
            check(&mut dense);
        }
    }

    /// The linear-scan oracle below on tables carrying EXPLICIT maintenance rates — including rates
    /// above 1/2, which a derived tier can never have (`1x` admits up to 999_999 ppm), so the
    /// search's monotonicity argument is exercised at `mmr <= 1` rather than `<= 1/2`. On every
    /// draw the predicate is monotone over the whole scanned prefix (the liquidatable prices are a
    /// prefix for a long and a suffix for a short) and the bisection returns the scan's flip.
    #[test]
    fn liquidation_price_agrees_with_a_linear_scan_under_explicit_rates() {
        const SCAN: u64 = 6_000;
        let mut s: u64 = 0x5eed_0fca_11ab_1e5e;
        let (bd, pd) = (6u32, 0u32);
        let (mut checked_long, mut checked_short) = (0usize, 0usize);
        for _ in 0..1_200 {
            let n_tiers = 1 + (next(&mut s) % 4) as usize;
            let mut rows: Vec<MarginTier> = Vec::with_capacity(n_tiers);
            let mut bound = 0u64;
            let mut lev = 1 + (next(&mut s) % 8) as u32;
            for i in 0..n_tiers {
                if i > 0 {
                    bound += 1 + next(&mut s) % 8_000;
                    lev = 1 + next(&mut s) as u32 % lev;
                }
                let top = (crate::types::MMR_PPM_ONE - 1) / lev;
                let floor = rows.last().map_or(1, effective_mmr_ppm).max(1);
                rows.push(MarginTier {
                    lower_bound_notional: bound,
                    max_leverage: lev,
                    maint_margin_rate_ppm: floor + (next(&mut s) % (top - floor + 1) as u64) as u32,
                });
            }
            assert!(rows.windows(2).all(|w| tier_mmr_not_above(&w[0], &w[1])));
            let t = MarginTiers::from_tiers(&rows).unwrap();
            let qty = (next(&mut s) % 10 + 1) as i64;
            let is_long = next(&mut s) & 1 == 0;
            let amount = if is_long { qty } else { -qty };
            let vq = (next(&mut s) % 12_000) as i64 - 6_000;
            let margin = (next(&mut s) % 6_000) as i64;

            let got = calc_liquidation_price(&t, amount, vq, margin.into(), bd, pd).unwrap();
            let liquidatable: Vec<u64> = (1..=SCAN)
                .filter(|&p| !above(&t, p, amount, vq, margin, bd, pd))
                .collect();
            // Monotone over the scan: one contiguous run, anchored at 1 (long) or SCAN (short).
            if let (Some(&first), Some(&last)) = (liquidatable.first(), liquidatable.last()) {
                assert_eq!(
                    (last - first + 1) as usize,
                    liquidatable.len(),
                    "not contiguous a={amount} vq={vq} m={margin} {rows:?}"
                );
                if is_long {
                    assert_eq!(first, 1, "LONG set is not a prefix {rows:?}");
                } else {
                    assert_eq!(last, SCAN, "SHORT set is not a suffix {rows:?}");
                }
            }
            if is_long {
                match liquidatable.last() {
                    Some(&last) if last == SCAN => continue,
                    Some(&last) => {
                        assert_eq!(got, last, "LONG a={amount} vq={vq} m={margin} {rows:?}");
                        checked_long += 1;
                    }
                    None => {
                        assert_eq!(got, 0, "LONG a={amount} vq={vq} m={margin} {rows:?}");
                        checked_long += 1;
                    }
                }
            } else if let Some(&first) = liquidatable.first() {
                assert_eq!(got, first, "SHORT a={amount} vq={vq} m={margin} {rows:?}");
                checked_short += 1;
            }
        }
        assert!(
            checked_long > 100 && checked_short > 100,
            "scan oracle exercised too few cases: long={checked_long} short={checked_short}"
        );
    }

    /// An INDEPENDENT ORACLE for the search: a linear scan of the predicate.
    ///
    /// `base_decimals = 6, price_decimals = 0` makes `calc_value_i64(P, A) = P · A` exactly, so a
    /// realistic case has its flip at a small price and the whole `1..=SCAN` prefix can be walked
    /// one price at a time. The bisection must agree with that scan on every draw — same value, not
    /// merely the same side of it.
    #[test]
    fn liquidation_price_agrees_with_a_linear_scan_of_the_predicate() {
        const SCAN: u64 = 6_000;
        let mut s: u64 = 0x0fed_cba9_8765_4321;
        let (bd, pd) = (6u32, 0u32);
        let mut checked_long = 0usize;
        let mut checked_short = 0usize;
        for _ in 0..1_200 {
            let n_tiers = 1 + (next(&mut s) % 4) as usize;
            let mut rows: Vec<(u64, u32)> = Vec::with_capacity(n_tiers);
            let mut bound = 0u64;
            let mut lev = 1 + (next(&mut s) % 8) as u32;
            rows.push((0, lev));
            for _ in 1..n_tiers {
                bound += 1 + next(&mut s) % 8_000;
                lev = 1 + next(&mut s) as u32 % lev;
                rows.push((bound, lev));
            }
            let t = table(&rows);
            let qty = (next(&mut s) % 10 + 1) as i64;
            let is_long = next(&mut s) & 1 == 0;
            let amount = if is_long { qty } else { -qty };
            let vq = (next(&mut s) % 12_000) as i64 - 6_000;
            let margin = (next(&mut s) % 6_000) as i64;

            let got = calc_liquidation_price(&t, amount, vq, margin.into(), bd, pd).unwrap();

            // Brute force over the scanned prefix: for a long the LAST liquidatable price, for a
            // short the FIRST.
            let liquidatable: Vec<u64> = (1..=SCAN)
                .filter(|&p| !above(&t, p, amount, vq, margin, bd, pd))
                .collect();
            if is_long {
                match liquidatable.last() {
                    // The whole prefix is liquidatable — the true answer may lie past SCAN, so this
                    // draw says nothing.
                    Some(&last) if last == SCAN => continue,
                    Some(&last) => {
                        assert_eq!(got, last, "LONG a={amount} vq={vq} m={margin} {rows:?}");
                        checked_long += 1;
                    }
                    None => {
                        assert_eq!(
                            got, 0,
                            "LONG solvent across 1..={SCAN} must report 0 (or a price above it, \
                             which cannot happen: the set is a prefix) \
                             a={amount} vq={vq} m={margin} {rows:?}"
                        );
                        checked_long += 1;
                    }
                }
            } else {
                match liquidatable.first() {
                    Some(&first) => {
                        assert_eq!(got, first, "SHORT a={amount} vq={vq} m={margin} {rows:?}");
                        checked_short += 1;
                    }
                    // Nothing in the prefix is liquidatable; the flip is past SCAN.
                    None => continue,
                }
            }
        }
        // The draws must actually have reached both arms, or the assertions above proved nothing.
        assert!(
            checked_long > 100 && checked_short > 100,
            "scan oracle exercised too few cases: long={checked_long} short={checked_short}"
        );
    }

    /// The domain bound is a real bound: `is_above_maintenance_margin` EVALUATES everywhere in
    /// `[1, hi]` and the search never has to read an `Err` as a predicate value. Checked at the two
    /// ends plus a geometric sweep, on positions large enough that `hi` is genuinely below
    /// `u64::MAX` — and with margins far past `i64` (a cross leg's effective margin, T1), which the
    /// domain no longer depends on.
    #[test]
    fn the_search_domain_is_total_for_the_predicate() {
        let t = three_tiers();
        let mut s: u64 = 0xfeed_face_cafe_babe;
        let mut bounded = 0usize;
        for _ in 0..2_000 {
            let bd = (next(&mut s) % 3) as u32;
            let pd = (next(&mut s) % 3) as u32;
            let qty = (next(&mut s) % 1_000_000_000 + 1) as i64;
            let amount = if next(&mut s) & 1 == 0 { qty } else { -qty };
            let vq = (next(&mut s) % 2_000_000_000) as i64 - 1_000_000_000;
            let margin = match next(&mut s) % 4 {
                0 => (next(&mut s) % 1_000_000_000) as i128,
                1 => i128::from(i64::MAX) + (next(&mut s) % 1_000_000_000) as i128,
                2 => i128::from(i64::MIN) - (next(&mut s) % 1_000_000_000) as i128,
                _ => if next(&mut s) & 1 == 0 { i128::MAX } else { i128::MIN },
            };
            let pred = |p: u64| is_above_maintenance_margin_i128(&t, p, amount, vq, margin, bd, pd);
            let Ok(hi) = liquidation_price_domain_hi(amount, bd, pd) else {
                continue;
            };
            if hi < u64::MAX {
                bounded += 1;
                // The bound is EXACT: it evaluates at `hi` and fails at `hi + 1`.
                assert!(pred(hi).is_ok(), "predicate failed AT the domain bound {hi}");
                assert!(pred(hi + 1).is_err(), "the domain stops short of {}", hi + 1);
            }
            for p in [1u64, hi] {
                assert!(pred(p).is_ok(), "predicate failed at P={p} inside [1, {hi}]");
            }
            for k in 1..32u128 {
                let p = ((hi as u128 * k) / 32).max(1) as u64;
                assert!(pred(p).is_ok(), "predicate failed at P={p} inside [1, {hi}]");
            }
            // And the search over it answers.
            calc_liquidation_price(&t, amount, vq, margin, bd, pd).unwrap();
        }
        assert!(
            bounded > 100,
            "the fixture never produced a domain strictly below u64::MAX, so the bound was never \
             exercised ({bounded} cases)"
        );
    }

    /// An effective margin past `i64` (a CROSS leg on a wallet past `i64`, T1) gets a price, not an
    /// `Err` — and the price is the exact flip of the `i128` predicate.
    ///
    /// * A LONG with `margin > i64::MAX` has `vq + margin >= 0`: covered at every price, `0` — the
    ///   fully-funded case.
    /// * A SHORT with `margin = i64::MAX + 5` (`vq = 0`, one tier at 1x: `mm = ⌊|n|/2⌋`) flips where
    ///   `|n| + ⌊|n|/2⌋ > i64::MAX + 5`, i.e. at `|n| = 6_148_914_691_236_517_209` — a REAL price
    ///   (`|n|` itself fits `i64`). The old domain (`|n| <= i64::MAX − |vq| − |margin|`) was empty.
    /// * A LONG with `margin < i64::MIN` is liquidatable at every price the position can be valued
    ///   at: the domain end.
    /// * One unit past the old bound on an `i64` margin answers as well (`|vq| + |margin| > i64::MAX`).
    #[test]
    fn an_effective_margin_past_i64_gets_the_exact_flip() {
        let t = table(&[(0, 1)]);
        let (bd, pd) = (6u32, 0u32); // `calc_value_i64(P, A) = P · A`
        let past = i128::from(i64::MAX) + 5;

        assert_eq!(calc_liquidation_price(&t, 1, -1, past, bd, pd).unwrap(), 0);
        assert_eq!(calc_liquidation_price(&t, 1, i64::MIN, past, bd, pd).unwrap(), 0);

        let short = calc_liquidation_price(&t, -1, 0, past, bd, pd).unwrap();
        assert_eq!(short, 6_148_914_691_236_517_209);
        assert!(!is_above_maintenance_margin_i128(&t, short, -1, 0, past, bd, pd).unwrap());
        assert!(is_above_maintenance_margin_i128(&t, short - 1, -1, 0, past, bd, pd).unwrap());

        let hi = liquidation_price_domain_hi(1, bd, pd).unwrap();
        assert_eq!(hi, i64::MAX as u64);
        let deep = i128::from(i64::MIN) - 1;
        assert_eq!(calc_liquidation_price(&t, 1, -1, deep, bd, pd).unwrap(), hi);

        // `|vq| + |margin| = i64::MAX + 1`: the old bound's domain was empty.
        let m = i64::MAX - 1;
        let short = calc_liquidation_price(&t, -1, 2, m.into(), bd, pd).unwrap();
        assert!(short > 0);
        assert!(!is_above_maintenance_margin(&t, short, -1, 2, m, bd, pd).unwrap());
        assert!(is_above_maintenance_margin(&t, short - 1, -1, 2, m, bd, pd).unwrap());
    }
}

#[cfg(test)]
mod open_order_margin_tests {

    use super::*;

    /// `(PIM, IM, ooIM)` at an explicit leverage.
    fn at(n: i64, bid: u64, ask: u64, lev: u64) -> (u64, u128, u128) {
        let m = open_order_margin(n, bid, ask, lev).unwrap();
        (
            m.position_initial_margin,
            m.initial_margin,
            m.open_order_initial_margin,
        )
    }

    /// No resting orders ⇒ IM collapses to PIM ⇒ ooIM is exactly 0, at every leverage and both
    /// position signs. This is the identity the whole migration leans on: a user with no open
    /// orders must see no derived requirement at all.
    #[test]
    fn zero_orders_means_zero_open_order_margin() {
        for &n in &[
            0i64,
            1,
            7,
            1_000_000,
            -1,
            -7,
            -1_000_000,
            i64::MAX,
            i64::MIN,
        ] {
            for &lev in &[1u64, 2, 3, 7, 100] {
                let m = open_order_margin(n, 0, 0, lev).unwrap();
                assert_eq!(m.open_order_initial_margin, 0, "n={n} lev={lev}");
                assert_eq!(
                    m.initial_margin,
                    u128::from(m.position_initial_margin),
                    "n={n} lev={lev}"
                );
            }
        }
    }

    /// Flat position, buys only: `N = 0` ⇒ `max(|0 + Bid|, |0 − 0|) = Bid`, so the whole
    /// requirement is the bid leg and PIM is 0 ⇒ ooIM == IM == ROUND_UP(Bid / L).
    #[test]
    fn flat_with_only_bids() {
        assert_eq!(at(0, 1_000_000, 0, 1), (0, 1_000_000, 1_000_000));
        assert_eq!(at(0, 1_000_000, 0, 4), (0, 250_000, 250_000));
        // ROUND_UP, not floor and not HALF_UP: 999_999/4 = 249_999.75 → 250_000.
        assert_eq!(at(0, 999_999, 0, 4), (0, 250_000, 250_000));
        // ...and the exact multiple does NOT get a spurious +1.
        assert_eq!(at(0, 1_000_000, 0, 4), (0, 250_000, 250_000));
        assert_eq!(
            at(0, 1, 0, 1_000_000),
            (0, 1, 1),
            "one unit still rounds UP to 1"
        );
    }

    /// Flat position, sells only: `max(|0|, |0 − Ask|) = Ask` — the mirror image. The ask branch
    /// takes an ABSOLUTE value, so a sell-only book is a requirement, not a credit.
    #[test]
    fn flat_with_only_asks() {
        assert_eq!(at(0, 0, 1_000_000, 1), (0, 1_000_000, 1_000_000));
        assert_eq!(at(0, 0, 1_000_000, 4), (0, 250_000, 250_000));
        assert_eq!(at(0, 0, 999_999, 4), (0, 250_000, 250_000));
    }

    /// A LONG position: a resting BUY compounds the exposure (`|N + Bid|` grows), a resting SELL
    /// nets against it (`|N − Ask|` shrinks while `Ask <= 2N`). Same |order| notional, opposite
    /// effect — the asymmetry that makes this a genuinely different function from our
    /// `max(buy_side, sell_side)` escrow.
    #[test]
    fn long_with_bids_adds_but_long_with_asks_nets() {
        let n = 1_000_000i64;
        // Bid side: |1e6 + 4e5| = 1.4e6 ⇒ IM 700_000 at L=2, PIM 500_000 ⇒ ooIM 200_000.
        assert_eq!(at(n, 400_000, 0, 2), (500_000, 700_000, 200_000));
        // Ask side, same 4e5: |1e6 − 4e5| = 6e5 < |N| ⇒ IM is the PIM branch ⇒ ooIM 0.
        assert_eq!(at(n, 0, 400_000, 2), (500_000, 500_000, 0));
        // An ask big enough to flip the net exposure short DOES cost again: |1e6 − 3e6| = 2e6.
        assert_eq!(at(n, 0, 3_000_000, 2), (500_000, 1_000_000, 500_000));
        // Exactly closing the position (Ask == N) is the cheapest point: net exposure 0, but the
        // BID branch (|N| itself) still floors IM at PIM ⇒ ooIM 0.
        assert_eq!(at(n, 0, 1_000_000, 2), (500_000, 500_000, 0));
        // Mirror on a SHORT: a resting SELL compounds, a resting BUY nets.
        assert_eq!(at(-n, 0, 400_000, 2), (500_000, 700_000, 200_000));
        assert_eq!(at(-n, 400_000, 0, 2), (500_000, 500_000, 0));
    }

    /// The branch switch. With `N` fixed, `|N + Bid|` vs `|N − Ask|` cross at a determinable
    /// point; walk `Ask` across it one unit at a time and check the winner changes exactly there.
    ///
    /// `N = 1_000_000`, `Bid = 200_000` ⇒ bid branch = 1_200_000, constant. The ask branch is
    /// `|1_000_000 − Ask|`, which reaches 1_200_000 at `Ask = 2_200_000`. So the bid branch wins
    /// for `Ask < 2_200_000`, they TIE at `2_200_000`, and the ask branch wins beyond.
    #[test]
    fn the_max_switches_branch_at_the_crossing_point() {
        let (n, bid) = (1_000_000i64, 200_000u64);
        let bid_branch = 1_200_000u128;
        for (ask, want) in [
            (2_199_998u64, bid_branch),
            (2_199_999, bid_branch),
            (2_200_000, bid_branch), // tie: |1e6 − 2.2e6| == 1.2e6
            (2_200_001, 1_200_001),  // ask branch takes over, by exactly 1
            (2_200_002, 1_200_002),
        ] {
            let m = open_order_margin(n, bid, ask, 1).unwrap();
            assert_eq!(m.initial_margin, want, "ask={ask}");
            // ...and the max is genuinely a max, never a sum and never "one side always wins".
            let ask_branch = (n as i128 - ask as i128).unsigned_abs();
            assert_eq!(m.initial_margin, bid_branch.max(ask_branch), "ask={ask}");
            assert_ne!(
                m.initial_margin,
                bid_branch + ask_branch,
                "the two sides must not add"
            );
        }
    }

    /// ooIM is the DIFFERENCE OF TWO ROUND_UPs, never `ROUND_UP` of a difference. Pinned on a
    /// case where the two disagree by exactly 1 unit: `|N| = 9`, combined = 31, `L = 4` ⇒
    /// `ceil(31/4) − ceil(9/4) = 8 − 3 = 5`, whereas the convenience form
    /// `ceil((31 − 9)/4) = ceil(5.5) = 6`. A parity checker built on the convenience form
    /// mis-reports by one unit (`binance-margin-verified-model.md` §1.1).
    #[test]
    fn oo_im_is_a_difference_of_round_ups_not_a_round_up_of_a_difference() {
        // N = 9 long, Bid = 22 ⇒ bid branch 31, ask branch 9 ⇒ combined 31.
        let m = open_order_margin(9, 22, 0, 4).unwrap();
        assert_eq!((m.position_initial_margin, m.initial_margin), (3, 8));
        assert_eq!(m.open_order_initial_margin, 5);
        // The convenience form would say 6 — 1 unit too strict.
        assert_ne!(m.open_order_initial_margin, (31u128 - 9).div_ceil(4));
    }

    /// **The tier table is NOT an input to ooIM.** There is exactly one ooIM definition and it
    /// divides by the POSITION'S OWN leverage, whatever tier the combined notional lands in.
    ///
    /// A tier-capped second variant existed briefly (Phase 1) and was rejected — see the
    /// "Why no tier cap" note on [`open_order_margin`]. This test pins the consequence with the
    /// numbers that variant used to produce, so a reintroduction is a visible failure and not a
    /// silent tightening: with `N = 999_999`, `Bid = 1` and `L = 10`, the combined notional is
    /// exactly 1_000_000. Had a table `[(0, 10x), (1_000_000, 2x)]` been consulted, `L` would have
    /// been capped 10 → 2 and IM would read 500_000 with ooIM 0. It does not: IM stays
    /// `ceil(1_000_000 / 10) = 100_000` and ooIM `100_000 − ceil(999_999/10) = 100_000 − 100_000
    /// = 0`.
    #[test]
    fn the_position_leverage_is_used_uncapped_by_any_tier() {
        let no_orders = open_order_margin(999_999, 0, 0, 10).unwrap();
        assert_eq!(
            (no_orders.effective_leverage, no_orders.initial_margin),
            (10, 100_000)
        );
        let over_boundary = open_order_margin(999_999, 1, 0, 10).unwrap();
        assert_eq!(
            over_boundary.effective_leverage, 10,
            "leverage must NOT be lowered by the combined notional"
        );
        assert_eq!(over_boundary.initial_margin, 100_000); // ceil(1_000_000 / 10)
        assert_ne!(
            over_boundary.initial_margin, 500_000,
            "500_000 is the tier-capped answer the rejected variant gave"
        );
        // The only leverage input is the argument: the same inputs at L = 2 DO give the capped
        // numbers, proving the difference above is the leverage and nothing else.
        let at_two = open_order_margin(999_999, 1, 0, 2).unwrap();
        assert_eq!(
            (at_two.initial_margin, u128::from(at_two.position_initial_margin)),
            (500_000, 500_000)
        );
    }

    /// Leverage 0 is floored at 1 rather than dividing by zero (a defaulted or corrupt
    /// `pos.leverage` must not trap).
    #[test]
    fn zero_leverage_is_floored_at_one() {
        assert_eq!(at(0, 1_000, 0, 0), (0, 1_000, 1_000));
        let m = open_order_margin(0, 1_000, 0, 0).unwrap();
        assert_eq!((m.effective_leverage, m.initial_margin), (1, 1_000));
    }

    /// Extremes are EXACT, never a wrap and never a refusal (T2). `|N| ~ 2^63` plus `Bid ~ 2^64` is
    /// past `u64` after a leverage-1 divide; it used to be refused ("initial margin exceeds u64").
    /// `IM` and `ooIM` are `u128` now, and nothing narrows.
    #[test]
    fn extreme_inputs_are_exact_in_u128() {
        let m = open_order_margin(i64::MAX, u64::MAX, 0, 1).unwrap();
        assert_eq!(
            (m.position_initial_margin, m.initial_margin, m.open_order_initial_margin),
            (9_223_372_036_854_775_807, 27_670_116_110_564_327_422, 18_446_744_073_709_551_615)
        );
        let m = open_order_margin(i64::MIN, 0, u64::MAX, 1).unwrap();
        assert_eq!(
            (m.position_initial_margin, m.initial_margin, m.open_order_initial_margin),
            (9_223_372_036_854_775_808, 27_670_116_110_564_327_423, 18_446_744_073_709_551_615)
        );
        // ...and at a bigger leverage, still ordered.
        let m = open_order_margin(i64::MAX, u64::MAX, 0, 4).unwrap();
        assert!(m.initial_margin >= u128::from(m.position_initial_margin));
    }

    /// `IM >= PIM` for every sign/magnitude combination — the invariant that makes
    /// `open_order_initial_margin`'s subtraction total. Randomised, since it is a claim about all
    /// inputs rather than a hand case.
    #[test]
    fn initial_margin_never_falls_below_position_initial_margin() {
        let mut s: u64 = 0x00_1f_bd_a5_c0_de_00_11;
        let next = |s: &mut u64| {
            *s ^= *s << 13;
            *s ^= *s >> 7;
            *s ^= *s << 17;
            *s
        };
        for _ in 0..20_000 {
            let n = (next(&mut s) % 4_000_000_000) as i64 - 2_000_000_000;
            let bid = next(&mut s) % 4_000_000_000;
            let ask = next(&mut s) % 4_000_000_000;
            let lev = next(&mut s) % 100 + 1;
            let m = open_order_margin(n, bid, ask, lev).unwrap();
            assert!(
                m.initial_margin >= u128::from(m.position_initial_margin),
                "n={n} bid={bid} ask={ask} lev={lev}: IM {} < PIM {}",
                m.initial_margin,
                m.position_initial_margin
            );
            // ooIM == 0 exactly when the position branch already dominates.
            assert_eq!(
                m.open_order_initial_margin == 0,
                m.initial_margin == u128::from(m.position_initial_margin)
            );
        }
    }

    // ── SHORT side: CHARACTERISATION of an EXTRAPOLATION ────────────────────────────────────────
    //
    // ⚠️ Everything below pins OUR CHOICE, not a Binance measurement. All ten mainnet runs behind
    // this formula used a LONG position, so the form the joint `max()` takes on a SHORT has never
    // been observed; `misc/binance-margin-verified-model.md` §6 (「空头侧符号」) lists it as
    // extrapolated and docs commit `8d179c0` UPGRADED it to a BLOCKING open item. See the
    // corresponding section on [`open_order_margin`].
    //
    // A failure in this block therefore means "the short side moved", NOT "we diverged from
    // Binance" — there is no Binance number here to diverge from. If the ~0.064 USDT three-arm
    // probe of `misc/binance-flip-and-admission.md` §3.3 ever reports, THAT is the moment to
    // revisit these expectations; until then they are frozen deliberately.

    /// The short side is the EXACT MIRROR of the long side: `ooIM(N, Bid, Ask, L)` equals
    /// `ooIM(−N, Ask, Bid, L)` for every input, because `|−N + Ask| = |N − Ask|` and
    /// `|−N − Bid| = |N + Bid|` merely swap the two branches while `PIM = ROUND_UP(|N|/L)` is
    /// already sign-free.
    ///
    /// This is the single strongest statement available about our short side, and it is what makes
    /// the extrapolation *honest* rather than invented: we did not choose a short-side form at all,
    /// we chose to have no asymmetry. Randomised over both signs plus the hand cases, so a
    /// hand-written asymmetry anywhere in the function fails here rather than surviving as an
    /// "accident" nobody can tell from a decision.
    #[test]
    fn the_short_side_is_the_exact_mirror_of_the_long_side() {
        // Hand cases first, mirroring `long_with_bids_adds_but_long_with_asks_nets` term by term.
        let n = 1_000_000i64;
        for &(bid, ask, lev) in &[
            (400_000u64, 0u64, 2u64),
            (0, 400_000, 2),
            (0, 3_000_000, 2),
            (0, 1_000_000, 2),
            (200_000, 2_200_001, 1),
            (22, 0, 4),
            (999_999, 7, 7),
        ] {
            assert_eq!(
                at(n, bid, ask, lev),
                at(-n, ask, bid, lev),
                "mirror broken at bid={bid} ask={ask} lev={lev}"
            );
        }

        let mut s: u64 = 0x00_5f_5d_e5_1d_e0_00_23;
        let next = |s: &mut u64| {
            *s ^= *s << 13;
            *s ^= *s >> 7;
            *s ^= *s << 17;
            *s
        };
        for _ in 0..20_000 {
            let n = (next(&mut s) % 4_000_000_000) as i64 - 2_000_000_000;
            let bid = next(&mut s) % 4_000_000_000;
            let ask = next(&mut s) % 4_000_000_000;
            let lev = next(&mut s) % 100 + 1;
            // `-n` is always representable here (|n| <= 2e9), so the mirror is total.
            assert_eq!(
                at(n, bid, ask, lev),
                at(-n, ask, bid, lev),
                "mirror broken at n={n} bid={bid} ask={ask} lev={lev}"
            );
        }
    }

    /// A SHORT with resting BUYS that would CLOSE it: the buys net against the short exactly as
    /// sells net against a long, so `ooIM == 0` for every `Bid` up to twice the position — the
    /// short-side `ooIM == 0` BAND, with both of its endpoints.
    ///
    /// `N = −1_000_000`, `L = 2` ⇒ `PIM = 500_000`. The ask branch is `|−N| = 1_000_000` (constant,
    /// `Ask = 0`); the bid branch is `|−1_000_000 + Bid|`, which stays at or below `1_000_000`
    /// exactly while `Bid <= 2_000_000`. So:
    ///
    /// ```text
    /// Bid =         0  → exposure 1_000_000 (untouched)      ooIM 0
    /// Bid = 1_000_000  → exposure         0 (fully closed)   ooIM 0   ← cheapest point
    /// Bid = 2_000_000  → exposure 1_000_000 (mirrored)       ooIM 0   ← last free unit
    /// Bid = 2_000_001  → exposure 1_000_001                  ooIM 1   ← charging begins
    /// ```
    ///
    /// The band's existence on the SELL side against a long is Binance-measured (R7 accepted
    /// flipping sells at `ooIM = 0E-8`); on the BUY side against a short it is extrapolated.
    #[test]
    fn a_short_with_buys_that_close_it_is_free_across_the_whole_zero_band() {
        let n = -1_000_000i64;
        for bid in [0u64, 1, 500_000, 1_000_000, 1_500_000, 1_999_999, 2_000_000] {
            assert_eq!(at(n, bid, 0, 2), (500_000, 500_000, 0), "bid={bid}");
        }
        // One unit past the band the charge starts, and it starts at ROUND_UP(1/2) = 1, not 0.
        assert_eq!(at(n, 2_000_001, 0, 2), (500_000, 500_001, 1));
        assert_eq!(at(n, 2_000_002, 0, 2), (500_000, 500_001, 1));
        // At leverage 1 the same boundary is exact to the unit.
        assert_eq!(at(n, 2_000_000, 0, 1), (1_000_000, 1_000_000, 0));
        assert_eq!(at(n, 2_000_001, 0, 1), (1_000_000, 1_000_001, 1));
    }

    /// A SHORT whose resting BUYS FLIP it: past twice the position the buys stop hedging and start
    /// building a LONG, and the joint `max()` charges the residual long exposure that would remain
    /// after the flip — not the whole buy leg.
    ///
    /// `N = −1_000_000`, `Bid = 3_000_000`, `L = 2`: `|−1e6 + 3e6| = 2e6` ⇒ `IM = 1_000_000`,
    /// `PIM = 500_000` ⇒ `ooIM = 500_000`. Charging the whole 3e6 buy leg would have been
    /// `1_500_000`, i.e. 3× — the netting is the whole point of the joint form.
    #[test]
    fn a_short_with_buys_that_flip_it_is_charged_only_the_residual_exposure() {
        let n = -1_000_000i64;
        assert_eq!(at(n, 3_000_000, 0, 2), (500_000, 1_000_000, 500_000));
        // The residual, not the leg: ooIM is 500_000, a THIRD of ROUND_UP(Bid/L) = 1_500_000.
        assert_eq!(at(n, 3_000_000, 0, 2).2, 500_000);
        assert_ne!(at(n, 3_000_000, 0, 2).2, 1_500_000);
        // ...and it is the exact mirror of the long-with-flipping-sells case already pinned in
        // `long_with_bids_adds_but_long_with_asks_nets`.
        assert_eq!(at(n, 3_000_000, 0, 2), at(-n, 0, 3_000_000, 2));
    }

    /// A SHORT with resting SELLS: the sells COMPOUND the short, so every unit is charged from the
    /// first — the mirror of a long with resting buys.
    ///
    /// `N = −1_000_000`, `L = 2`. The bid branch is `|−N| = 1_000_000` constant; the ask branch is
    /// `|−1_000_000 − Ask| = 1_000_000 + Ask`, which wins for every `Ask > 0`. So
    /// `ooIM = ROUND_UP((1_000_000 + Ask)/2) − 500_000`, linear with no free band at all.
    #[test]
    fn a_short_with_sells_compounds_from_the_very_first_unit() {
        let n = -1_000_000i64;
        assert_eq!(
            at(n, 0, 0, 2),
            (500_000, 500_000, 0),
            "no orders, no charge"
        );
        // ROUND_UP: even ONE unit of extra exposure costs a whole unit of margin.
        assert_eq!(at(n, 0, 1, 2), (500_000, 500_001, 1));
        assert_eq!(at(n, 0, 400_000, 2), (500_000, 700_000, 200_000));
        assert_eq!(at(n, 0, 3_000_000, 2), (500_000, 2_000_000, 1_500_000));
        // Mirror of the long-with-buys row.
        assert_eq!(at(n, 0, 400_000, 2), at(-n, 400_000, 0, 2));
    }

    /// The branch switch ON A SHORT — the mirror of
    /// `the_max_switches_branch_at_the_crossing_point`, walked one unit at a time so the crossing
    /// is pinned and not merely bracketed.
    ///
    /// `N = −1_000_000`, `Ask = 200_000` ⇒ the ASK branch is `|−1e6 − 2e5| = 1_200_000`, constant.
    /// The BID branch is `|−1_000_000 + Bid|`, which reaches `1_200_000` at `Bid = 2_200_000`. So
    /// the ask branch wins below that, they TIE there, and the bid branch takes over beyond.
    #[test]
    fn the_max_switches_branch_at_the_crossing_point_on_a_short() {
        let (n, ask) = (-1_000_000i64, 200_000u64);
        let ask_branch = 1_200_000u128;
        for (bid, want) in [
            (2_199_998u64, ask_branch),
            (2_199_999, ask_branch),
            (2_200_000, ask_branch), // tie: |−1e6 + 2.2e6| == 1.2e6
            (2_200_001, 1_200_001),  // bid branch takes over, by exactly 1
            (2_200_002, 1_200_002),
        ] {
            let m = open_order_margin(n, bid, ask, 1).unwrap();
            assert_eq!(m.initial_margin, want, "bid={bid}");
            let bid_branch = (n as i128 + bid as i128).unsigned_abs();
            assert_eq!(m.initial_margin, ask_branch.max(bid_branch), "bid={bid}");
            assert_ne!(
                m.initial_margin,
                ask_branch + bid_branch,
                "the two sides must not add"
            );
        }
    }
}

#[cfg(test)]
mod estimated_settle_price_tests {
    use super::*;

    // ── estimated settle price ───────────────────────────────────────────────

    /// `r = 0` is the identity: nothing to discount out.
    #[test]
    fn a_zero_funding_rate_leaves_the_mark_alone() {
        assert_eq!(calc_estimated_settle_price(90_000_000_000, 0), 90_000_000_000);
    }

    /// A premium (`r > 0`) discounts DOWN, a discount (`r < 0`) lifts UP — and the two are not
    /// symmetric, because `1/(1+r)` is not `1−r`. Asserting the exact integers rather than a
    /// direction catches a sign error AND an `× (1−r)` approximation.
    #[test]
    fn the_premium_is_divided_out_not_subtracted() {
        // 1_000_000 × 1e6 / 1_007_500 = 992_555 (trunc)
        assert_eq!(calc_estimated_settle_price(1_000_000, 7_500), 992_555);
        // 1_000_000 × 1e6 / 992_500 = 1_007_556 (trunc)
        assert_eq!(calc_estimated_settle_price(1_000_000, -7_500), 1_007_556);
        // × (1 − r) would have given 992_500 / 1_007_500 — both off by ~55.
        assert_ne!(calc_estimated_settle_price(1_000_000, 7_500), 992_500);
    }

    /// The denominator cannot vanish or invert at any rate the clamp admits — that is what makes
    /// the division safe without a runtime guard on the hot path.
    #[test]
    fn the_denominator_is_positive_across_the_whole_clamped_range() {
        for r in [MIN_FUNDING_RATE, -1, 0, 1, MAX_FUNDING_RATE] {
            let p = calc_estimated_settle_price(50_000_000_000, r);
            assert!(p > 0, "r = {r} produced {p}");
            // Within 1% of the mark for any admissible rate.
            assert!(p.abs_diff(50_000_000_000) < 500_000_000, "r = {r} moved it too far");
        }
    }

    /// The guard is LIVE, not decoration: a rate outside the clamp zeroes or inverts the
    /// denominator, and this proves the debug assertion fires rather than the division proceeding.
    ///
    /// Unreachable through `calc_funding_rate` — which is why release keeps a silent floor
    /// (returns the mark) instead of panicking on the oracle path. Both the zeroed and the
    /// inverted denominator run in both profiles: a debug build must panic on each with the
    /// assertion's text (caught here, so the second case is reached too); a release build, the
    /// production profile, has no assertion and must take the floor on each.
    #[test]
    fn an_out_of_clamp_rate_trips_the_denominator_guard() {
        for rate in [-(FUNDING_RATE_ONE as i64), -(FUNDING_RATE_ONE as i64) - 1] {
            let got = std::panic::catch_unwind(|| calc_estimated_settle_price(1_000_000, rate));
            if cfg!(debug_assertions) {
                let payload = got.expect_err("a debug build must trip the denominator guard");
                let text = payload
                    .downcast_ref::<String>()
                    .map(String::as_str)
                    .or_else(|| payload.downcast_ref::<&str>().copied())
                    .unwrap_or_default();
                assert!(
                    text.contains("inverted the denominator"),
                    "rate {rate}: panicked with the wrong text: {text:?}"
                );
            } else {
                let price = got.expect("a release build has no assertion to panic on");
                assert_eq!(price, 1_000_000, "rate {rate}: the floor returns the mark");
            }
        }
    }
}


#[cfg(test)]
mod book_index_ewma_tests {
    use super::*;

    // TSLA-shaped market: price_decimals = 2, so one price unit is $0.01.
    const MAX_PRICE: u64 = 10_000_000; // $100,000.00
    const TICK: u64 = 15; // the oracle cadence these markets run at

    fn usd(dollars: f64) -> u64 {
        (dollars * 100.0).round() as u64
    }

    #[test]
    fn alpha_at_the_oracle_cadence_tracks_the_true_exponential() {
        // 1 - e^(-15/1800) = 0.0082986... -> 8_299 in ALPHA_ONE units.
        let a = ewma_alpha(TICK);
        assert_eq!(a, 8_333, "linearised alpha at a 15s tick");
        let err = (a - 8_299).abs() as f64 / 8_299.0;
        assert!(err < 0.005, "within 0.5% of the true exponential, got {err}");
    }

    #[test]
    fn alpha_is_capped_only_after_an_outage_and_never_negative() {
        assert_eq!(ewma_alpha(0), 0, "no elapsed time, no movement");
        assert!(
            ewma_alpha(170) < ALPHA_CAP,
            "cap must not bind at the normal cadence"
        );
        assert_eq!(ewma_alpha(171), ALPHA_CAP, "cap binds at ~171s");
        assert_eq!(
            ewma_alpha(86_400),
            ALPHA_CAP,
            "a day-long gap still moves at most one cap step"
        );
        assert_eq!(ewma_alpha(u64::MAX), ALPHA_CAP, "no overflow on an absurd gap");
    }

    #[test]
    fn index_inside_the_spread_is_a_deadband() {
        let s = usd(366.00);
        assert_eq!(
            book_impact_delta(usd(365.90), usd(366.10), s),
            0,
            "strictly inside"
        );
        assert_eq!(book_impact_delta(s, usd(366.10), s), 0, "sitting on the bid");
        assert_eq!(book_impact_delta(usd(365.90), s, s), 0, "sitting on the ask");
    }

    #[test]
    fn a_book_entirely_past_the_index_drags_it_that_way() {
        let s = usd(366.00);
        assert_eq!(book_impact_delta(usd(366.50), usd(366.60), s), 50);
        assert_eq!(book_impact_delta(usd(365.40), usd(365.50), s), -50);
    }

    #[test]
    fn an_empty_side_collapses_to_the_side_that_exists() {
        let s = usd(366.00);
        // Empty bid must NOT be read as a zero-priced bid, and empty ask must NOT be read as a
        // zero-priced offer — the latter would drag the index to the floor every tick.
        assert_eq!(book_impact_delta(0, usd(366.50), s), 50, "ask-only tracks the ask");
        assert_eq!(book_impact_delta(0, usd(365.50), s), -50, "ask-only, below");
        assert_eq!(book_impact_delta(usd(366.50), 0, s), 50, "bid-only tracks the bid");
        assert_eq!(book_impact_delta(usd(365.50), 0, s), -50, "bid-only, below");
        assert_eq!(book_impact_delta(0, 0, s), 0, "no quotes at all: do not move");
    }

    #[test]
    fn a_crossed_book_contributes_nothing_rather_than_something_arbitrary() {
        let s = usd(366.00);
        assert_eq!(book_impact_delta(usd(367.00), usd(365.00), s), 0);
    }

    /// REGRESSION. Updating the index in its own units truncates every sub-unit step to zero,
    /// and because the truncated value is the next tick's input the oracle stalls FOREVER
    /// rather than merely rounding. It fails silently — no error, no panic, the feed simply
    /// appears not to work. The scaled accumulator is the fix; this pins that it is needed.
    #[test]
    fn a_sub_unit_step_stalls_without_the_scaled_accumulator() {
        let bid = usd(366.50);
        let start = usd(366.00);
        let alpha = ewma_alpha(TICK);

        let mut naive = start;
        for _ in 0..8 {
            let ipd = book_impact_delta(bid, bid, naive);
            naive = (naive as i128 + alpha * ipd / ALPHA_ONE) as u64;
        }
        assert_eq!(
            naive, start,
            "naive form is frozen — this is the bug being prevented"
        );

        let mut scaled = scaled_from_index(start);
        for _ in 0..8 {
            let ipd = book_impact_delta(bid, bid, index_from_scaled(scaled));
            scaled = ewma_index_step(scaled, alpha, ipd, MAX_PRICE);
        }
        assert!(
            index_from_scaled(scaled) > start,
            "scaled form advances: {} -> {}",
            start,
            index_from_scaled(scaled)
        );
    }

    #[test]
    fn a_falling_book_does_not_underflow_the_accumulator() {
        // ipd is signed; a u128 accumulator would wrap to its ceiling instead of going down.
        let ask = usd(300.00);
        let mut scaled = scaled_from_index(usd(366.00));
        for _ in 0..200 {
            let ipd = book_impact_delta(ask, ask, index_from_scaled(scaled));
            scaled = ewma_index_step(scaled, ewma_alpha(TICK), ipd, MAX_PRICE);
        }
        let got = index_from_scaled(scaled);
        assert!(
            got < usd(366.00) && got > usd(299.00),
            "descends toward the ask, got {got}"
        );
    }

    #[test]
    fn the_step_is_clamped_into_the_markets_legal_price_range() {
        let hi = ewma_index_step(scaled_from_index(MAX_PRICE), ALPHA_CAP, i128::MAX, MAX_PRICE);
        assert_eq!(index_from_scaled(hi), MAX_PRICE);
        // 0 would divide-by-zero the premium index, which panics the node in release.
        let lo = ewma_index_step(scaled_from_index(1), ALPHA_CAP, i128::MIN, MAX_PRICE);
        assert!(index_from_scaled(lo) >= 1, "index must never reach 0");
    }

    #[test]
    fn convergence_is_monotone_and_lands_on_the_book() {
        let target = usd(370.00);
        let mut scaled = scaled_from_index(usd(366.00));
        let mut prev = index_from_scaled(scaled);
        for _ in 0..4_000 {
            let ipd = book_impact_delta(target, target, index_from_scaled(scaled));
            scaled = ewma_index_step(scaled, ewma_alpha(TICK), ipd, MAX_PRICE);
            let now = index_from_scaled(scaled);
            assert!(now >= prev, "monotone toward the target");
            prev = now;
        }
        assert_eq!(prev, target, "settles exactly on the quote, no permanent residual");
    }

    #[test]
    fn half_the_gap_is_covered_in_roughly_the_time_constant() {
        // tau*ln2 = 1800*0.693 = ~1248s = ~83 ticks of 15s.
        let target = usd(376.00);
        let start = usd(366.00);
        let mut scaled = scaled_from_index(start);
        for _ in 0..83 {
            let ipd = book_impact_delta(target, target, index_from_scaled(scaled));
            scaled = ewma_index_step(scaled, ewma_alpha(TICK), ipd, MAX_PRICE);
        }
        let covered = (index_from_scaled(scaled) - start) as f64 / (target - start) as f64;
        assert!(
            (0.45..0.55).contains(&covered),
            "half-life sanity, covered {covered}"
        );
    }

    #[test]
    fn scaling_round_trips_and_truncates_only_at_the_boundary() {
        for px in [1u64, 2, usd(0.07), usd(366.00), usd(99_999.99), MAX_PRICE] {
            assert_eq!(index_from_scaled(scaled_from_index(px)), px);
        }
        let s = scaled_from_index(usd(366.00)) + INDEX_SCALE / 2;
        assert_eq!(index_from_scaled(s), usd(366.00));
    }

    #[test]
    fn the_ramp_starts_at_the_book_price_and_lands_exactly_on_the_feed() {
        let (from, to) = (usd(350.00), usd(380.00));
        assert_eq!(
            index_ramp_blend(from, to, 0, INDEX_RAMP_SECS),
            from,
            "continuous at handover"
        );
        assert_eq!(
            index_ramp_blend(from, to, INDEX_RAMP_SECS, INDEX_RAMP_SECS),
            to,
            "lands exactly"
        );
        assert_eq!(
            index_ramp_blend(from, to, 10_000, INDEX_RAMP_SECS),
            to,
            "past the window"
        );
        assert_eq!(index_ramp_blend(from, to, 0, 0), to, "zero window snaps");
        let mid = index_ramp_blend(from, to, INDEX_RAMP_SECS / 2, INDEX_RAMP_SECS);
        assert_eq!(mid, usd(365.00), "linear midpoint");
    }

    #[test]
    fn the_ramp_is_monotone_downward_too_and_never_underflows() {
        let (from, to) = (usd(380.00), usd(350.00));
        let mut prev = index_ramp_blend(from, to, 0, INDEX_RAMP_SECS);
        for t in 1..=INDEX_RAMP_SECS {
            let now = index_ramp_blend(from, to, t, INDEX_RAMP_SECS);
            assert!(now <= prev, "monotone down");
            prev = now;
        }
        assert_eq!(prev, to);

        // The delta truncates toward zero, so a sub-unit step leaves the value at `from`
        // rather than stepping early — it still LANDS on `to` at the window edge.
        assert_eq!(index_ramp_blend(1, 0, 1, 2), 1, "sub-unit step holds at from");
        assert_eq!(index_ramp_blend(1, 0, 2, 2), 0, "and lands at to");

        // |delta| <= |to - from| because elapsed <= window, so the blend can never leave the
        // interval — pin that at the boundary where an underflow would show up.
        for t in 0..=4u64 {
            assert!(index_ramp_blend(2, 0, t, 4) <= 2, "never above from");
        }
    }
}

#[cfg(test)]
mod price_basis_ewma_tests {
    use super::*;

    const INDEX: u64 = 36_600; // $366.00 at price_decimals = 2
    const TICK: u64 = 15;

    #[test]
    fn basis_alpha_uses_its_own_time_constant_and_saturates_at_one() {
        assert_eq!(basis_alpha(0), 0);
        assert_eq!(basis_alpha(TICK), 100_000, "15s against tau=150s is 10%");
        assert_eq!(basis_alpha(150), ALPHA_ONE, "one tau linearises to a full step");
        assert_eq!(
            basis_alpha(86_400),
            ALPHA_ONE,
            "a long gap snaps: a stale basis has no claim to authority"
        );
        assert_eq!(basis_alpha(u64::MAX), ALPHA_ONE, "no overflow");
    }

    #[test]
    fn top_of_book_mid_never_treats_an_empty_side_as_a_price() {
        assert_eq!(top_of_book_mid(0, 0), 0, "no quotes = no observation");
        assert_eq!(top_of_book_mid(0, 36_700), 36_700, "ask-only");
        assert_eq!(top_of_book_mid(36_500, 0), 36_500, "bid-only");
        assert_eq!(top_of_book_mid(36_500, 36_700), 36_600, "two-sided mid");
        // Matches book_impact_delta's rule exactly, so index and mark cannot disagree about
        // what the book is saying.
        assert_eq!(top_of_book_mid(0, 1), 1);
    }

    #[test]
    fn the_basis_converges_on_a_persistent_book_offset() {
        // Book sits 50 units (=$0.50) above the index and stays there.
        let mid = INDEX + 50;
        let mut b = (mid as i128 - INDEX as i128) * INDEX_SCALE as i128; // seeded
        for _ in 0..200 {
            b = step_price_basis(b, TICK, mid, INDEX);
        }
        assert_eq!(effective_basis(b, INDEX), 50, "settles on the real offset");
    }

    #[test]
    fn the_basis_decays_toward_a_new_offset_rather_than_jumping() {
        let mut b = 0i128;
        b = step_price_basis(b, TICK, INDEX + 1_000, INDEX);
        let first = effective_basis(b, INDEX);
        assert!(
            first > 0 && first < 1_000,
            "one 10% step moves part of the way, not all: got {first}"
        );
        assert_eq!(first, 100, "10% of a 1000-unit gap");
    }

    #[test]
    fn a_sub_unit_basis_step_accumulates_instead_of_stalling() {
        // 10% of a 5-unit gap is 0.5 units — would truncate to zero without the scaling.
        let mid = INDEX + 5;
        let mut b = 0i128;
        for _ in 0..3 {
            b = step_price_basis(b, TICK, mid, INDEX);
        }
        assert!(effective_basis(b, INDEX) > 0, "must not stall on a sub-unit step");
    }

    #[test]
    fn the_basis_is_bounded_by_max_basis_bps_in_both_directions() {
        let bound = (INDEX as i64) * MAX_BASIS_BPS as i64 / 10_000;
        // A book 10x the index away cannot pull price2 further than the clamp.
        let mut up = 0i128;
        let mut down = 0i128;
        for _ in 0..500 {
            up = step_price_basis(up, TICK, INDEX * 10, INDEX);
            down = step_price_basis(down, TICK, 1, INDEX);
        }
        assert_eq!(effective_basis(up, INDEX), bound, "clamped above");
        assert_eq!(effective_basis(down, INDEX), -bound, "clamped below");
    }

    #[test]
    fn a_negative_basis_does_not_wrap() {
        // The accumulator is signed; a book below the index must go negative, not to a ceiling.
        let mid = INDEX - 100;
        let mut b = 0i128;
        for _ in 0..200 {
            b = step_price_basis(b, TICK, mid, INDEX);
        }
        assert_eq!(effective_basis(b, INDEX), -100);
    }

    #[test]
    fn a_long_gap_snaps_the_basis_to_the_current_observation() {
        let mut b = (500i128) * INDEX_SCALE as i128; // stale +500 basis
        b = step_price_basis(b, 86_400, INDEX - 20, INDEX); // a day later, book is 20 below
        assert_eq!(
            effective_basis(b, INDEX),
            -20,
            "a day-old basis is discarded, not averaged in"
        );
    }
}

/// v44 V1: [`bound_basis`], the one bound both basis modes share (`docs/perpdex-v44-spec.md` §2.1,
/// §7.2 V1 item 1). `effective_basis` keeps its results: `price_basis_ewma_tests` above pins them
/// unchanged, and the last test here checks the two forms against each other directly.
#[cfg(test)]
mod bound_basis_tests {
    use super::*;

    #[test]
    fn the_bound_is_symmetric_and_inclusive() {
        // index 10_000: bound ⌊10_000 · 300 / 10_000⌋ = 300.
        assert_eq!(basis_bound(10_000), 300);
        for (basis, want) in [
            (0, 0),
            (299, 299),
            (300, 300),
            (301, 300),
            (1_000, 300),
            (-299, -299),
            (-300, -300),
            (-301, -300),
            (-1_000, -300),
        ] {
            assert_eq!(bound_basis(basis, 10_000), want, "basis {basis}");
            assert_eq!(bound_basis(-basis, 10_000), -want, "symmetric at {basis}");
        }
    }

    #[test]
    fn the_bound_floors() {
        // ⌊10_033 · 3 / 100⌋ = ⌊300.99⌋ = 300; ⌊10_034 · 3 / 100⌋ = ⌊301.02⌋ = 301.
        assert_eq!(basis_bound(10_033), 300);
        assert_eq!(bound_basis(1_000, 10_033), 300);
        assert_eq!(bound_basis(-1_000, 10_033), -300);
        assert_eq!(basis_bound(10_034), 301);
        assert_eq!(bound_basis(1_000, 10_034), 301);
    }

    #[test]
    fn an_index_below_34_bounds_the_basis_to_zero() {
        // ⌊33 · 300 / 10_000⌋ = 0, ⌊34 · 300 / 10_000⌋ = 1: price2 is the index below 34.
        for index in [0u64, 1, 2, 33] {
            assert_eq!(basis_bound(index), 0, "index {index}");
            assert_eq!(bound_basis(5, index), 0, "index {index}");
            assert_eq!(bound_basis(-5, index), 0, "index {index}");
            assert_eq!(bound_basis(i128::MAX, index), 0, "index {index}");
            assert_eq!(bound_basis(i128::MIN, index), 0, "index {index}");
        }
        assert_eq!(basis_bound(34), 1);
        assert_eq!(bound_basis(5, 34), 1);
        assert_eq!(bound_basis(-5, 34), -1);
    }

    #[test]
    fn i128_extremes_saturate_to_the_bound() {
        let top = basis_bound(u64::MAX);
        // ⌊u64::MAX · 3 / 100⌋, exact; far inside i64.
        assert_eq!(top as u128, (u64::MAX as u128) * 3 / 100);
        assert!(top < i64::MAX as u64);
        assert_eq!(bound_basis(i128::MAX, u64::MAX), top as i64);
        assert_eq!(bound_basis(i128::MIN, u64::MAX), -(top as i64));
        assert_eq!(bound_basis(i128::MAX, 10_000), 300);
        assert_eq!(bound_basis(i128::MIN, 10_000), -300);
        // A basis already inside the bound passes through unchanged at any index.
        assert_eq!(bound_basis(i64::MAX as i128, u64::MAX), top as i64);
        assert_eq!(bound_basis(-12_345, u64::MAX), -12_345);
    }

    #[test]
    fn bound_basis_is_idempotent() {
        for index in [0u64, 33, 34, 10_000, 10_033, 1_000_000, u64::MAX] {
            for basis in [i128::MIN, -1_000_000, -301, -1, 0, 1, 301, 1_000_000, i128::MAX] {
                let once = bound_basis(basis, index);
                assert_eq!(bound_basis(i128::from(once), index), once, "{basis} @ {index}");
            }
        }
    }

    /// `effective_basis` = round-half-away de-scaling, then `bound_basis`: the same values as the
    /// v43 inline clamp (`clamp(±⌊index · 300 / 10_000⌋)` on `i128`, then to `i64`) over a spread
    /// of scaled bases and indexes, the bound's edges included.
    #[test]
    fn effective_basis_keeps_the_v43_results() {
        fn v43(basis_scaled: i128, index_price: u64) -> i64 {
            let scale = INDEX_SCALE as i128;
            let half = scale / 2;
            let basis = if basis_scaled >= 0 {
                (basis_scaled + half) / scale
            } else {
                (basis_scaled - half) / scale
            };
            let bound = (index_price as i128).saturating_mul(MAX_BASIS_BPS as i128) / 10_000;
            basis.clamp(-bound, bound).clamp(i64::MIN as i128, i64::MAX as i128) as i64
        }
        let scale = INDEX_SCALE as i128;
        for index in [0u64, 1, 33, 34, 10_000, 10_033, 36_600, 1_000_000, u64::MAX] {
            let bound = basis_bound(index) as i128;
            for basis_scaled in [
                0,
                1,
                -1,
                scale / 2,
                -(scale / 2),
                scale / 2 - 1,
                -(scale / 2) + 1,
                bound * scale,
                -bound * scale,
                (bound + 1) * scale,
                -(bound + 1) * scale,
                bound * scale + scale / 2,
                -bound * scale - scale / 2,
                1_000_000 * scale,
                i64::MAX as i128 * scale,
                i64::MIN as i128 * scale,
            ] {
                assert_eq!(
                    effective_basis(basis_scaled, index),
                    v43(basis_scaled, index),
                    "{basis_scaled} @ {index}"
                );
            }
        }
    }
}

#[cfg(test)]
mod trading_fee_ppm_tests {
    use super::{calc_trading_fee, FEE_PPM_DENOMINATOR, MAX_FEE_PPM};

    /// A positive rate in ppm charges EXACTLY what the same rate in basis points did, ×100:
    /// `floor(n·100r / 1e6) == floor(n·r / 1e4)`. This is what lets the bps → ppm move rescale a
    /// fee schedule without moving a single fee. Exhaustive over every bps rate up to the old
    /// 1_000 bps ceiling, against notionals chosen to sit on, just below and just above every
    /// truncation boundary, plus a deterministic pseudo-random spread up to `u64::MAX / 2`.
    #[test]
    fn a_ppm_rate_reproduces_the_bps_fee_exactly() {
        let mut notionals: Vec<u64> = vec![0, 1, 9_999, 10_000, 10_001, 99_999_999, 100_000_001];
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        for _ in 0..2_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            notionals.push(x >> 1);
        }
        for bps in 0..=1_000u64 {
            for &n in &notionals {
                let old = (n as u128 * bps as u128 / 10_000) as u64;
                assert_eq!(calc_trading_fee(n, bps * 100).unwrap(), old, "n = {n}, {bps} bps");
            }
        }
    }

    #[test]
    fn the_rate_unit_is_parts_per_million_and_the_ceiling_is_ten_percent() {
        assert_eq!(FEE_PPM_DENOMINATOR, 1_000_000);
        assert_eq!(MAX_FEE_PPM, 100_000);
        // 1 ppm of 1 USDC (1e6 micro) is one micro-unit; the floor drops anything below it.
        assert_eq!(calc_trading_fee(1_000_000, 1).unwrap(), 1);
        assert_eq!(calc_trading_fee(999_999, 1).unwrap(), 0);
        assert_eq!(calc_trading_fee(1_000_000, MAX_FEE_PPM).unwrap(), 100_000);
        // u64 notional × the ceiling stays inside the u128 product.
        assert_eq!(
            calc_trading_fee(u64::MAX, MAX_FEE_PPM).unwrap(),
            (u64::MAX as u128 * 100_000 / 1_000_000) as u64
        );
    }
}

#[cfg(test)]
mod funding_boundary_tests {
    use super::next_funding_boundary_after;

    /// The loop `next_funding_boundary_after` replaces, verbatim but for its error type (and a
    /// guard against the zero-interval spin, which the closed form reports as `None`).
    fn reference(mut next: u64, now: u64, interval: u64) -> Option<u64> {
        if interval == 0 && next <= now {
            return None;
        }
        while next <= now {
            next = next.checked_add(interval)?;
        }
        Some(next)
    }

    const MAX: u64 = u64::MAX;

    /// `(next, now, interval) → expected`, the exact boundaries included.
    const CASES: [(u64, u64, u64, Option<u64>); 12] = [
        (30, 60, 15, Some(75)),
        (30, 30, 15, Some(45)),
        (30, 44, 15, Some(45)),
        (30, 45, 15, Some(60)),
        // A year of one-second epochs.
        (1_001, 31_537_000, 1, Some(31_537_001)),
        // Already in the future: unchanged.
        (28_800, 28_799, 28_800, Some(28_800)),
        // The step past the top of u64.
        (MAX - 5, MAX - 1, 10, None),
        (MAX - 20, MAX - 15, 10, Some(MAX - 10)),
        // Eight-hour epochs, three missed (the next boundary lands one second after `now`), and
        // four missed exactly on a boundary.
        (1_700_006_400, 1_700_006_400 + 3 * 28_800 + 7_199, 28_800, Some(1_700_121_600)),
        (1_700_006_400, 1_700_006_400 + 4 * 28_800, 28_800, Some(1_700_150_400)),
        // Funding off: a future boundary stands, a due one has no successor.
        (5, 4, 0, Some(5)),
        (5, 5, 0, None),
    ];

    #[test]
    fn the_closed_form_equals_the_loop_on_the_boundary_table() {
        for (next, now, interval, expected) in CASES {
            let got = next_funding_boundary_after(next, now, interval);
            assert_eq!(got, expected, "({next}, {now}, {interval})");
            assert_eq!(got, reference(next, now, interval), "({next}, {now}, {interval}) vs loop");
        }
    }

    /// A seeded sweep against the loop, with gaps kept short enough for the loop to run.
    #[test]
    fn the_closed_form_equals_the_loop_on_a_random_sweep() {
        let mut x: u64 = 0x2545_F491_4F6C_DD1D;
        let mut rnd = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for _ in 0..20_000 {
            let interval = 1 + rnd() % 100_000;
            // Near the top of u64 one case in eight, so the overflow branch is exercised too.
            let base = if rnd() % 8 == 0 { MAX - rnd() % (2 * interval) } else { rnd() >> 4 };
            let next = base;
            let now = next.saturating_add(rnd() % (interval * 50)).saturating_sub(rnd() % interval);
            assert_eq!(
                next_funding_boundary_after(next, now, interval),
                reference(next, now, interval),
                "({next}, {now}, {interval})"
            );
        }
    }

    /// The gap the loop could not survive: a millisecond-scale `now` on one-second epochs is
    /// answered without iterating.
    #[test]
    fn a_huge_gap_is_one_step() {
        let ms = 1_700_000_000_000;
        assert_eq!(next_funding_boundary_after(1_001, ms, 1), Some(ms + 1));
        assert_eq!(next_funding_boundary_after(0, MAX - 1, 1), Some(MAX));
        assert_eq!(next_funding_boundary_after(0, MAX, 1), None);
    }
}
