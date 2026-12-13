//! T2 E4 (D4-b and CF): `addMarket` / `updateMarket` bound `|interestRate|` by
//! [`MAX_INTEREST_RATE_ABS`] (500) and `liquidationFeeRateBps` by [`MAX_LIQUIDATION_FEE_RATE_BPS`]
//! (10_000), each refusal before the first write. The interest bound is checked first in the
//! funding config, ahead of the `fundingInterval == 0` early return: the rate is stored either way.
//!
//! v44 V2a (`docs/perpdex-v44-spec.md` Q6-Q9, §7.2 V2a items 1-4): `priceBandBps` is `0` or within
//! `[MIN_PRICE_BAND_BPS, MAX_PRICE_BAND_BPS]` = [100, 5_000] on both selectors, checked right
//! after the liquidation fee rate and refused write-clean; `getPriceBand` reads it back.

use super::*;
use crate::interface::IPerpDex::{addMarketCall, getPriceBandCall, updateMarketCall};
use crate::math::{MAX_PRICE_BAND_BPS, MIN_PRICE_BAND_BPS};
use alloy_sol_types::SolError;
use crate::risk::{MAX_INTEREST_RATE_ABS, MAX_LIQUIDATION_FEE_RATE_BPS};

const GAS: u64 = 30_000_000;

/// A valid `addMarket` for `market_id`, except for the three fields under test.
fn add_input(market_id: u64, funding_interval: u64, interest_rate: i64, fee_bps: u32) -> Vec<u8> {
    add_call(market_id, funding_interval, interest_rate, fee_bps).abi_encode()
}

/// [`add_input`]'s call, for a test that changes one more field.
fn add_call(
    market_id: u64,
    funding_interval: u64,
    interest_rate: i64,
    fee_bps: u32,
) -> addMarketCall {
    addMarketCall {
        marketId: market_id,
        baseDecimals: 0,
        priceDecimals: PRICE_DECIMALS,
        tickSize: 1,
        stepSize: 1,
        minQuantity: 1,
        maxQuantity: 1_000_000,
        maxPrice: 1_000_000,
        priceUpdateInterval: 15,
        fundingInterval: funding_interval,
        interestRate: interest_rate,
        liquidationFeeRateBps: fee_bps,
        initialMarkPrice: ENTRY_PRICE,
        priceBandBps: 0,
    }
}

/// A valid `updateMarket` of [`MARKET_ID`], except for the three fields under test.
fn update_input(funding_interval: u64, interest_rate: i64, fee_bps: u32) -> Vec<u8> {
    update_call(funding_interval, interest_rate, fee_bps).abi_encode()
}

/// [`update_input`]'s call, for a test that changes one more field.
fn update_call(funding_interval: u64, interest_rate: i64, fee_bps: u32) -> updateMarketCall {
    updateMarketCall {
        marketId: MARKET_ID,
        tickSize: 1,
        stepSize: 1,
        minQuantity: 1,
        maxQuantity: 1_000_000,
        maxPrice: 1_000_000,
        priceUpdateInterval: 15,
        fundingInterval: funding_interval,
        interestRate: interest_rate,
        liquidationFeeRateBps: fee_bps,
        priceBandBps: 0,
    }
}

/// A context with the admin set and, if `with_market`, [`MARKET_ID`] added through the shell.
fn ctx_with(with_market: bool) -> TestCtx {
    let mut ctx = make_ctx();
    storage::save_admin(&mut ctx, ADMIN).unwrap();
    if with_market {
        call_add_market(&mut ctx, MARKET_ID, ENTRY_PRICE);
    }
    ctx
}

/// `input` as ADMIN through the call shell, asserted REFUSED with exactly `reason` and write-clean:
/// no perp write, no log, and [`MARKET_ID`]'s blob (or its absence) as it was.
fn refused(ctx: &mut TestCtx, input: &[u8], reason: &str) {
    let _ = JournalTr::take_logs(ctx.journal_mut());
    let market_before = storage::load_market(ctx, MARKET_ID).unwrap();
    let writes = ctx.perp_write_count();
    let out = run_perp_dex_call(input, GAS, ADMIN, U256::ZERO, false, ctx).unwrap();
    assert!(out.reverted, "{reason}: accepted");
    assert_eq!(
        alloy_sol_types::Revert::abi_decode(&out.bytes).map(|r| r.reason).unwrap(),
        reason
    );
    assert_eq!(ctx.perp_write_count(), writes, "{reason}: a refused call wrote");
    assert!(JournalTr::take_logs(ctx.journal_mut()).is_empty(), "{reason}: a refused call logged");
    assert_eq!(storage::load_market(ctx, MARKET_ID).unwrap(), market_before, "{reason}");
}

/// `input` as ADMIN through the call shell, asserted ACCEPTED.
fn accepted(ctx: &mut TestCtx, input: &[u8]) {
    let out = run_perp_dex_call(input, GAS, ADMIN, U256::ZERO, false, ctx).unwrap();
    assert!(
        !out.reverted,
        "reverted with {:?}",
        alloy_sol_types::Revert::abi_decode(&out.bytes).map(|r| r.reason)
    );
}

#[test]
fn the_bounds_are_pinned() {
    assert_eq!(MAX_INTEREST_RATE_ABS, 500);
    assert_eq!(MAX_LIQUIDATION_FEE_RATE_BPS, 10_000);
}

/// `addMarket` refuses `|interestRate| > 500` write-clean — funding on or off — and stores ±500.
#[test]
fn add_market_bounds_the_interest_rate() {
    const REASON: &str = "addMarket: |interestRate| must be <= 500";
    let mut ctx = ctx_with(false);
    for rate in [501, -501, i64::MIN, i64::MAX] {
        refused(&mut ctx, &add_input(MARKET_ID, 15, rate, 0), REASON);
    }
    // Funding off: the rate is still stored, so it is still bounded.
    refused(&mut ctx, &add_input(MARKET_ID, 0, 501, 0), REASON);
    // Checked before the fee rate.
    refused(&mut ctx, &add_input(MARKET_ID, 15, -501, u32::MAX), REASON);

    for (id, rate) in [(MARKET_ID, 500), (MARKET_ID + 1, -500)] {
        accepted(&mut ctx, &add_input(id, 15, rate, 0));
        assert_eq!(storage::load_market(&mut ctx, id).unwrap().unwrap().interest_rate, rate);
    }
}

/// `updateMarket` refuses `|interestRate| > 500` with the stored market and the logs unchanged.
#[test]
fn update_market_bounds_the_interest_rate() {
    const REASON: &str = "updateMarket: |interestRate| must be <= 500";
    let mut ctx = ctx_with(true);
    for rate in [501, -501, i64::MIN, i64::MAX] {
        refused(&mut ctx, &update_input(15, rate, 0), REASON);
    }
    refused(&mut ctx, &update_input(0, 501, 0), REASON);
    for rate in [500, -500] {
        accepted(&mut ctx, &update_input(15, rate, 0));
        assert_eq!(
            storage::load_market(&mut ctx, MARKET_ID).unwrap().unwrap().interest_rate,
            rate
        );
    }
}

/// `liquidationFeeRateBps` is at most 100% of the closed notional, on both selectors.
#[test]
fn the_liquidation_fee_rate_is_at_most_the_closed_notional() {
    let mut ctx = ctx_with(false);
    for bps in [10_001, u32::MAX] {
        refused(
            &mut ctx,
            &add_input(MARKET_ID, 0, 0, bps),
            "addMarket: liquidationFeeRateBps must be <= 10000",
        );
    }
    accepted(&mut ctx, &add_input(MARKET_ID, 0, 0, 10_000));
    assert_eq!(
        storage::load_market(&mut ctx, MARKET_ID).unwrap().unwrap().liquidation_fee_rate_bps,
        10_000
    );

    for bps in [10_001, u32::MAX] {
        refused(
            &mut ctx,
            &update_input(0, 0, bps),
            "updateMarket: liquidationFeeRateBps must be <= 10000",
        );
    }
    accepted(&mut ctx, &update_input(0, 0, 125));
    accepted(&mut ctx, &update_input(0, 0, 10_000));
    assert_eq!(
        storage::load_market(&mut ctx, MARKET_ID).unwrap().unwrap().liquidation_fee_rate_bps,
        10_000
    );
}

// ── v44 V2a: the price band's range ───────────────────────────────────────────────────────────

/// Accepted on both selectors (§7.2 V2a item 1): 0 (the default) and the range's edges.
const VALID_BANDS: [u32; 4] = [0, 100, 1_000, 5_000];
/// Refused on both selectors: under the floor, over the cap, and the old "disabled" forms.
const INVALID_BANDS: [u32; 7] = [1, 99, 5_001, 9_999, 10_000, 1_000_000, u32::MAX];

fn add_band(market_id: u64, band: u32) -> Vec<u8> {
    addMarketCall { priceBandBps: band, ..add_call(market_id, 0, 0, 0) }.abi_encode()
}

fn update_band(band: u32) -> Vec<u8> {
    updateMarketCall { priceBandBps: band, ..update_call(0, 0, 0) }.abi_encode()
}

/// `getPriceBand(market_id)` as anyone, through the call shell: `(storedBps, effectiveBps)`.
fn price_band(ctx: &mut TestCtx, market_id: u64) -> (u32, u32) {
    let input = getPriceBandCall { marketId: market_id }.abi_encode();
    let out = run_perp_dex_call(&input, GAS, KEEPER, U256::ZERO, true, ctx).unwrap();
    assert!(!out.reverted, "getPriceBand reverted");
    let r = getPriceBandCall::abi_decode_returns(&out.bytes).unwrap();
    (r.storedBps, r.effectiveBps)
}

#[test]
fn the_price_band_range_is_pinned() {
    assert_eq!((MIN_PRICE_BAND_BPS, MAX_PRICE_BAND_BPS), (100, 5_000));
    assert_eq!(crate::math::DEFAULT_PRICE_BAND_BPS, 1_000, "0 stays the default ±10%");
}

/// `addMarket` accepts 0 and [100, 5_000] and refuses every other band write-clean: no market,
/// no write, no log (§7.2 V2a items 1, 2).
#[test]
fn add_market_bounds_the_price_band() {
    const REASON: &str = "addMarket: priceBandBps must be 0 or within [100, 5000]";
    let mut ctx = ctx_with(false);
    for band in INVALID_BANDS {
        refused(&mut ctx, &add_band(MARKET_ID, band), REASON);
        assert!(storage::load_market(&mut ctx, MARKET_ID).unwrap().is_none(), "{band}");
    }
    for (i, band) in VALID_BANDS.into_iter().enumerate() {
        let id = MARKET_ID + i as u64;
        accepted(&mut ctx, &add_band(id, band));
        assert_eq!(storage::load_market(&mut ctx, id).unwrap().unwrap().price_band_bps, band);
    }
}

/// `updateMarket` the same, with the stored market unchanged by a refusal (§7.2 V2a items 1, 2).
#[test]
fn update_market_bounds_the_price_band() {
    const REASON: &str = "updateMarket: priceBandBps must be 0 or within [100, 5000]";
    let mut ctx = ctx_with(true);
    for band in INVALID_BANDS {
        refused(&mut ctx, &update_band(band), REASON);
    }
    for band in VALID_BANDS.into_iter().rev() {
        accepted(&mut ctx, &update_band(band));
        assert_eq!(
            storage::load_market(&mut ctx, MARKET_ID).unwrap().unwrap().price_band_bps,
            band
        );
        // A band left out of range by a refusal after an accepted one: still the accepted one.
        refused(&mut ctx, &update_band(1_000_000), REASON);
        assert_eq!(
            storage::load_market(&mut ctx, MARKET_ID).unwrap().unwrap().price_band_bps,
            band
        );
    }
}

/// The band is checked right AFTER the liquidation fee rate (spec Q7, §5.2) and before the
/// checks that follow it (`maxQuantity >= minQuantity`), on both selectors (§7.2 V2a item 3).
#[test]
fn the_price_band_is_checked_after_the_liquidation_fee_rate() {
    let mut ctx = ctx_with(false);
    let both_bad = addMarketCall { priceBandBps: 1, ..add_call(MARKET_ID, 0, 0, 10_001) };
    refused(&mut ctx, &both_bad.abi_encode(), "addMarket: liquidationFeeRateBps must be <= 10000");
    let rate_bad = addMarketCall { priceBandBps: 1, ..add_call(MARKET_ID, 0, 501, 0) };
    refused(&mut ctx, &rate_bad.abi_encode(), "addMarket: |interestRate| must be <= 500");
    let later_bad = addMarketCall {
        priceBandBps: 5_001,
        minQuantity: 2,
        maxQuantity: 1,
        ..add_call(MARKET_ID, 0, 0, 0)
    };
    refused(
        &mut ctx,
        &later_bad.abi_encode(),
        "addMarket: priceBandBps must be 0 or within [100, 5000]",
    );

    let mut ctx = ctx_with(true);
    let both_bad = updateMarketCall { priceBandBps: 1, ..update_call(0, 0, 10_001) };
    refused(
        &mut ctx,
        &both_bad.abi_encode(),
        "updateMarket: liquidationFeeRateBps must be <= 10000",
    );
    let later_bad = updateMarketCall {
        priceBandBps: 5_001,
        minQuantity: 2,
        maxQuantity: 1,
        ..update_call(0, 0, 0)
    };
    refused(
        &mut ctx,
        &later_bad.abi_encode(),
        "updateMarket: priceBandBps must be 0 or within [100, 5000]",
    );
    // An unknown market is still refused first (the market is loaded before any bound).
    let unknown =
        updateMarketCall { marketId: MARKET_ID + 9, priceBandBps: 1, ..update_call(0, 0, 0) };
    refused(&mut ctx, &unknown.abi_encode(), "updateMarket: unknown market");
}

/// `getPriceBand` returns the stored band and the effective one — 0 resolves to the default
/// 1_000 — follows `updateMarket`, and refuses an unknown market (§7.2 V2a item 4, spec Q9).
#[test]
fn get_price_band_reads_the_stored_and_the_effective_band() {
    let mut ctx = ctx_with(false);
    accepted(&mut ctx, &add_band(MARKET_ID, 0));
    assert_eq!(price_band(&mut ctx, MARKET_ID), (0, 1_000));
    for band in [100, 2_500, 5_000, 1_000] {
        accepted(&mut ctx, &update_band(band));
        assert_eq!(price_band(&mut ctx, MARKET_ID), (band, band));
    }
    accepted(&mut ctx, &update_band(0));
    assert_eq!(price_band(&mut ctx, MARKET_ID), (0, 1_000));

    // A struct-literal market may hold a band the ABI refuses (Q8): the view reports it verbatim.
    let mut wide = storage::load_market(&mut ctx, MARKET_ID).unwrap().unwrap();
    wide.price_band_bps = 1_000_000;
    storage::save_market(&mut ctx, &wide).unwrap();
    assert_eq!(price_band(&mut ctx, MARKET_ID), (1_000_000, 1_000_000));

    let unknown = getPriceBandCall { marketId: MARKET_ID + 1 }.abi_encode();
    let out = run_perp_dex_call(&unknown, GAS, KEEPER, U256::ZERO, true, &mut ctx).unwrap();
    assert!(out.reverted);
    assert_eq!(
        alloy_sol_types::Revert::abi_decode(&out.bytes).map(|r| r.reason).unwrap(),
        "getPriceBand: unknown market"
    );
    let selector_only = getPriceBandCall::SELECTOR;
    let out = run_perp_dex_call(&selector_only, GAS, KEEPER, U256::ZERO, true, &mut ctx).unwrap();
    assert!(out.reverted);
    assert_eq!(
        alloy_sol_types::Revert::abi_decode(&out.bytes).map(|r| r.reason).unwrap(),
        "getPriceBand: invalid calldata"
    );
}
