//! A market's `baseDecimals + priceDecimals` is at most `math::MAX_MARKET_DECIMALS_SUM` = 32 (owner
//! decision 2026-11-20), on top of the `<= 18` on each field. From 33 on, the funding payment's
//! denominator `10^(bd + pd + 6)` no longer fits `i128`, so every funding settlement on the market
//! errors once its index moves — and fills, margin changes and liquidations all settle funding
//! first. Pinned from both sides: past 32 is refused write-free by `addMarket` (and by
//! `updateMarket`, which re-checks the stored pair: decimals are immutable, so only a market stored
//! before the rule can fail it), 32 is accepted, and a 32 market settles a funding payment through
//! a public call while a 33 one cannot.

use super::*;
use crate::interface::IPerpDex::{addMarketCall, updateMarketCall, FundingSettled};
use crate::math::MAX_MARKET_DECIMALS_SUM;
use crate::types::Market;
use alloy_sol_types::SolError;

const GAS: u64 = 30_000_000;
/// A market at the bound, `(16, 16)`.
const M32: u64 = 32;
/// A market one decimal past it, `(17, 16)` — stored directly, as only a pre-rule chain could hold.
const M33: u64 = 33;
/// $1.00 at `priceDecimals = 16`; also one 1 ppm epoch's `Δindex` there (`mark · rate`).
const ONE_USD_PD16: u64 = 10_000_000_000_000_000;

/// The new refusal, under `prefix` (`addMarket` / `updateMarket`).
fn decimals_sum_reject(prefix: &str) -> String {
    format!("{prefix}: baseDecimals + priceDecimals must be <= {MAX_MARKET_DECIMALS_SUM}")
}

fn reason(out: &crate::PerpOutput) -> String {
    alloy_sol_types::Revert::abi_decode(&out.bytes).map(|r| r.reason).unwrap()
}

/// `addMarket(id, bd, pd)` through the call shell: a $1 mark at a $2 `maxPrice` and one base unit
/// of `maxQuantity` at the market's own decimals — the largest order is $2, which the `u128`
/// `maxPrice · maxQuantity · 10^6` check admits at any sum up to 32 (at 32 it stops near $3.40).
/// A field past 18 saturates `maxPrice`; that call is refused before it is read.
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
/// 32 can exist.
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
fn add_market_refuses_a_decimals_sum_past_32_and_writes_nothing() {
    let mut ctx = make_ctx();
    storage::save_admin(&mut ctx, ADMIN).unwrap();
    for (id, (bd, pd)) in [(18, 15), (15, 18), (17, 16), (16, 17), (18, 18)].into_iter().enumerate() {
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
fn add_market_accepts_a_decimals_sum_of_32() {
    let mut ctx = make_ctx();
    storage::save_admin(&mut ctx, ADMIN).unwrap();
    for (id, (bd, pd)) in [(16, 16), (18, 14), (14, 18)].into_iter().enumerate() {
        assert_eq!(bd + pd, MAX_MARKET_DECIMALS_SUM);
        let id = 100 + id as u64;
        let out = add_market(&mut ctx, id, bd, pd);
        assert!(!out.reverted, "({bd}, {pd}) refused: {}", reason(&out));
        let m = storage::load_market(&mut ctx, id).unwrap().unwrap();
        assert_eq!((m.base_decimals, m.price_decimals), (bd, pd));
    }
}

/// `updateMarket` takes no decimals (they are immutable after `addMarket`), but it shares
/// `validate_market_bounds`, so it re-checks the STORED pair: a market at 32 updates, one stored at
/// 33 — which only a chain from before the rule could hold — is refused write-free with the
/// `updateMarket` prefix.
#[test]
fn update_market_rechecks_the_stored_decimals_sum() {
    let mut ctx = make_ctx();
    storage::save_admin(&mut ctx, ADMIN).unwrap();
    store_market(&mut ctx, M32, 16, 16, 500_000);
    store_market(&mut ctx, M33, 17, 16, 500_000);

    let out = update_market(&mut ctx, M32);
    assert!(!out.reverted, "a 32 market must update: {}", reason(&out));

    let writes = ctx.perp_write_count();
    let before = storage::load_market(&mut ctx, M33).unwrap().unwrap();
    let out = update_market(&mut ctx, M33);
    assert!(out.reverted, "a stored 33 market updated");
    assert_eq!(reason(&out), decimals_sum_reject("updateMarket"));
    assert_eq!(ctx.perp_write_count(), writes, "a refused updateMarket wrote");
    assert_eq!(storage::load_market(&mut ctx, M33).unwrap().unwrap(), before);
}

/// ALICE: wallet $10 and an ISOLATED long of `amount` with entry basis `v_quote` and a $1 silo,
/// on `market`.
fn seed_alice_long(ctx: &mut TestCtx, market: u64, amount: i64, v_quote: i64) {
    storage::save_account(
        ctx,
        ALICE,
        UserAccount { perp_wallet_balance: 10_000_000, ..UserAccount::default() },
        AccountUpdateReason::Adjustment,
    )
    .unwrap();
    storage::save_position(
        ctx,
        ALICE,
        market,
        &PerpPosition {
            amount,
            v_quote_balance: v_quote,
            margin: 1_000_000,
            leverage: 1,
            ..crate::margin::margin_type::never_set_position()
        },
        AccountUpdateReason::Adjustment,
    )
    .unwrap();
}

/// One epoch at 1 ppm and a $1 mark: `Δindex = mark · rate = 10^16`.
fn move_funding_index(ctx: &mut TestCtx, market: u64) {
    storage::save_funding_state(
        ctx,
        market,
        &FundingState {
            last_funding_rate: 1,
            next_funding_ts: 0,
            cumulative_funding_index: ONE_USD_PD16 as i128,
        },
    )
    .unwrap();
}

fn add_alice_margin(ctx: &mut TestCtx, market: u64, amount: u64) -> crate::PerpOutput {
    let input = addPositionMarginCall { marketId: market, amount }.abi_encode();
    run_perp_dex_call(&input, GAS, ALICE, U256::ZERO, false, ctx).unwrap()
}

/// The bound pinned through a public call. On a `(16, 16)` market LISTED by `addMarket`, one
/// 1 ppm epoch on a 1.0-unit long at $1 owes exactly 1 µUSDC, and `addPositionMargin` — which
/// settles funding first — goes through: `FundingSettled(amount −1)`, the silo `$1 − 1 + $1`, the
/// position re-anchored. On a `(17, 16)` market (stored directly: the rule keeps `addMarket` from
/// listing it) the same move refuses the call with the denominator overflow and writes nothing even
/// for the smallest position there is, one raw unit — what every touch of every position there
/// would do.
#[test]
fn a_sum_32_market_settles_funding_and_a_sum_33_one_cannot() {
    let mut ctx = make_ctx();
    storage::save_admin(&mut ctx, ADMIN).unwrap();
    assert!(!add_market(&mut ctx, M32, 16, 16).reverted);
    seed_alice_long(&mut ctx, M32, 10i64.pow(16), -1_000_000);
    move_funding_index(&mut ctx, M32);
    let _ = JournalTr::take_logs(ctx.journal_mut());

    let out = add_alice_margin(&mut ctx, M32, 1_000_000);
    assert!(!out.reverted, "{}", reason(&out));
    let settled = decode_events::<FundingSettled>(&JournalTr::take_logs(ctx.journal_mut()));
    assert_eq!(settled.len(), 1);
    assert_eq!((settled[0].marketId, settled[0].user, settled[0].amount), (M32, ALICE, -1));
    let pos = storage::load_position(&mut ctx, ALICE, M32).unwrap();
    assert_eq!(pos.margin, 1_000_000 - 1 + 1_000_000);
    assert_eq!(pos.last_funding_index, ONE_USD_PD16 as i128);
    assert_eq!(storage::load_account(&mut ctx, ALICE).unwrap().perp_wallet_balance, 9_000_000);

    let mut ctx = make_ctx();
    storage::save_admin(&mut ctx, ADMIN).unwrap();
    store_market(&mut ctx, M33, 17, 16, ONE_USD_PD16);
    seed_alice_long(&mut ctx, M33, 1, -1);
    move_funding_index(&mut ctx, M33);
    let _ = JournalTr::take_logs(ctx.journal_mut());
    let pos_before = storage::load_position(&mut ctx, ALICE, M33).unwrap();
    let writes = ctx.perp_write_count();

    let out = add_alice_margin(&mut ctx, M33, 1_000_000);
    assert!(out.reverted, "a sum-33 market settled funding");
    assert!(reason(&out).contains("math: funding payment denominator overflow"), "{}", reason(&out));
    assert_eq!(ctx.perp_write_count(), writes, "a refused addPositionMargin wrote");
    assert!(JournalTr::take_logs(ctx.journal_mut()).is_empty());
    assert_eq!(storage::load_position(&mut ctx, ALICE, M33).unwrap(), pos_before);
}
