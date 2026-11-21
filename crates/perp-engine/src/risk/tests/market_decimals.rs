//! A market's `baseDecimals + priceDecimals` is at most `math::MAX_MARKET_DECIMALS_SUM` = 18 (owner
//! decision 2026-11-20, replacing the 32 of the same day), on top of the `<= 18` on each field. At 18
//! every `10^sum`-scaled product the engine forms fits its integer or overflows only where the
//! result is refused anyway (the table on the constant); past it the bankruptcy price's numerator
//! can overflow, and from 20 the entry price and the valuations overflow on positions the Q7 bound
//! admits — inside `PositionChanged`, after the emitting path's perp writes. Pinned from both sides:
//! past 18 is refused write-free by `addMarket` (and by `updateMarket`, which re-checks the stored
//! pair: decimals are immutable, so only a market stored before the rule can fail it), and 18 is
//! accepted.

use super::*;
use crate::interface::IPerpDex::{addMarketCall, updateMarketCall};
use crate::math::MAX_MARKET_DECIMALS_SUM;
use crate::types::Market;
use alloy_sol_types::SolError;

const GAS: u64 = 30_000_000;
/// A market at the bound, `(9, 9)`.
const M18: u64 = 18;
/// A market one decimal past it, `(10, 9)` — stored directly, as only a pre-rule chain could hold.
const M19: u64 = 19;

/// The new refusal, under `prefix` (`addMarket` / `updateMarket`).
fn decimals_sum_reject(prefix: &str) -> String {
    format!("{prefix}: baseDecimals + priceDecimals must be <= {MAX_MARKET_DECIMALS_SUM}")
}

fn reason(out: &crate::PerpOutput) -> String {
    alloy_sol_types::Revert::abi_decode(&out.bytes).map(|r| r.reason).unwrap()
}

/// `addMarket(id, bd, pd)` through the call shell: a $1 mark at a $2 `maxPrice` and one base unit
/// of `maxQuantity` at the market's own decimals — the largest order is $2. A field past 18
/// saturates `maxPrice`; that call is refused before it is read.
fn add_market(ctx: &mut TestCtx, id: u64, bd: u32, pd: u32) -> crate::PerpOutput {
    let usd = 10u64.pow(pd);
    let input = addMarketCall {
        marketId: id,
        baseDecimals: bd,
        priceDecimals: pd,
        tickSize: 1,
        stepSize: 1,
        minQuantity: 1,
        maxQuantity: 10u64.pow(bd),
        maxPrice: usd.saturating_mul(2),
        priceUpdateInterval: 15,
        fundingInterval: 0,
        interestRate: 0,
        liquidationFeeRateBps: 0,
        initialMarkPrice: usd,
        priceBandBps: 0,
    }
    .abi_encode();
    run_perp_dex_call(&input, GAS, ADMIN, U256::ZERO, false, ctx).unwrap()
}

/// `updateMarket(id)` through the call shell, leaving every field as `store_market` wrote it.
fn update_market(ctx: &mut TestCtx, id: u64) -> crate::PerpOutput {
    let input = updateMarketCall {
        marketId: id,
        tickSize: 1,
        stepSize: 1,
        minQuantity: 1,
        maxQuantity: 1_000_000,
        maxPrice: 1_000_000,
        priceUpdateInterval: 15,
        active: true,
        fundingInterval: 0,
        interestRate: 0,
        liquidationFeeRateBps: 0,
        priceBandBps: 0,
    }
    .abi_encode();
    run_perp_dex_call(&input, GAS, ADMIN, U256::ZERO, false, ctx).unwrap()
}

/// A market written straight to storage, bypassing `addMarket`'s checks — the only way a sum past
/// 18 can exist.
fn store_market(ctx: &mut TestCtx, id: u64, bd: u32, pd: u32, mark: u64) {
    storage::save_market(
        ctx,
        &Market {
            market_id: id,
            base_decimals: bd,
            price_decimals: pd,
            tick_size: 1,
            step_size: 1,
            min_quantity: 1,
            max_quantity: 1_000_000,
            max_price: 2 * mark,
            price_update_interval: 15,
            active: true,
            funding_interval: 0,
            interest_rate: 0,
            liquidation_fee_rate_bps: 0,
            price_band_bps: 0,
            mark_price: mark,
            tiers: MarginTiers::default(),
            basis_mode: 0,
            deferred_work: 0,
            cumulative_funding_index: 0,
        },
    )
    .unwrap();
    storage::save_mark_price(ctx, id, mark).unwrap();
}

#[test]
fn add_market_refuses_a_decimals_sum_past_18_and_writes_nothing() {
    let mut ctx = make_ctx();
    storage::save_admin(&mut ctx, ADMIN).unwrap();
    let past = [(10, 9), (9, 10), (18, 1), (1, 18), (18, 15), (15, 18), (17, 16), (16, 17), (18, 18)];
    for (id, (bd, pd)) in past.into_iter().enumerate() {
        assert!(bd + pd > MAX_MARKET_DECIMALS_SUM);
        let id = 100 + id as u64;
        let _ = JournalTr::take_logs(ctx.journal_mut());
        let writes = ctx.perp_write_count();
        let out = add_market(&mut ctx, id, bd, pd);
        assert!(out.reverted, "({bd}, {pd}) accepted");
        assert_eq!(reason(&out), decimals_sum_reject("addMarket"), "({bd}, {pd})");
        assert_eq!(ctx.perp_write_count(), writes, "({bd}, {pd}): a refused addMarket wrote");
        assert!(JournalTr::take_logs(ctx.journal_mut()).is_empty(), "({bd}, {pd}) logged");
        assert!(storage::load_market(&mut ctx, id).unwrap().is_none(), "({bd}, {pd}) stored");
    }
    // A field past 18 keeps its own refusal, ahead of the sum.
    for (bd, pd, field) in [(19, 0, "baseDecimals"), (0, 19, "priceDecimals"), (19, 18, "baseDecimals")] {
        let out = add_market(&mut ctx, 200, bd, pd);
        assert!(out.reverted, "({bd}, {pd}) accepted");
        assert_eq!(reason(&out), format!("addMarket: {field} must be <= 18"), "({bd}, {pd})");
    }
    assert!(storage::load_market(&mut ctx, 200).unwrap().is_none());
}

#[test]
fn add_market_accepts_a_decimals_sum_of_18_and_below() {
    let mut ctx = make_ctx();
    storage::save_admin(&mut ctx, ADMIN).unwrap();
    assert_eq!(MAX_MARKET_DECIMALS_SUM, 18);
    // At the bound, then the pairs the repo's markets use (provisioning, golden, fixtures, benches).
    let pairs = [(9, 9), (18, 0), (0, 18), (10, 8), (8, 10), (8, 9), (5, 2), (3, 2), (0, 2), (0, 0)];
    for (id, (bd, pd)) in pairs.into_iter().enumerate() {
        assert!(bd + pd <= MAX_MARKET_DECIMALS_SUM);
        let id = 100 + id as u64;
        let out = add_market(&mut ctx, id, bd, pd);
        assert!(!out.reverted, "({bd}, {pd}) refused: {}", reason(&out));
        let m = storage::load_market(&mut ctx, id).unwrap().unwrap();
        assert_eq!((m.base_decimals, m.price_decimals), (bd, pd));
    }
}

/// `updateMarket` takes no decimals (they are immutable after `addMarket`), but it shares
/// `validate_market_bounds`, so it re-checks the STORED pair: a market at 18 updates, one stored at
/// 19 — which only a chain from before the rule could hold — is refused write-free with the
/// `updateMarket` prefix.
#[test]
fn update_market_rechecks_the_stored_decimals_sum() {
    let mut ctx = make_ctx();
    storage::save_admin(&mut ctx, ADMIN).unwrap();
    store_market(&mut ctx, M18, 9, 9, 500_000);
    store_market(&mut ctx, M19, 10, 9, 500_000);

    let out = update_market(&mut ctx, M18);
    assert!(!out.reverted, "an 18 market must update: {}", reason(&out));

    let writes = ctx.perp_write_count();
    let before = storage::load_market(&mut ctx, M19).unwrap().unwrap();
    let out = update_market(&mut ctx, M19);
    assert!(out.reverted, "a stored 19 market updated");
    assert_eq!(reason(&out), decimals_sum_reject("updateMarket"));
    assert_eq!(ctx.perp_write_count(), writes, "a refused updateMarket wrote");
    assert_eq!(storage::load_market(&mut ctx, M19).unwrap().unwrap(), before);
}
