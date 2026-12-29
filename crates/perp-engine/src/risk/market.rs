//! Market management: add / update a market and its margin tiers, and the market reads.

use super::*;

// ── Admin: market management ──────────────────────────────────────────────────

/// `addMarket(uint64 marketId, uint32 baseDecimals, uint32 priceDecimals, uint64 tickSize, uint64 stepSize, uint64 minQuantity, uint64 maxQuantity, uint64 maxPrice, uint64 priceUpdateInterval, uint64 fundingInterval, int64 interestRate)`
pub fn run_add_market<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = addMarketCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("addMarket: invalid calldata"))?;

    require_admin_or_market_manager(caller, context)?;

    if storage::load_market_ref(context, args.marketId)?.is_some() {
        return Err(perp_err("addMarket: market already exists"));
    }
    if args.priceDecimals > 18 {
        return Err(perp_err("addMarket: priceDecimals must be <= 18"));
    }
    validate_market_bounds(
        "addMarket",
        args.baseDecimals,
        args.priceDecimals,
        args.maxQuantity,
        args.maxPrice,
    )?;
    if args.tickSize == 0 || args.stepSize == 0 || args.minQuantity == 0 {
        return Err(perp_err("addMarket: tick/step/min must be > 0"));
    }
    if args.priceUpdateInterval == 0 {
        return Err(perp_err("addMarket: priceUpdateInterval must be > 0"));
    }
    validate_funding_config(
        "addMarket",
        args.priceUpdateInterval,
        args.fundingInterval,
        args.interestRate,
    )?;
    validate_liquidation_fee_rate("addMarket", args.liquidationFeeRateBps)?;
    validate_price_band("addMarket", args.priceBandBps)?;
    if args.maxQuantity < args.minQuantity {
        return Err(perp_err("addMarket: maxQuantity must be >= minQuantity"));
    }
    if args.maxQuantity % args.stepSize != 0 {
        return Err(perp_err(
            "addMarket: maxQuantity must be a multiple of stepSize",
        ));
    }
    if args.maxPrice < args.tickSize {
        return Err(perp_err("addMarket: maxPrice must be >= tickSize"));
    }
    if args.maxPrice % args.tickSize != 0 {
        return Err(perp_err(
            "addMarket: maxPrice must be a multiple of tickSize",
        ));
    }
    // A mandatory initial mark price lets the price band be active from block one
    // (no unpriced bootstrap window). It is overwritten by the first updateIndexPrice.
    if args.initialMarkPrice == 0 {
        return Err(perp_err("addMarket: initialMarkPrice must be > 0"));
    }
    if args.initialMarkPrice > args.maxPrice {
        return Err(perp_err("addMarket: initialMarkPrice exceeds maxPrice"));
    }
    if args.initialMarkPrice % args.tickSize != 0 {
        return Err(perp_err(
            "addMarket: initialMarkPrice must be a multiple of tickSize",
        ));
    }

    let market = Market {
        market_id: args.marketId,
        base_decimals: args.baseDecimals,
        price_decimals: args.priceDecimals,
        tick_size: args.tickSize,
        step_size: args.stepSize,
        min_quantity: args.minQuantity,
        max_quantity: args.maxQuantity,
        max_price: args.maxPrice,
        price_update_interval: args.priceUpdateInterval,
        // A new market starts NORMAL (spec D6 / Q3), as an `active` one did.
        status: crate::types::TRADING_STATUS_NORMAL,
        funding_interval: args.fundingInterval,
        interest_rate: args.interestRate,
        liquidation_fee_rate_bps: args.liquidationFeeRateBps,
        price_band_bps: args.priceBandBps,
        // mark_price now lives in the Market blob (was a separate save_mark_price call).
        mark_price: args.initialMarkPrice,
        // Born on the legacy window basis, like every market that already exists. A market is
        // opted into the EWMA basis afterwards by `setBasisMode`, for the same reason the tier
        // table is set by `setMarginTiers`: `addMarket` is already 14 args.
        basis_mode: crate::types::BASIS_MODE_WINDOW,
        // A brand-new market has no book and no positions, so no sweep has anything to defer.
        deferred_work: 0,
        cumulative_funding_index: 0,
        // `addMarket` is deliberately NOT grown to carry the tier table (it is already
        // 14 args with a fixed-offset signed layout). Every market is born single-tier
        // `[{0, DEFAULT_MAX_LEVERAGE}]` — maintenance rate 1/6, leverage cap 3 — and is
        // retuned afterwards by `setMarginTiers`.
        tiers: MarginTiers::default(),
        // Freeze-round spec Q4: a new market has NO default fee rates (0 / 0) until
        // `setMarketFeeRates` — the numbers live in the deploy configuration, not in the engine.
        // Provisioning calls it right after this `addMarket` (the market is tradable from here:
        // NORMAL, with an initial mark), so a maker that rests before it snapshots maker rate 0.
        maker_fee_ppm: 0,
        taker_fee_ppm: 0,
        // v44 V4 (spec Q25): every new market starts at the 10 USDC minimum order notional, stored
        // as the value in force (no "0 means default" convention), so `getMarketMinNotional`
        // always reports what applies. No event announces it — like the tiers, the basis mode and
        // the 0 / 0 fee rates above. Provisioning retunes it with `setMarketMinNotional`.
        min_notional: DEFAULT_MIN_NOTIONAL,
        // v46 C (spec Q44): no mark window. `initialMarkPrice` is an admin-set mark, not a
        // price, so the market is STALE until the oracle's first push: no new risk before it.
        mark_ts: 0,
    };
    storage::save_market(context, &market)?;

    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::MarketAdded {
            marketId: args.marketId,
            baseDecimals: args.baseDecimals,
            priceDecimals: args.priceDecimals,
            tickSize: args.tickSize,
            stepSize: args.stepSize,
            minQuantity: args.minQuantity,
            maxQuantity: args.maxQuantity,
            maxPrice: args.maxPrice,
            priceUpdateInterval: args.priceUpdateInterval,
            fundingInterval: args.fundingInterval,
            interestRate: args.interestRate,
            liquidationFeeRateBps: args.liquidationFeeRateBps,
            initialMarkPrice: args.initialMarkPrice,
            priceBandBps: args.priceBandBps,
        }
        .to_log_data(),
    });
    // ── NO `MarkPriceUpdated` HERE. DO NOT REINSTATE IT. ────────────────────────────────────────
    // The initial mark is published by `MarketAdded` above (`initialMarkPrice`), and a consumer has
    // to read `MarketAdded` anyway for symbol/decimals/tick, so the seed is free there.
    //
    // It used to emit one, on the theory that mark price should have a single event source for a
    // market's whole lifetime. It cannot, honestly: `addMarket` writes no `IndexPriceState`, so at
    // this point there is no index price, no `price1`/`price2` and no funding epoch — five of the
    // nine fields would be 0. They would be TRUE zeros, not placeholders, but that is not the
    // problem: it would make `MarkPriceUpdated` a type whose fields are only conditionally
    // meaningful, and a backend that handles every one of them uniformly would publish
    // `index = 0, rate = 0, nextFundingTime = 0` once per market with no error raised anywhere.
    // A silent special case on the hot path is worse than a second, obvious seeding source.
    //
    // Pinned by `risk::tests::add_market_emits_no_price_event`.

    Ok(Bytes::new())
}

/// `updateMarket`'s refusal of a `maxPrice` raise that an open position does not fit
/// (`math::position_value_fits_i64` at the new `maxPrice`, Q7). Nothing written.
pub(crate) const UPDATE_MARKET_POSITION_LIMIT_REJECT: &str =
    "updateMarket: maxPrice too high for an open position (its value there exceeds i64::MAX)";

/// `updateMarket(uint64 marketId, uint64 tickSize, uint64 stepSize, uint64 minQuantity, uint64 maxQuantity, uint64 maxPrice, uint64 priceUpdateInterval, uint64 fundingInterval, int64 interestRate, uint32 liquidationFeeRateBps, uint32 priceBandBps)`
///
/// Leaves the market's trading status alone: that is `setMarketStatus`'s alone to write.
pub fn run_update_market<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = updateMarketCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("updateMarket: invalid calldata"))?;

    require_admin_or_market_manager(caller, context)?;

    let mut market = storage::load_market(context, args.marketId)?
        .ok_or_else(|| perp_err("updateMarket: unknown market"))?;

    validate_market_bounds(
        "updateMarket",
        market.base_decimals,
        market.price_decimals,
        args.maxQuantity,
        args.maxPrice,
    )?;
    if args.tickSize == 0 || args.stepSize == 0 || args.minQuantity == 0 {
        return Err(perp_err("updateMarket: tick/step/min must be > 0"));
    }
    if args.priceUpdateInterval == 0 {
        return Err(perp_err("updateMarket: priceUpdateInterval must be > 0"));
    }
    validate_funding_config(
        "updateMarket",
        args.priceUpdateInterval,
        args.fundingInterval,
        args.interestRate,
    )?;
    validate_liquidation_fee_rate("updateMarket", args.liquidationFeeRateBps)?;
    validate_price_band("updateMarket", args.priceBandBps)?;
    if args.maxQuantity < args.minQuantity {
        return Err(perp_err("updateMarket: maxQuantity must be >= minQuantity"));
    }
    if args.maxQuantity % args.stepSize != 0 {
        return Err(perp_err(
            "updateMarket: maxQuantity must be a multiple of stepSize",
        ));
    }
    if args.maxPrice < args.tickSize {
        return Err(perp_err("updateMarket: maxPrice must be >= tickSize"));
    }
    if args.maxPrice % args.tickSize != 0 {
        return Err(perp_err(
            "updateMarket: maxPrice must be a multiple of tickSize",
        ));
    }
    // ── Raising maxPrice must keep every open position within the size bound (Q7) ──
    //
    // Each open holds its position to `math::position_fits_market` at the `maxPrice` of its day; a
    // higher `maxPrice` lets the mark and the fills climb to it, so a position that fits the old
    // ceiling may not fit the new one — and the first valuation past `i64` would fault where the
    // liquidation sweep cannot skip it. Refused instead, before any write. One registry walk
    // (a read per open position, the liquidation sweep's own scan), on an admin call, only when
    // the cap goes UP: lowering it can only make every position's AMOUNT fit better.
    //
    // ⚠️ Not its ENTRY BASIS. A position opened near the old ceiling keeps a `vQuote` close to
    // `i64::MAX`, and the bound at the lower `maxPrice` still lets it grow, so a later opening fill
    // can push `vQuote` past `i64`. That fault is the fill's, not the sweep's: a maker's is refused
    // like a K9 maker (`trading::settlement::settle_maker_fill_core`'s total trial — cancelled
    // `MakerInsolvent`), a taker's open reverts with it (second-round review, bound-vquote-2).
    if args.maxPrice > market.max_price {
        for user in storage::load_position_registry(context, args.marketId)? {
            let amount = storage::load_position_ref(context, user, args.marketId)?.amount;
            if !crate::math::position_value_fits_i64(
                args.maxPrice,
                amount,
                market.base_decimals,
                market.price_decimals,
            ) {
                return Err(perp_err(UPDATE_MARKET_POSITION_LIMIT_REJECT));
            }
        }
    }

    // ── A fundingInterval change moves the funding clock (SIDE-1) ──
    // Decided here, before the first write: two reads and one checked add, and only when the
    // interval changes — a call that keeps it reads and writes exactly what it always did.
    let clock = if args.fundingInterval != market.funding_interval {
        funding_clock_change(context, args.marketId, market.funding_interval, args.fundingInterval)?
    } else {
        FundingClockChange::default()
    };

    market.tick_size = args.tickSize;
    market.step_size = args.stepSize;
    market.min_quantity = args.minQuantity;
    market.max_quantity = args.maxQuantity;
    market.max_price = args.maxPrice;
    market.price_update_interval = args.priceUpdateInterval;
    market.funding_interval = args.fundingInterval;
    market.interest_rate = args.interestRate;
    market.liquidation_fee_rate_bps = args.liquidationFeeRateBps;
    market.price_band_bps = args.priceBandBps;
    // NOTE: `market.tiers` is deliberately absent here. The update is field-by-field over
    // the LOADED market, so the risk table survives verbatim — retuning tick/step/funding
    // can never reset it. Tiers move only through `setMarginTiers`.
    storage::save_market(context, &market)?;
    // After the Market, so `save_funding_state`'s index mirror reads the market just written (the
    // index does not move here, so the mirror is not rewritten).
    clock.apply(context, args.marketId)?;

    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::MarketUpdated {
            marketId: args.marketId,
            tickSize: args.tickSize,
            stepSize: args.stepSize,
            minQuantity: args.minQuantity,
            maxQuantity: args.maxQuantity,
            maxPrice: args.maxPrice,
            priceUpdateInterval: args.priceUpdateInterval,
            fundingInterval: args.fundingInterval,
            interestRate: args.interestRate,
            liquidationFeeRateBps: args.liquidationFeeRateBps,
            priceBandBps: args.priceBandBps,
        }
        .to_log_data(),
    });

    Ok(Bytes::new())
}

/// `setMarginTiers(uint64 marketId, uint64[] lowerBounds, uint32[] maxLeverages,
/// uint32[] maintMarginRatesPpm, uint64 notionalCap)`
///
/// Replaces a market's margin-tier table wholesale. ALL validation runs before the single
/// `save_market` (validate-then-apply: no genuine reject may follow a write; the call's undo
/// backstop is for the unexpected, not for business rejects). Each invariant carries its own error
/// string.
pub fn run_set_margin_tiers<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = setMarginTiersCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("setMarginTiers: invalid calldata"))?;

    require_admin_or_market_manager(caller, context)?;

    let mut market = storage::load_market(context, args.marketId)?
        .ok_or_else(|| perp_err("setMarginTiers: unknown market"))?;

    // ── validate (every check precedes the write) ──
    if args.lowerBounds.len() != args.maxLeverages.len() {
        return Err(perp_err(
            "setMarginTiers: lowerBounds and maxLeverages length mismatch",
        ));
    }
    if args.lowerBounds.is_empty() {
        return Err(perp_err("setMarginTiers: at least one tier required"));
    }
    if args.lowerBounds.len() > MAX_MARGIN_TIERS {
        return Err(perp_err(format!(
            "setMarginTiers: at most {MAX_MARGIN_TIERS} tiers allowed"
        )));
    }
    if args.lowerBounds[0] != 0 {
        return Err(perp_err("setMarginTiers: first tier must start at 0"));
    }
    if args.lowerBounds.windows(2).any(|w| w[1] <= w[0]) {
        return Err(perp_err(
            "setMarginTiers: lowerBounds must be strictly increasing",
        ));
    }
    if args
        .maxLeverages
        .iter()
        .any(|&l| l == 0 || l > MAX_LEVERAGE_HARD_CAP)
    {
        return Err(perp_err(format!(
            "setMarginTiers: maxLeverage must be 1–{MAX_LEVERAGE_HARD_CAP}"
        )));
    }
    if args.maxLeverages.windows(2).any(|w| w[1] > w[0]) {
        return Err(perp_err(
            "setMarginTiers: maxLeverages must be non-increasing",
        ));
    }
    if args.maintMarginRatesPpm.len() != args.lowerBounds.len() {
        return Err(perp_err(
            "setMarginTiers: maintMarginRatesPpm and lowerBounds length mismatch",
        ));
    }

    let rows: Vec<MarginTier> = args
        .lowerBounds
        .iter()
        .zip(args.maxLeverages.iter())
        .zip(args.maintMarginRatesPpm.iter())
        .map(
            |((&lower_bound_notional, &max_leverage), &maint_margin_rate_ppm)| MarginTier {
                lower_bound_notional,
                max_leverage,
                maint_margin_rate_ppm,
            },
        )
        .collect();
    // Rates are checked on the EFFECTIVE value (an explicit ppm, or the derived `1/(2L)` when
    // the column is 0), exactly: `math::tier_mmr_*` cross-multiply fractions, never round.
    // IM > MM per tier (a derived rate always satisfies it) and non-decreasing across tiers
    // together give `MM(N) <= N · mmr(n) < N / L_n` inside every band.
    if !rows.iter().all(tier_mmr_below_initial) {
        return Err(perp_err(
            "setMarginTiers: maintMarginRatePpm must be below 1000000 / maxLeverage (IM > MM)",
        ));
    }
    if rows.windows(2).any(|w| !tier_mmr_not_above(&w[0], &w[1])) {
        return Err(perp_err(
            "setMarginTiers: maintenance margin rates must be non-decreasing",
        ));
    }
    // The last bracket's `notionalCap`. `0` and `type(uint64).max` both mean UNBOUNDED and are
    // stored as `0`: the second is what `getMarginTiers` reports for an unbounded last band, so a
    // table read back and written again is unchanged. Anything else must lie strictly above the
    // last floor, or the last band would be empty.
    let notional_cap = match args.notionalCap {
        u64::MAX => 0,
        cap => cap,
    };
    let last_floor = rows.last().map_or(0, |t| t.lower_bound_notional);
    if notional_cap != 0 && notional_cap <= last_floor {
        return Err(perp_err(
            "setMarginTiers: notionalCap must be above the last lowerBound (0 = unbounded)",
        ));
    }
    // Unreachable: the length bounds above are exactly `from_tiers`' precondition.
    let tiers = MarginTiers::from_tiers(&rows)
        .ok_or_else(|| perp_err("setMarginTiers: invalid tier count"))?
        .with_notional_cap(notional_cap);

    // ── APPLY (all rejects passed) ──
    market.tiers = tiers;
    storage::save_market(context, &market)?;

    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::MarginTiersUpdated {
            marketId: args.marketId,
            lowerBounds: args.lowerBounds,
            maxLeverages: args.maxLeverages,
            maintMarginRatesPpm: args.maintMarginRatesPpm,
            notionalCap: notional_cap,
        }
        .to_log_data(),
    });

    Ok(Bytes::new())
}

/// `getMarginTiers(uint64 marketId) returns (uint64[] lowerBounds, uint32[] maxLeverages,
/// uint32[] maintMarginRatesPpm, uint32[] effectiveMaintMarginRatesPpm, uint64[] cums,
/// uint64[] notionalCaps)`
///
/// The stored table, then Binance's derived `leverageBracket` columns from
/// `math::leverage_brackets` — the one implementation of `cum`, next to the slice form it
/// describes. Zero extra loads: the table lives inside the `Market` blob.
pub fn run_get_margin_tiers<H: PerpHost>(
    input_bytes: &[u8],
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = getMarginTiersCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("getMarginTiers: invalid calldata"))?;

    let market = storage::load_market_ref(context, args.marketId)?
        .ok_or_else(|| perp_err("getMarginTiers: unknown market"))?;

    let table = market.tiers.as_slice();
    let brackets = leverage_brackets(&market.tiers);
    Ok(Bytes::from(getMarginTiersCall::abi_encode_returns(
        &getMarginTiersReturn {
            lowerBounds: table.iter().map(|t| t.lower_bound_notional).collect(),
            maxLeverages: table.iter().map(|t| t.max_leverage).collect(),
            maintMarginRatesPpm: table.iter().map(|t| t.maint_margin_rate_ppm).collect(),
            effectiveMaintMarginRatesPpm: brackets
                .iter()
                .map(|b| b.maint_margin_rate_ppm)
                .collect(),
            cums: brackets.iter().map(|b| b.cum).collect(),
            notionalCaps: brackets.iter().map(|b| b.notional_cap).collect(),
        },
    )))
}

/// `getMarkPrice(uint64 marketId) returns (uint64 price)`
pub fn run_get_mark_price<H: PerpHost>(
    input_bytes: &[u8],
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = getMarkPriceCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("getMarkPrice: invalid calldata"))?;

    let price = storage::load_mark_price(context, args.marketId)?;
    Ok(Bytes::from(getMarkPriceCall::abi_encode_returns(&price)))
}

// ── Market default fee rates (freeze-round spec D1) ───────────────────────────

/// `setMarketFeeRates(uint64 marketId, uint64 makerFeePpm, uint64 takerFeePpm)` — admin or market
/// manager (spec Q2: the same gate as every other market parameter). Sets the market's DEFAULT
/// rates, the ones an account pays on each field its own rate leaves at 0
/// (`Market::effective_maker_fee_ppm` / `effective_taker_fee_ppm`).
///
/// Checked in the spec's order (§3), every reject before the one write: the calldata, the role,
/// the taker rate, the maker rate (each `≤ MAX_MARKET_FEE_PPM`, Q3; a `uint64` cannot be negative,
/// so a market never pays a rebate), then the market. A load-modify-save of the `Market` blob —
/// the only key written. Takes effect like `setUserFeeRates` (Q6): the taker rate from the next
/// match, the maker rate for orders that start resting afterwards (resting ones keep their
/// snapshot, until `modifyOrder` moves them). Emits `MarketFeeRatesUpdated` on every success, the
/// rates unchanged included (Q8).
pub fn run_set_market_fee_rates<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = setMarketFeeRatesCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("setMarketFeeRates: invalid calldata"))?;

    require_admin_or_market_manager(caller, context)?;

    if args.takerFeePpm > MAX_MARKET_FEE_PPM {
        return Err(perp_err("setMarketFeeRates: taker fee exceeds 5000 ppm (0.5%)"));
    }
    if args.makerFeePpm > MAX_MARKET_FEE_PPM {
        return Err(perp_err("setMarketFeeRates: maker fee exceeds 5000 ppm (0.5%)"));
    }
    // Both `≤ MAX_MARKET_FEE_PPM` (5_000) now, so neither conversion can fail (Q7).
    let maker = u32::try_from(args.makerFeePpm)
        .map_err(|_| perp_invariant_err("setMarketFeeRates: a bounded maker rate exceeds u32"))?;
    let taker = u32::try_from(args.takerFeePpm)
        .map_err(|_| perp_invariant_err("setMarketFeeRates: a bounded taker rate exceeds u32"))?;
    let mut market = storage::load_market(context, args.marketId)?
        .ok_or_else(|| perp_err("setMarketFeeRates: unknown market"))?;

    // ── APPLY ──
    market.maker_fee_ppm = maker;
    market.taker_fee_ppm = taker;
    storage::save_market(context, &market)?;
    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::MarketFeeRatesUpdated {
            marketId: args.marketId,
            makerFeePpm: args.makerFeePpm,
            takerFeePpm: args.takerFeePpm,
            by: caller,
        }
        .to_log_data(),
    });
    Ok(Bytes::new())
}

/// `getMarketFeeRates(uint64 marketId) returns (uint64 makerFeePpm, uint64 takerFeePpm)` — the
/// market's default rates, `(0, 0)` until `setMarketFeeRates`. An unknown market is refused.
pub fn run_get_market_fee_rates<H: PerpHost>(
    input_bytes: &[u8],
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = getMarketFeeRatesCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("getMarketFeeRates: invalid calldata"))?;
    let market = storage::load_market_ref(context, args.marketId)?
        .ok_or_else(|| perp_err("getMarketFeeRates: unknown market"))?;
    Ok(Bytes::from(getMarketFeeRatesCall::abi_encode_returns(&getMarketFeeRatesReturn {
        makerFeePpm: u64::from(market.maker_fee_ppm),
        takerFeePpm: u64::from(market.taker_fee_ppm),
    })))
}

// ── Minimum order notional (v44 V4) ───────────────────────────────────────────

/// `setMarketMinNotional(uint64 marketId, uint64 minNotional)` (v44 V4, spec Q26) — admin or
/// market manager, the gate of every other market parameter. Sets the market's minimum order
/// notional in quote units; `0` disables it.
///
/// Checked in the spec's order, every reject before the one write: the calldata, the role, the
/// bound (`minNotional ≤ MAX_MIN_NOTIONAL`, 100_000 USDC — a typo guard, e.g. a value entered in
/// 18 decimals), then the market. A load-modify-save of the `Market` blob — the only key written.
/// Applies only to orders submitted afterwards (Q32): the check runs once, at placement, so resting
/// orders and armed conditionals are untouched (an order that `modifyOrder` moves is placed again,
/// and judged on its new total). Emits `MarketMinNotionalUpdated` on every success, the value
/// unchanged included, as `setMarketFeeRates` does.
pub fn run_set_market_min_notional<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = setMarketMinNotionalCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("setMarketMinNotional: invalid calldata"))?;

    require_admin_or_market_manager(caller, context)?;

    if args.minNotional > MAX_MIN_NOTIONAL {
        return Err(perp_err("setMarketMinNotional: minNotional exceeds 100000 USDC"));
    }
    let mut market = storage::load_market(context, args.marketId)?
        .ok_or_else(|| perp_err("setMarketMinNotional: unknown market"))?;

    // ── APPLY ──
    market.min_notional = args.minNotional;
    storage::save_market(context, &market)?;
    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::MarketMinNotionalUpdated {
            marketId: args.marketId,
            minNotional: args.minNotional,
            by: caller,
        }
        .to_log_data(),
    });
    Ok(Bytes::new())
}

/// `getMarketMinNotional(uint64 marketId) returns (uint64 minNotional)` (v44 V4) — the market's
/// minimum order notional in quote units, the value in force (`addMarket` stores 10 USDC; `0` =
/// none). An unknown market is refused.
pub fn run_get_market_min_notional<H: PerpHost>(
    input_bytes: &[u8],
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = getMarketMinNotionalCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("getMarketMinNotional: invalid calldata"))?;
    let market = storage::load_market_ref(context, args.marketId)?
        .ok_or_else(|| perp_err("getMarketMinNotional: unknown market"))?;
    Ok(Bytes::from(getMarketMinNotionalCall::abi_encode_returns(&market.min_notional)))
}

/// `getPriceBand(uint64 marketId) returns (uint32 storedBps, uint32 effectiveBps)` (v44 V2a, spec
/// Q9): the market's stored `priceBandBps` (0 = the default) and the half-width the band actually
/// uses (`math::effective_price_band_bps`: 0 → 1_000 = ±10%). `getMarket` is frozen and does not
/// carry the band; without this view it could only be read from `MarketAdded` / `MarketUpdated`
/// logs, which a node may have pruned. A script that re-sends a market's band through
/// `updateMarket` reads `storedBps` here rather than sending a literal. An unknown market is
/// refused.
pub fn run_get_price_band<H: PerpHost>(
    input_bytes: &[u8],
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = getPriceBandCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("getPriceBand: invalid calldata"))?;
    let market = storage::load_market_ref(context, args.marketId)?
        .ok_or_else(|| perp_err("getPriceBand: unknown market"))?;
    Ok(Bytes::from(getPriceBandCall::abi_encode_returns(&getPriceBandReturn {
        storedBps: market.price_band_bps,
        effectiveBps: crate::math::effective_price_band_bps(market.price_band_bps),
    })))
}

/// `getMarket(uint64 marketId) returns (uint32 baseDecimals, uint32 priceDecimals, uint64 tickSize, uint64 stepSize, uint64 minQuantity, uint64 maxQuantity, uint64 maxPrice, uint64 priceUpdateInterval, uint8 status, uint64 fundingInterval, int64 interestRate, uint32 liquidationFeeRateBps)`
///
/// `status` is the market's OWN trading status, not the effective one (`getTradingStatus`).
pub fn run_get_market<H: PerpHost>(
    input_bytes: &[u8],
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = getMarketCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("getMarket: invalid calldata"))?;

    let market = storage::load_market_ref(context, args.marketId)?
        .ok_or_else(|| perp_err("getMarket: unknown market"))?;

    Ok(Bytes::from(getMarketCall::abi_encode_returns(
        &getMarketReturn {
            baseDecimals: market.base_decimals,
            priceDecimals: market.price_decimals,
            tickSize: market.tick_size,
            stepSize: market.step_size,
            minQuantity: market.min_quantity,
            maxQuantity: market.max_quantity,
            maxPrice: market.max_price,
            priceUpdateInterval: market.price_update_interval,
            status: market.status,
            fundingInterval: market.funding_interval,
            interestRate: market.interest_rate,
            liquidationFeeRateBps: market.liquidation_fee_rate_bps,
        },
    )))
}

// ── Internal helpers ──────────────────────────────────────────────────────────

fn validate_market_bounds(
    prefix: &str,
    base_decimals: u32,
    price_decimals: u32,
    max_quantity: u64,
    max_price: u64,
) -> Result<(), PerpError> {
    if base_decimals > 18 {
        return Err(perp_err(format!("{prefix}: baseDecimals must be <= 18")));
    }
    if price_decimals > 18 {
        return Err(perp_err(format!("{prefix}: priceDecimals must be <= 18")));
    }
    // At a sum of 18 every `10^(baseDecimals + priceDecimals)`-scaled product the engine forms
    // (bankruptcy and entry prices, both valuations, the funding payment) fits its integer or
    // overflows only where the result is refused anyway (`math::MAX_MARKET_DECIMALS_SUM`). Past it,
    // the bankruptcy-price numerator can overflow, and from 20 the entry price and the valuations
    // overflow on positions the Q7 bound admits — inside `PositionChanged`, after the emitting
    // path's perp writes. Decimals are immutable, so on `updateMarket` this re-checks the stored
    // pair and refuses only a market stored before the rule existed.
    if base_decimals + price_decimals > crate::math::MAX_MARKET_DECIMALS_SUM {
        return Err(perp_err(format!(
            "{prefix}: baseDecimals + priceDecimals must be <= {}",
            crate::math::MAX_MARKET_DECIMALS_SUM
        )));
    }
    if max_quantity > i64::MAX as u64 {
        return Err(perp_err(format!(
            "{prefix}: maxQuantity must be <= i64::MAX"
        )));
    }
    if max_price > i64::MAX as u64 {
        return Err(perp_err(format!("{prefix}: maxPrice must be <= i64::MAX")));
    }
    let max_value =
        calc_value(max_price, max_quantity, base_decimals, price_decimals).map_err(|_| {
            perp_err(format!(
                "{prefix}: maxPrice * maxQuantity exceeds numeric limits"
            ))
        })?;
    if max_value > i64::MAX as u64 {
        return Err(perp_err(format!(
            "{prefix}: max order value must be <= i64::MAX quote units"
        )));
    }
    Ok(())
}

/// The longest `priceUpdateInterval` or `fundingInterval` a market may be configured with: one
/// year.
///
/// The funding clock does checked arithmetic on these — the first boundary is `price window +
/// fundingInterval`, a rollover lands on `next_funding_ts + k · fundingInterval` (rounded up onto
/// the `priceUpdateInterval` grid, SIDE-1), and an `updateMarket` resize anchors the running epoch
/// at `epoch start + fundingInterval` (SIDE-1 D3, `funding_clock_change`) — and an overflow in the
/// push refuses EVERY later push for the market (its index, mark and liquidation sweep freeze until
/// an admin repairs the config). With the stamp held to block time + 60 s
/// (`MAX_ORACLE_FUTURE_SKEW_SECS`) and the interval to a year, none can overflow for any block
/// clock short of the year 584 billion. A year is far beyond any real market (Binance funds every
/// 1, 4 or 8 h), so it refuses only a mistake. `priceUpdateInterval` takes the same cap: with
/// funding on it is at most `fundingInterval` anyway, and with funding off a longer window would
/// only freeze the market's index.
pub const MAX_MARKET_INTERVAL_SECS: u64 = 365 * 24 * 3_600;

/// The largest `|interestRate|` a market may be configured with (owner decision 4, T2): 500 =
/// 0.05% per funding epoch, in `FUNDING_RATE_ONE` (ppm) units — the magnitude of the rate formula's
/// own inner clamp (`math::CLAMP_UPPER_BOUND`). `addMarket` and `updateMarket` refuse a value past
/// it before any write. It used to be stored unvalidated, and an extreme one wrapped the rate
/// (`math::calc_funding_rate`, now total either way).
pub const MAX_INTEREST_RATE_ABS: u64 = 500;

/// The largest `liquidationFeeRateBps` a market may be configured with (T2): 100% of the value
/// left after the close (O17, `docs/perpdex-vault-custody-spec.md` §13 — it was 100% of the closed
/// notional under the former meaning). With it the clearance fee is at most what the close left
/// (isolated: the close credit; cross: `max(0, E_after)`), so it never creates or deepens a
/// deficit, and `liquidation::charge_clearance_fee`'s `i64::MAX` clamp binds only on a state past
/// Q7. `addMarket` and `updateMarket` refuse a value past it before any write.
pub const MAX_LIQUIDATION_FEE_RATE_BPS: u32 = 10_000;

// `math::PI_CAP`'s rate-preservation proof (T2) counts the premium samples of ONE funding epoch,
// and an epoch spans at most one `fundingInterval` — an `updateMarket` resize (SIDE-1 D3,
// `funding_clock_change`) included: the slots it finds lie before the old boundary, later ones
// before the new — so it holds only while that is at most a year.
const _: () = assert!(
    MAX_MARKET_INTERVAL_SECS <= 31_536_000,
    "PI_CAP's rate-preservation proof assumes epochs of at most one year"
);

/// The funding configuration of `addMarket` / `updateMarket` (`prefix` names the selector):
/// `|interestRate| <= MAX_INTEREST_RATE_ABS` FIRST — whether or not funding is on, since the rate is
/// stored either way — then the interval bounds. Pure: every refusal is before the first write.
fn validate_funding_config(
    prefix: &str,
    price_update_interval: u64,
    funding_interval: u64,
    interest_rate: i64,
) -> Result<(), PerpError> {
    // `unsigned_abs` is total at `i64::MIN`.
    if interest_rate.unsigned_abs() > MAX_INTEREST_RATE_ABS {
        return Err(perp_err(format!(
            "{prefix}: |interestRate| must be <= {MAX_INTEREST_RATE_ABS}"
        )));
    }
    if price_update_interval > MAX_MARKET_INTERVAL_SECS {
        return Err(perp_err(format!(
            "{prefix}: priceUpdateInterval must be <= {MAX_MARKET_INTERVAL_SECS}"
        )));
    }
    if funding_interval > MAX_MARKET_INTERVAL_SECS {
        return Err(perp_err(format!(
            "{prefix}: fundingInterval must be <= {MAX_MARKET_INTERVAL_SECS}"
        )));
    }
    if funding_interval == 0 {
        return Ok(());
    }
    if funding_interval < price_update_interval {
        return Err(perp_err(format!(
            "{prefix}: fundingInterval must be >= priceUpdateInterval"
        )));
    }
    if funding_interval % price_update_interval != 0 {
        return Err(perp_err(format!(
            "{prefix}: fundingInterval must be a multiple of priceUpdateInterval"
        )));
    }
    Ok(())
}

/// What a change to the market's funding clock writes — a `fundingInterval` change
/// ([`funding_clock_change`]), or the forfeit of a HALTED market's first oracle push
/// ([`forfeit_funding_clock`]); the default is nothing.
#[derive(Default)]
pub(super) struct FundingClockChange {
    /// The `FundingState` to store, when it moves.
    pub(super) funding: Option<FundingState>,
    /// Delete the premium accumulator (one is stored).
    pub(super) clear_accumulator: bool,
}

impl FundingClockChange {
    /// Persists the change: the `FundingState` through `storage::save_funding_state` (which keeps
    /// the `Market`'s index mirror — the index never moves here, so the mirror is not rewritten),
    /// then the accumulator's deletion. Writes nothing for the default. Infallible but for the
    /// storage layer: every decision was made by the constructor, before the caller's first write.
    pub(super) fn apply<H: PerpHost>(
        &self,
        context: &mut H,
        market_id: u64,
    ) -> Result<(), PerpError> {
        if let Some(funding) = &self.funding {
            storage::save_funding_state(context, market_id, funding)?;
        }
        if self.clear_accumulator {
            storage::clear_premium_accumulator(context, market_id)?;
        }
        Ok(())
    }
}

/// The funding clock after `updateMarket` moves `fundingInterval` from `old` to `new` (`old !=
/// new`), decided before the call's first write (validate-then-apply). Two reads; its one refusal,
/// the overflow of `epoch_start + new`, is unreachable (an epoch starts at most 60 s after the block
/// clock, `new` is at most a year) and reverts the call with nothing written.
///
/// SIDE-1, rule D3 (F-B, owner-accepted): with funding ON before and after and an epoch RUNNING
/// (`epoch_start_ts != 0`), the running epoch is resized to the new interval AT ONCE —
/// `nextFundingTime := epoch_start + new` — rather than finishing on the old schedule. Price1's
/// `rate · (next − now) / F` then divides the epoch's remaining time by the interval it runs for,
/// a mistaken long interval can be shortened, and every later boundary is `epoch_start + k · new`.
/// If the resized boundary is not after the last accepted window, the epoch is OVERDUE: the next
/// accepted push settles it ONCE, at its own mark, over every slot it holds (those at or after the
/// new boundary included), and the next boundary is the first `epoch_start + k · new` after that
/// push (rounded up onto the P grid). The epoch ending there nominally starts `new` before it, at or
/// before that push, but holds only the samples from that push on: shorter than `new`, it still
/// settles one full per-epoch rate, as the first epoch after an oracle silence does.
/// No epoch running (no push since funding started), or nothing moving: no write.
///
/// Rule D4: funding switched OFF (`new == 0`) FORFEITS the running epoch — no
/// `FundingRateComputed`, no index step — and clears the clock: `nextFundingTime := 0` and the
/// accumulator deleted, so nothing stale shows while funding is off. The settled rate is KEPT (it is
/// `MarkPriceUpdated.fundingRate`'s fallback while off) and so is the cumulative funding index
/// (positions keep settling what accrued before against it).
///
/// Rule D5: funding switched ON (`old == 0`) zeroes the settled rate and clears whatever clock is
/// left, so the first accepted push starts the first epoch exactly as on a new market (epoch start
/// = its window, boundary = window + `new`, price1 = the index). Before, a re-enable settled a
/// phantom epoch at the pre-OFF forward-filled average on its first push, or — within the same
/// epoch — forward-filled the OFF gap with the stale premium. On a never-funded market (clean
/// clock, rate 0) it writes nothing beyond the Market.
fn funding_clock_change<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    old: u64,
    new: u64,
) -> Result<FundingClockChange, PerpError> {
    let funding = storage::load_funding_state(context, market_id)?;
    let acc = storage::load_premium_accumulator(context, market_id)?;
    if old == 0 || new == 0 {
        // D4 / D5: the clock starts over (D5, switched ON, also zeroes the settled rate).
        return Ok(restart_funding_clock(&funding, &acc, new != 0));
    }
    let mut next = funding.clone();
    if acc.epoch_start_ts != 0 {
        // D3.
        next.next_funding_ts = acc
            .epoch_start_ts
            .checked_add(new)
            .ok_or_else(|| perp_overflow("updateMarket: next funding timestamp"))?;
    }
    Ok(FundingClockChange { funding: (next != funding).then_some(next), clear_accumulator: false })
}

/// Rule D4 on its own: FORFEIT the running funding epoch exactly as switching funding OFF does
/// ([`funding_clock_change`] with `new == 0`) — `nextFundingTime := 0` and the accumulator deleted,
/// no `FundingRateComputed` and no index step; the settled rate and the cumulative funding index
/// KEPT. Pure, on the market's `FundingState` and accumulator as the caller loaded them; writes
/// only what moves (nothing on a clock already clear).
///
/// The emergency stop's funding freeze (spec §5.2): the first oracle push a HALTED market receives
/// runs this (`index_price::apply_halted_index_price_update`), so the halted stretch accrues no
/// funding and the epoch it interrupted is not charged; the first push after the market resumes
/// finds no epoch running and starts a fresh one, as on a new market. A global and a per-market
/// halt take this same path, one write per market at its next push — the switch itself touches no
/// market.
pub(super) fn forfeit_funding_clock(
    funding: &FundingState,
    acc: &PremiumIndexAccumulator,
) -> FundingClockChange {
    restart_funding_clock(funding, acc, false)
}

/// D4 / D5's shared core: the clock starts over — `nextFundingTime := 0` and the accumulator
/// deleted (when one is stored); `zero_rate` (D5) also zeroes the settled rate, which D4 keeps. The
/// cumulative funding index is never touched. Pure.
fn restart_funding_clock(
    funding: &FundingState,
    acc: &PremiumIndexAccumulator,
    zero_rate: bool,
) -> FundingClockChange {
    let mut next = funding.clone();
    next.next_funding_ts = 0;
    if zero_rate {
        next.last_funding_rate = 0;
    }
    FundingClockChange {
        funding: (next != *funding).then_some(next),
        clear_accumulator: *acc != PremiumIndexAccumulator::default(),
    }
}

/// `liquidationFeeRateBps <= MAX_LIQUIDATION_FEE_RATE_BPS` for `addMarket` / `updateMarket`
/// (`prefix` names the selector). Pure: the refusal is before the first write.
fn validate_liquidation_fee_rate(prefix: &str, bps: u32) -> Result<(), PerpError> {
    if bps > MAX_LIQUIDATION_FEE_RATE_BPS {
        return Err(perp_err(format!(
            "{prefix}: liquidationFeeRateBps must be <= {MAX_LIQUIDATION_FEE_RATE_BPS}"
        )));
    }
    Ok(())
}

/// `priceBandBps` is `0` (the default ±10%) or within `[MIN_PRICE_BAND_BPS, MAX_PRICE_BAND_BPS]` =
/// [100, 5_000] (`crate::math`) for `addMarket` / `updateMarket` (v44 V2a, spec Q6 / Q7; `prefix`
/// names the selector). Checked right after the liquidation fee rate. Pure: the refusal is before
/// the first write.
///
/// The cap keeps both band edges: at `>= 10_000` the lower edge disappeared
/// (`math::mark_band_bounds`), at 5_000 a fill is held within `[⌊mark/2⌋, ⌊mark × 1.5⌋]`. The
/// floor stops a typo such as `1` (meant as 1%). Values outside the range stay computable for a
/// struct-literal `Market` (Q8); only this check refuses them.
fn validate_price_band(prefix: &str, bps: u32) -> Result<(), PerpError> {
    use crate::math::{MAX_PRICE_BAND_BPS, MIN_PRICE_BAND_BPS};
    if bps != 0 && !(MIN_PRICE_BAND_BPS..=MAX_PRICE_BAND_BPS).contains(&bps) {
        return Err(perp_err(format!(
            "{prefix}: priceBandBps must be 0 or within [{MIN_PRICE_BAND_BPS}, {MAX_PRICE_BAND_BPS}]"
        )));
    }
    Ok(())
}
