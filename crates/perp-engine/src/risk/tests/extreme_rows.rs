//! T2 E13: extreme rows no longer refuse gates or views. `MarginInfo.isolated_margin` is the exact
//! `i128` sum of two `i64`s, and `IM` / `ooIM` are `u128` (`math::OpenOrderMargin`), so a silo near
//! `i64::MAX` in profit, or a leverage-1 book past `u64`, is priced — by the row, by every gate
//! that folds it, and by `getPosition` / `getPositionRisk` (widened, wire-identical in range).

use super::*;
use crate::interface::IPerpDex::{getPositionCall, getPositionRiskCall};
use crate::margin::view::run_get_position_risk;
use crate::risk::run_get_position;

fn row(ctx: &mut TestCtx) -> crate::interface::IPerpDex::AccountPosition {
    let ret = run_get_position_risk(
        &getPositionRiskCall { user: ALICE, marketId: MARKET_ID }.abi_encode(),
        ctx,
    )
    .unwrap();
    getPositionRiskCall::abi_decode_returns(&ret).unwrap()
}

/// **A silo near `i64::MAX` in profit gives margin back.** ALICE: long 10 @ $100, `vQuote −1e9`,
/// margin `i64::MAX − 1`, mark $110 (`uPnL +1e8`). Her equity `i64::MAX − 1 + 1e8` is past `i64`:
/// `removePositionMargin` priced the row in `i64` and refused ("arithmetic overflow (marginInfo:
/// isolated margin)") although the silo dwarfs every requirement. Now it removes, and the row
/// reports the exact equity.
#[test]
fn remove_position_margin_from_a_silo_near_i64_max_in_profit() {
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    seed_position_account(&mut ctx, ALICE, QTY, -ENTRY_VALUE, i64::MAX - 1, 5, 0);
    storage::save_mark_price(&mut ctx, MARKET_ID, 11_000).unwrap();
    assert_eq!(row(&mut ctx).isolatedMargin, i128::from(i64::MAX) - 1 + 100_000_000);

    remove_position_margin(&mut ctx, 1_000_000).unwrap();
    assert_eq!(position(&mut ctx, ALICE).margin, 9_223_372_036_853_775_806);
    assert_eq!(storage::load_account(&mut ctx, ALICE).unwrap().perp_wallet_balance, 1_000_000);
    assert_eq!(row(&mut ctx).isolatedMargin, 9_223_372_036_953_775_806);
}

/// **A leverage-1 book past `u64` is reported exactly.** ALICE (isolated, leverage 1, long 10 @
/// $100) holds a planted resting buy worth `Bid ≈ u64::MAX` (no call can build it: the placement
/// gates bound `Bid` by the available balance). Her `IM = N + Bid` passes `u64`; the row, the
/// `getPosition` `openOrderMargin` and the account's withdrawable balance used to revert on it
/// ("arithmetic overflow (math: initial margin)" and its relabels). Now each answers, exactly.
#[test]
fn an_initial_margin_past_u64_is_reported_exactly() {
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    seed_position_account(&mut ctx, ALICE, QTY, -ENTRY_VALUE, MARGIN, 1, 0);
    // One unit at the largest price whose value fits `u64` (`calc_value(p, 1, 0, 2) = p · 1e4`).
    let price = u64::MAX / 10_000;
    let bid = calc_value(price, 1, 0, PRICE_DECIMALS).unwrap();
    assert_eq!(bid, 18_446_744_073_709_550_000);
    let entry = crate::types::OrderEntry {
        order_id: [0xb1; 32],
        price,
        amount: 1,
        maker_fee_ppm: 0,
        assuming_price: price,
        reduce_only: false,
        stp: Default::default(),
    };
    storage::save_buy_orders(&mut ctx, ALICE, MARKET_ID, &[entry].into()).unwrap();
    let mut p = position(&mut ctx, ALICE);
    p.total_buy_qty = 1;
    p.total_buy_notional = bid;
    storage::save_position(&mut ctx, ALICE, MARKET_ID, &p, AccountUpdateReason::Adjustment)
        .unwrap();
    // N = 1e9 at the $100 mark; IM = ROUND_UP((N + Bid) / 1), past `u64`.
    let im = u128::from(bid) + 1_000_000_000;
    assert!(im > u128::from(u64::MAX));
    let r = row(&mut ctx);
    assert_eq!((r.initialMargin, r.positionInitialMargin), (im, 1_000_000_000));
    assert_eq!(r.openOrderInitialMargin, u128::from(bid));

    let ret = run_get_position(
        &getPositionCall { user: ALICE, marketId: MARKET_ID }.abi_encode(),
        &mut ctx,
    )
    .unwrap();
    let g = getPositionCall::abi_decode_returns(&ret).unwrap();
    assert_eq!(g.openOrderMargin, u128::from(bid));

    // The money-out basis folds the row: `X = max(0, W − Σ ooIM)` = 0, not a revert.
    assert_eq!(
        crate::margin::view::derived_withdrawable_balance(&mut ctx, ALICE).unwrap(),
        0
    );
}

/// The widened return words are byte-identical to the old ones for every value in range.
#[test]
fn the_widened_rows_are_wire_identical_in_range() {
    use alloy_sol_types::SolValue;
    for v in [0i64, 1, -1, i64::MAX, i64::MIN] {
        assert_eq!(i128::from(v).abi_encode(), v.abi_encode(), "{v}");
    }
    for v in [0u64, 1, u64::MAX] {
        assert_eq!(u128::from(v).abi_encode(), v.abi_encode(), "{v}");
    }
}
