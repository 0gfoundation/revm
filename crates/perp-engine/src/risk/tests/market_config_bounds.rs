//! T2 E4 (D4-b and CF): `addMarket` / `updateMarket` bound `|interestRate|` by
//! [`MAX_INTEREST_RATE_ABS`] (500) and `liquidationFeeRateBps` by [`MAX_LIQUIDATION_FEE_RATE_BPS`]
//! (10_000), each refusal before the first write. The interest bound is checked first in the
//! funding config, ahead of the `fundingInterval == 0` early return: the rate is stored either way.

use super::*;
use crate::interface::IPerpDex::{addMarketCall, updateMarketCall};
use alloy_sol_types::SolError;
use crate::risk::{MAX_INTEREST_RATE_ABS, MAX_LIQUIDATION_FEE_RATE_BPS};

const GAS: u64 = 30_000_000;

/// A valid `addMarket` for `market_id`, except for the three fields under test.
fn add_input(market_id: u64, funding_interval: u64, interest_rate: i64, fee_bps: u32) -> Vec<u8> {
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
    .abi_encode()
}

/// A valid `updateMarket` of [`MARKET_ID`], except for the three fields under test.
fn update_input(funding_interval: u64, interest_rate: i64, fee_bps: u32) -> Vec<u8> {
    updateMarketCall {
        marketId: MARKET_ID,
        tickSize: 1,
        stepSize: 1,
        minQuantity: 1,
        maxQuantity: 1_000_000,
        maxPrice: 1_000_000,
        priceUpdateInterval: 15,
        active: true,
        fundingInterval: funding_interval,
        interestRate: interest_rate,
        liquidationFeeRateBps: fee_bps,
        priceBandBps: 0,
    }
    .abi_encode()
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
