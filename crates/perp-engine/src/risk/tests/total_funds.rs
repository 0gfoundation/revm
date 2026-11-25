//! T1 (owner rule 2026-11-24: overflow must never halt, wrap or leave a partial write): the
//! insurance fund is a `u128`, so every credit to it is EXACT. These are the regressions for the two
//! shapes the `u64` fund failed in, each driven past `u64::MAX`:
//!
//! * **the waived clearance fee** — `charge_clearance_fee` clamped the fee to `u64::MAX − IF`, so
//!   once the fund neared `u64::MAX` (two admin deposits of `i64::MAX` reach it) every liquidation's
//!   clearance fee was silently waived, on the sweep path, with no error and no event saying so;
//! * **probe C** — `depositInsuranceFund` refused "balance overflow" AFTER the admin wallet's debit
//!   was written.
//!
//! And **probe D**, its mirror: `withdrawInsuranceFund` wrote the fund's debit BEFORE the admin
//! wallet's capped credit could refuse — reachable once the uncapped fee sink takes the admin wallet
//! near or past `i64::MAX`.
//!
//! Each checks the value it moves is conserved, to the unit, and that `getInsuranceFund` (`uint128`)
//! and `InsuranceFundChanged.newBalance` (`uint128`) report the exact balance.

use super::*;
use crate::interface::IPerpDex::{
    depositInsuranceFundCall, getInsuranceFundCall, withdrawInsuranceFundCall,
    InsuranceFundChanged,
};

/// `(delta, newBalance)` of every `InsuranceFundChanged` row in `logs`.
fn fund_rows(logs: &[primitives::Log]) -> Vec<(i64, u128)> {
    decode_events::<InsuranceFundChanged>(logs).iter().map(|e| (e.delta, e.newBalance)).collect()
}

/// `getInsuranceFund()`, through the selector.
fn get_insurance_fund(ctx: &mut TestCtx) -> u128 {
    let ret = run_get_insurance_fund(&getInsuranceFundCall {}.abi_encode(), ctx).unwrap();
    getInsuranceFundCall::abi_decode_returns(&ret).unwrap()
}

/// **The clearance fee is charged in full with the fund at, and past, the `u64` brim.** The
/// fixture of `the_liquidation_clearance_fee_reports_insurance_clear`: 5% of the $900 notional
/// closed, $45, under its J5 cap. With the fund at `u64::MAX − 1` the `u64` clamp charged 1 unit
/// and waived the rest; at `u64::MAX` it charged nothing. Now the whole fee is debited and
/// credited, and the fund lands past `u64::MAX` exactly.
#[test]
fn the_clearance_fee_is_charged_in_full_with_the_fund_at_the_u64_brim() {
    let fee: u64 = 900_000_000 * 500 / 10_000;
    for if0 in [0, u128::from(u64::MAX) - 1, u128::from(u64::MAX), u128::from(u64::MAX) + 5] {
        let mut ctx = make_ctx();
        setup_market(&mut ctx);
        let mut m = storage::load_market(&mut ctx, MARKET_ID).unwrap().unwrap();
        m.liquidation_fee_rate_bps = 500;
        storage::save_market(&mut ctx, &m).unwrap();
        save_position(&mut ctx, QTY, -ENTRY_VALUE);
        storage::save_mark_price(&mut ctx, MARKET_ID, LONG_LIQ_PRICE).unwrap();
        let qty = u64::try_from(QTY).unwrap();
        place_maker_order(&mut ctx, Side::Buy as u8, LONG_LIQ_PRICE, qty);
        storage::save_insurance_fund(&mut ctx, if0).unwrap();
        let _ = JournalTr::take_logs(ctx.journal_mut());

        liquidate(&mut ctx, ALICE).unwrap();

        let logs = JournalTr::take_logs(ctx.journal_mut());
        assert_eq!(position(&mut ctx, ALICE).amount, 0, "IF {if0}: closed");
        let if1 = if0 + u128::from(fee);
        assert_eq!(storage::load_insurance_fund(&mut ctx).unwrap(), if1, "IF {if0}: the fund");
        assert_eq!(get_insurance_fund(&mut ctx), if1, "IF {if0}: getInsuranceFund, unnarrowed");
        assert_eq!(
            fund_rows(&logs),
            [(i64::try_from(fee).unwrap(), if1)],
            "IF {if0}: one row, the whole fee, the exact balance after it"
        );
    }
}

/// **Probe C.** `depositInsuranceFund` into a fund at `u64::MAX − 5` lands past `u64::MAX`
/// exactly. As a `u64` it refused "balance overflow" after the admin wallet's debit was written.
/// `withdrawInsuranceFund` then takes it back below, and across both the admin's wallet plus the
/// fund is conserved, to the unit.
#[test]
fn probe_c_deposit_and_withdraw_move_a_fund_past_u64_exactly() {
    const AMOUNT: u64 = 400_000;
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    storage::save_account(
        &mut ctx,
        ADMIN,
        UserAccount { perp_wallet_balance: 1_000_000, ..UserAccount::default() },
        AccountUpdateReason::Adjustment,
    )
    .unwrap();
    let if0 = u128::from(u64::MAX) - 5;
    storage::save_insurance_fund(&mut ctx, if0).unwrap();
    let total = |ctx: &mut TestCtx| {
        let w = storage::load_account(ctx, ADMIN).unwrap().perp_wallet_balance;
        w + i128::try_from(storage::load_insurance_fund(ctx).unwrap()).unwrap()
    };
    let before = total(&mut ctx);
    let _ = JournalTr::take_logs(ctx.journal_mut());

    run_deposit_insurance_fund(
        &depositInsuranceFundCall { amount: AMOUNT }.abi_encode(),
        ADMIN,
        &mut ctx,
    )
    .unwrap();
    let if1 = if0 + u128::from(AMOUNT);
    assert!(if1 > u128::from(u64::MAX));
    assert_eq!(get_insurance_fund(&mut ctx), if1, "past u64::MAX, exactly");
    let logs = JournalTr::take_logs(ctx.journal_mut());
    assert_eq!(fund_rows(&logs), [(i64::try_from(AMOUNT).unwrap(), if1)]);
    assert_eq!(storage::load_account(&mut ctx, ADMIN).unwrap().perp_wallet_balance, 600_000);
    assert_eq!(total(&mut ctx), before, "the deposit conserves wallet + fund");

    run_withdraw_insurance_fund(
        &withdrawInsuranceFundCall { amount: AMOUNT }.abi_encode(),
        ADMIN,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(get_insurance_fund(&mut ctx), if0);
    let logs = JournalTr::take_logs(ctx.journal_mut());
    assert_eq!(fund_rows(&logs), [(-i64::try_from(AMOUNT).unwrap(), if0)]);
    assert_eq!(storage::load_account(&mut ctx, ADMIN).unwrap().perp_wallet_balance, 1_000_000);
    assert_eq!(total(&mut ctx), before, "the withdrawal conserves wallet + fund");
}

/// **Probe D.** `withdrawInsuranceFund` to an admin wallet the credit would take past `i64::MAX` —
/// the ceiling `credit_perp` keeps on user money-in, reachable for the admin because the fee sink
/// credits the fee recipient uncapped — is refused BEFORE any write. It used to write the fund's
/// debit first and refuse the credit after it, so under commit-only (before the undo backstop) the
/// fund lost `amount` with no matching credit on a reverted call. Now the fund, the wallet, the
/// write counter and the log are all as they were; one unit less fits and lands exactly.
#[test]
fn probe_d_a_withdrawal_the_admin_wallet_cannot_take_writes_nothing() {
    const AMOUNT: u64 = 400_000;
    for wallet in [
        i128::from(i64::MAX) - i128::from(AMOUNT) + 1,
        i128::from(i64::MAX),
        i128::from(i64::MAX) + 1_000,
    ] {
        let mut ctx = make_ctx();
        setup_market(&mut ctx);
        storage::save_account(
            &mut ctx,
            ADMIN,
            UserAccount { perp_wallet_balance: wallet, ..UserAccount::default() },
            AccountUpdateReason::Adjustment,
        )
        .unwrap();
        let if0 = u128::from(u64::MAX) + 5;
        storage::save_insurance_fund(&mut ctx, if0).unwrap();
        let _ = JournalTr::take_logs(ctx.journal_mut());
        let writes = ctx.perp_write_count();

        let err = run_withdraw_insurance_fund(
            &withdrawInsuranceFundCall { amount: AMOUNT }.abi_encode(),
            ADMIN,
            &mut ctx,
        )
        .unwrap_err();
        assert!(err.to_string().contains("perp wallet: balance overflow"), "W {wallet}: {err}");
        assert_eq!(ctx.perp_write_count(), writes, "W {wallet}: the refused call wrote");
        assert_eq!(storage::load_insurance_fund(&mut ctx).unwrap(), if0, "W {wallet}: the fund");
        assert_eq!(
            storage::load_account(&mut ctx, ADMIN).unwrap().perp_wallet_balance,
            wallet,
            "W {wallet}: the admin wallet"
        );
        assert!(JournalTr::take_logs(ctx.journal_mut()).is_empty(), "W {wallet}: no event");
    }

    // At the brim exactly, the credit fits: fund and wallet move together, to the unit.
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    let wallet = i128::from(i64::MAX) - i128::from(AMOUNT);
    storage::save_account(
        &mut ctx,
        ADMIN,
        UserAccount { perp_wallet_balance: wallet, ..UserAccount::default() },
        AccountUpdateReason::Adjustment,
    )
    .unwrap();
    storage::save_insurance_fund(&mut ctx, u128::from(AMOUNT)).unwrap();
    run_withdraw_insurance_fund(
        &withdrawInsuranceFundCall { amount: AMOUNT }.abi_encode(),
        ADMIN,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(storage::load_insurance_fund(&mut ctx).unwrap(), 0);
    assert_eq!(
        storage::load_account(&mut ctx, ADMIN).unwrap().perp_wallet_balance,
        i128::from(i64::MAX)
    );
}
