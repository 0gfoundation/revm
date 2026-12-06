//! T1 (owner rule 2026-11-24: overflow must never halt, wrap or leave a partial write): the perp
//! wallet `W` and the stored `Σ pos.margin` are `i128`, and every header formed from them —
//! `totalWalletBalance = W + Σ` — is TOTAL. These are the regressions for the shapes the `i64`
//! versions failed in AFTER writes, each driven past `i64::MAX`:
//!
//! * **probe A** — an isolated long at the balance brim, owed funding, liquidated by the oracle
//!   sweep: the funding settle's `i64` header `Err`ed inside the sweep, which panics on any `Err`;
//! * **the drain leak** — `transferToPerp` beside a silo: the credit fit the wallet, the end-of-call
//!   `W + Σ` fold did not, so the call reverted with its writes already landed — and, through the
//!   call shell, the custody theft that poisoned account enabled (a reverted `deposit` whose spot
//!   credit stayed while its ERC-20 legs rolled back, then `withdraw` — today the custody vault's
//!   `vaultDeposit` / `vaultWithdraw`);
//! * **the `Σ` mint** — `addPositionMargin` with `Σ` near `i64::MAX`: `save_position`'s `Σ` add
//!   failed after the position write;
//! * **the fee sink** — the fee recipient near `i64::MAX`: its credit refused every fee-bearing
//!   trade on the chain after the match had written.
//!
//! Each checks the value it moves is conserved, to the unit. And the two account VIEWS, which carry
//! the same wallet-derived numbers at `int128` / `uint128`, read such an account exactly instead of
//! reverting (the last test).

use super::*;
use crate::account::{run_get_account, run_transfer_from_perp, run_transfer_to_perp};
use crate::interface::IPerpDex::{
    getAccountCall, getAccountMarginCall, transferFromPerpCall, transferToPerpCall,
    AccountBalanceChanged, Liquidation,
};
use crate::margin::view::run_get_account_margin;

/// `(totalWalletBalance, totalCrossWalletBalance)` of every `AccountBalanceChanged` row of `user`
/// with `reason`.
fn headers(
    logs: &[primitives::Log],
    user: Address,
    reason: AccountUpdateReason,
) -> Vec<(i128, i128)> {
    decode_events::<AccountBalanceChanged>(logs)
        .iter()
        .filter(|e| e.user == user && e.reason == reason.code())
        .map(|e| (e.totalWalletBalance, e.totalCrossWalletBalance))
        .collect()
}

/// `spot + W + Σ pos.margin` of `user` — what a transfer between its wallets must conserve.
fn money(ctx: &mut TestCtx, user: Address) -> i128 {
    let a = storage::load_account(ctx, user).unwrap();
    let spot: U256 = a.usdc_balance.clone().into();
    i128::try_from(spot).unwrap() + a.perp_wallet_balance + a.total_position_margin
}

/// **Probe A.** ALICE ISOLATED long 10 @ $100 at 5x on a `MARGIN` silo, with
/// `W + Σ = i64::MAX − 1 + extra`, owed `+1` of funding; the mark drops to $75 and the ORACLE'S
/// SWEEP liquidates her against WHALE's short. The funding settle publishes its header at
/// `i64::MAX + extra` — at `extra ≥ 1` that `Err`ed in `i64`, inside the sweep, which `panic!`s on
/// any `Err` (a node halt). Now the sweep completes, she is closed, and the header is published
/// past `i64`, unclamped.
#[test]
fn probe_a_an_isolated_long_at_the_balance_brim_is_liquidated_by_the_sweep() {
    for extra in [0i64, 1, 1_000] {
        let mut ctx = make_ctx();
        setup_market(&mut ctx);
        let wallet = i64::MAX - MARGIN - 1 + extra;
        seed_position_account(&mut ctx, ALICE, QTY, -ENTRY_VALUE, MARGIN, 5, wallet);
        seed_absorbing_short(&mut ctx, 1);
        set_funding_index(&mut ctx, -10);
        let market = storage::load_market(&mut ctx, MARKET_ID).unwrap().unwrap();
        let alice = position(&mut ctx, ALICE);
        let payment =
            crate::risk::funding::pending_funding_payment(-10, &alice, &market).unwrap();
        assert_eq!(payment, 1, "extra {extra}: the fixture owes the long +1");
        let _ = JournalTr::take_logs(ctx.journal_mut());

        oracle_tick(&mut ctx, 7_500, 31);
        let logs = JournalTr::take_logs(ctx.journal_mut());
        let liq: Vec<Address> =
            decode_events::<Liquidation>(&logs).iter().map(|l| l.user).collect();
        assert_eq!(liq, [ALICE], "extra {extra}: the sweep liquidated her");
        assert_eq!(position(&mut ctx, ALICE).amount, 0, "extra {extra}: closed");
        let brim = i128::from(i64::MAX) - 1 + i128::from(extra);
        assert_eq!(
            headers(&logs, ALICE, AccountUpdateReason::FundingFee),
            [(brim + 1, i128::from(wallet))],
            "extra {extra}: the funding header, W + Σ + 1, unclamped"
        );
        // The silo went to the close; the wallet is untouched by an isolated close at or below its
        // bankruptcy price, and is exactly what the published rows end on.
        let after = storage::load_account(&mut ctx, ALICE).unwrap();
        assert_eq!(after.total_position_margin, 0, "extra {extra}");
        assert!(after.perp_wallet_balance >= i128::from(wallet), "extra {extra}: {after:?}");
    }
}

/// **The drain leak.** ALICE holds an isolated silo (`Σ = MARGIN`) and `W = i64::MAX − MARGIN −
/// 10`; `transferToPerp(100)` fits the wallet's own ceiling (`W ≤ i64::MAX`) but takes `W + Σ` to
/// `i64::MAX + 90`. The end-of-call drain used to fold that header in `i64` AFTER the transfer had
/// written — a reverted call whose writes stayed. Now the row is published and the money conserved;
/// `transferFromPerp(100)` takes it back the same way. A credit past the wallet's own ceiling is
/// still refused, before anything is written.
#[test]
fn a_transfer_beside_a_silo_past_the_header_brim_is_published_and_conserved() {
    // Enough spot for the refused credit below to be refused by the wallet, not by the spot check.
    const SPOT: u64 = 1_000_000_000;
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    let wallet = i64::MAX - MARGIN - 10;
    seed_position_account(&mut ctx, ALICE, QTY, -ENTRY_VALUE, MARGIN, 5, wallet);
    let mut a = storage::load_account(&mut ctx, ALICE).unwrap();
    a.usdc_balance = U256::from(SPOT).into();
    storage::save_account(&mut ctx, ALICE, a, AccountUpdateReason::Adjustment).unwrap();
    storage::flush_account_snapshots(&mut ctx).unwrap();
    let total = money(&mut ctx, ALICE);
    let _ = JournalTr::take_logs(ctx.journal_mut());

    storage::begin_perp_call(&mut ctx);
    run_transfer_to_perp(&transferToPerpCall { amount: 100 }.abi_encode(), ALICE, &mut ctx)
        .unwrap();
    storage::flush_account_snapshots(&mut ctx).unwrap();
    let logs = JournalTr::take_logs(ctx.journal_mut());
    let w = i128::from(wallet) + 100;
    assert_eq!(
        headers(&logs, ALICE, AccountUpdateReason::AssetTransfer),
        [(w + i128::from(MARGIN), w)],
        "the drain row, W + Σ = i64::MAX + 90"
    );
    assert!(w + i128::from(MARGIN) > i128::from(i64::MAX));
    assert_eq!(money(&mut ctx, ALICE), total, "spot + W + Σ conserved");

    // The wallet's own ceiling (`MAX_PERP_WALLET_BALANCE`) still refuses, write-free.
    let before = storage::load_account(&mut ctx, ALICE).unwrap();
    let past = u64::try_from(i128::from(i64::MAX) - w + 1).unwrap();
    storage::begin_perp_call(&mut ctx);
    let refused = transferToPerpCall { amount: past }.abi_encode();
    let err = run_transfer_to_perp(&refused, ALICE, &mut ctx).unwrap_err();
    assert_eq!(err, perp_err("perp wallet: balance overflow"));
    assert_eq!(storage::load_account(&mut ctx, ALICE).unwrap(), before, "nothing written");

    storage::begin_perp_call(&mut ctx);
    run_transfer_from_perp(&transferFromPerpCall { amount: 100 }.abi_encode(), ALICE, &mut ctx)
        .unwrap();
    storage::flush_account_snapshots(&mut ctx).unwrap();
    let logs = JournalTr::take_logs(ctx.journal_mut());
    assert_eq!(
        headers(&logs, ALICE, AccountUpdateReason::AssetTransfer),
        [(i128::from(i64::MAX) - 10, i128::from(wallet))]
    );
    assert_eq!(money(&mut ctx, ALICE), total, "and back, conserved");
    let spot: U256 = storage::load_account(&mut ctx, ALICE).unwrap().usdc_balance.into();
    assert_eq!(spot, U256::from(SPOT));
}

/// The `Error(string)` reason of a shell output that reverted.
fn revert_reason(out: &crate::PerpOutput) -> String {
    assert!(out.reverted, "the call did not revert");
    let b = &out.bytes;
    assert_eq!(&b[..4], &[0x08, 0xc3, 0x79, 0xa0], "Error(string) selector");
    let len = U256::from_be_slice(&b[36..68]).to::<usize>();
    String::from_utf8(b[68..68 + len].to_vec()).unwrap()
}

/// **The drain-leak custody chain, end to end through the call shell.** The release probe behind
/// T1 stole custody with legal calls only: an account at the spot cap moved into its wallet, with
/// an ISOLATED silo beside it, so `W + Σ = i64::MAX`; then
///  1. `transferToPerp(m)` — the credit fits the wallet's own ceiling, the end-of-call `W + Σ`
///     drain did not fit `i64`: a REVERTED receipt over writes that stayed (`W = i64::MAX`);
///  2. `deposit(X)` on that poisoned account — reverted too, so its two ERC-20 legs rolled back
///     with the EVM frame, while the off-trie spot credit `+X` stayed;
///  3. `transferFromPerp(m)` un-poisoned it, and `withdraw(X)` paid `X` out of custody for free.
///
/// The money now enters and leaves through the custody vault (`vaultDeposit` / `vaultWithdraw`,
/// called by the test vault), and the engine no longer sees the token, so the custody is the test's
/// own record: Σ vault deposits − Σ vault withdrawals. Every step SUCCEEDS (or, past a ceiling, is
/// refused before it writes anything), so the vault's custody and the perp ledger always move
/// together. Asserted at every step: the custody equals ALICE's claims `spot + W + Σ` to the unit
/// (she is the only depositor). No call here may revert except the three refusals, each
/// write-free; in a test build a revert over writes would trip the shell's strict backstop check.
#[test]
fn the_drain_leak_custody_chain_moves_ledger_and_custody_together() {
    use crate::tests::test_vault::{
        install_test_vault, vault_deposit_input, vault_withdraw_input, TEST_VAULT,
    };
    use crate::PerpHost;
    /// A wallet's worth: the spot cap is `i64::MAX`, and so is the wallet's user money-in ceiling.
    const CAP: u64 = i64::MAX.unsigned_abs();
    /// The deposit the probe stole.
    const X: u64 = 5_000_000;
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    install_test_vault(&mut ctx);
    // ALICE's money arrives only through the vault: no seeded wallet.
    let fresh = UserAccount::default();
    storage::save_account(&mut ctx, ALICE, fresh, AccountUpdateReason::Adjustment).unwrap();
    storage::flush_account_snapshots(&mut ctx).unwrap();

    // The vault's custody — what it took in less what it paid out (the test's record).
    let custody = std::cell::Cell::new(0i128);
    // Custody == claims: checked after every call.
    let conserved = |ctx: &mut TestCtx, step: &str| {
        assert_eq!(custody.get(), money(ctx, ALICE), "{step}: custody == spot + W + Σ");
    };
    let call_as = |ctx: &mut TestCtx, caller: Address, input: Vec<u8>, step: &str| {
        let _ = JournalTr::take_logs(ctx.journal_mut());
        let out = run_perp_dex_call(&input, 30_000_000, caller, U256::ZERO, false, ctx).unwrap();
        assert!(!out.reverted, "{step}: reverted `{}`", revert_reason(&out));
        conserved(ctx, step);
        JournalTr::take_logs(ctx.journal_mut())
    };
    let call = |ctx: &mut TestCtx, input: Vec<u8>, step: &str| call_as(ctx, ALICE, input, step);
    // The vault took `amount` in (custody first: `call_as` checks it after the call).
    let deposit = |ctx: &mut TestCtx, amount: u64, step: &str| {
        custody.set(custody.get() + i128::from(amount));
        call_as(ctx, TEST_VAULT, vault_deposit_input(ALICE, amount), step);
    };
    let withdraw = |ctx: &mut TestCtx, amount: u64, step: &str| {
        custody.set(custody.get() - i128::from(amount));
        call_as(ctx, TEST_VAULT, vault_withdraw_input(ALICE, amount), step);
    };
    let refused_as = |ctx: &mut TestCtx, caller: Address, input: Vec<u8>, expect: &str| {
        let writes = ctx.perp_write_count();
        let before = storage::load_account(ctx, ALICE).unwrap();
        let out = run_perp_dex_call(&input, 30_000_000, caller, U256::ZERO, false, ctx).unwrap();
        assert_eq!(revert_reason(&out), expect);
        assert_eq!(ctx.perp_write_count(), writes, "[{expect}] wrote perp state");
        let after = storage::load_account(ctx, ALICE).unwrap();
        assert_eq!(after, before, "[{expect}] moved the account");
        conserved(ctx, expect);
    };
    let refused =
        |ctx: &mut TestCtx, input: Vec<u8>, expect: &str| refused_as(ctx, ALICE, input, expect);

    // To the spot cap, and all of it into the wallet: `W` at its own ceiling.
    deposit(&mut ctx, CAP, "deposit to the cap");
    refused_as(
        &mut ctx,
        TEST_VAULT,
        vault_deposit_input(ALICE, 1u64),
        "vaultDeposit: total balance would exceed i64::MAX",
    );
    call(&mut ctx, transferToPerpCall { amount: CAP }.abi_encode(), "transferToPerp the cap");
    // An isolated open's money-neutral half — `m` from the wallet into a silo, as an open at the
    // entry price with no fee leaves it — so `W + Σ = i64::MAX` exactly.
    let m = MARGIN;
    let mut a = storage::load_account(&mut ctx, ALICE).unwrap();
    a.perp_wallet_balance -= i128::from(m);
    storage::save_account(&mut ctx, ALICE, a, AccountUpdateReason::Adjustment).unwrap();
    storage::save_position(
        &mut ctx,
        ALICE,
        MARKET_ID,
        &PerpPosition {
            amount: QTY,
            v_quote_balance: -ENTRY_VALUE,
            margin: m,
            leverage: 5,
            margin_type: crate::types::MarginType::Isolated.code(),
            ..crate::margin::margin_type::never_set_position()
        },
        AccountUpdateReason::Adjustment,
    )
    .unwrap();
    storage::flush_account_snapshots(&mut ctx).unwrap();
    conserved(&mut ctx, "the silo");
    let m_u64 = m.unsigned_abs();

    // 1. The poisoning transfer: now a success, its drain row published past `i64`.
    deposit(&mut ctx, m_u64, "deposit m");
    let poison = transferToPerpCall { amount: m_u64 }.abi_encode();
    let logs = call(&mut ctx, poison, "transferToPerp m");
    let cap = i128::from(i64::MAX);
    assert_eq!(
        headers(&logs, ALICE, AccountUpdateReason::AssetTransfer),
        [(cap + i128::from(m), cap)],
        "the drain row: W + Σ = i64::MAX + m, unclamped"
    );
    // Past the wallet's own ceiling a credit is still refused — before it writes anything.
    deposit(&mut ctx, 1, "deposit 1");
    let past = transferToPerpCall { amount: 1 }.abi_encode();
    refused(&mut ctx, past, "perp wallet: balance overflow");

    // 2. The deposit lands whole: the vault's custody AND the spot credit, together.
    deposit(&mut ctx, X, "deposit X");

    // 3. Out again: what comes back is exactly what went in.
    call(&mut ctx, transferFromPerpCall { amount: m_u64 }.abi_encode(), "transferFromPerp m");
    let spot = 1 + X + m_u64;
    withdraw(&mut ctx, spot, "withdraw");
    assert_eq!(custody.get(), i128::from(CAP), "the vault keeps exactly the wallet's worth");
    let after = storage::load_account(&mut ctx, ALICE).unwrap();
    let spot_after: U256 = after.usdc_balance.clone().into();
    assert_eq!(spot_after, U256::ZERO, "all of the spot withdrawn");
    assert_eq!(after.perp_wallet_balance + after.total_position_margin, cap, "W + Σ unchanged");
    refused_as(
        &mut ctx,
        TEST_VAULT,
        vault_withdraw_input(ALICE, 1u64),
        "vaultWithdraw: insufficient internal balance",
    );
}

/// **The `Σ` mint.** ALICE holds two isolated silos whose margins sum to `i64::MAX − 10`;
/// `addPositionMargin(50)` on the second takes `Σ` to `i64::MAX + 40`. `save_position` used to add
/// that in `i64` AFTER writing the position — the position kept the 50 while the wallet debit was
/// never saved: money from nowhere. Now `W + Σ` is conserved to the unit and the stored `Σ` is the
/// exact sum of the margins.
#[test]
fn add_position_margin_with_sigma_at_the_brim_conserves_w_plus_sigma() {
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    const M2: u64 = 2;
    let mut market = storage::load_market(&mut ctx, MARKET_ID).unwrap().unwrap();
    market.market_id = M2;
    storage::save_market(&mut ctx, &market).unwrap();
    storage::save_mark_price(&mut ctx, M2, ENTRY_PRICE).unwrap();
    let small = MARGIN;
    let big = i64::MAX - 10 - small;
    let isolated = |amount: i64, v_quote_balance: i64, margin: i64| PerpPosition {
        amount,
        v_quote_balance,
        margin,
        leverage: 5,
        margin_type: crate::types::MarginType::Isolated.code(),
        ..crate::margin::margin_type::never_set_position()
    };
    seed_position_account(&mut ctx, ALICE, QTY, -ENTRY_VALUE, big, 5, 1_000_000_000);
    storage::save_position(
        &mut ctx,
        ALICE,
        M2,
        &isolated(QTY, -ENTRY_VALUE, small),
        AccountUpdateReason::Adjustment,
    )
    .unwrap();
    storage::flush_account_snapshots(&mut ctx).unwrap();
    let before = storage::load_account(&mut ctx, ALICE).unwrap();
    assert_eq!(before.total_position_margin, i128::from(i64::MAX) - 10);
    let total = before.perp_wallet_balance + before.total_position_margin;
    let _ = JournalTr::take_logs(ctx.journal_mut());

    storage::begin_perp_call(&mut ctx);
    run_add_position_margin(
        &addPositionMarginCall { marketId: M2, amount: 50 }.abi_encode(),
        ALICE,
        &mut ctx,
    )
    .unwrap();
    storage::flush_account_snapshots(&mut ctx).unwrap();
    let after = storage::load_account(&mut ctx, ALICE).unwrap();
    let silos = [MARKET_ID, M2].map(|m| storage::load_position(&mut ctx, ALICE, m).unwrap().margin);
    assert_eq!(silos, [big, small + 50]);
    assert_eq!(after.total_position_margin, i128::from(big) + i128::from(small) + 50);
    assert!(after.total_position_margin > i128::from(i64::MAX));
    assert_eq!(after.perp_wallet_balance, before.perp_wallet_balance - 50);
    assert_eq!(after.perp_wallet_balance + after.total_position_margin, total, "no mint");
    let logs = JournalTr::take_logs(ctx.journal_mut());
    let rows = headers(&logs, ALICE, AccountUpdateReason::MarginTransfer);
    assert_eq!(rows.last(), Some(&(total, after.perp_wallet_balance)), "published: {rows:?}");
}

/// **The fee sink.** The fee recipient's wallet sits at `i64::MAX` — the user money-in ceiling —
/// and a taker pays a 10 bps fee. The credit used to be held to the `i64` wallet (a read-only fit
/// check, then the credit, both after the match's writes), which refused EVERY fee-bearing trade
/// on the chain once one account reached it. Now the sink is uncapped: the trade fills and the fee
/// lands exactly, past `i64::MAX`.
#[test]
fn the_fee_recipient_past_i64_does_not_refuse_a_trade() {
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    let admin_wallet = i128::from(i64::MAX);
    storage::save_account(
        &mut ctx,
        ADMIN,
        UserAccount { perp_wallet_balance: admin_wallet, ..UserAccount::default() },
        AccountUpdateReason::Adjustment,
    )
    .unwrap();
    storage::save_account(
        &mut ctx,
        ALICE,
        UserAccount { perp_wallet_balance: 1_000_000_000_000, ..UserAccount::default() },
        AccountUpdateReason::Adjustment,
    )
    .unwrap();
    storage::save_user_fee_rates(
        &mut ctx,
        ALICE,
        UserFeeRates { maker_fee_ppm: 0, taker_fee_ppm: 1_000 },
    )
    .unwrap();
    storage::flush_account_snapshots(&mut ctx).unwrap();
    place_order(&mut ctx, MAKER, 1, ENTRY_PRICE, QTY as u64);
    let _ = JournalTr::take_logs(ctx.journal_mut());

    storage::begin_perp_call(&mut ctx);
    place_order(&mut ctx, ALICE, 0, ENTRY_PRICE, QTY as u64);
    storage::flush_account_snapshots(&mut ctx).unwrap();
    assert_eq!(position(&mut ctx, ALICE).amount, QTY, "the trade filled");
    // 10 bps of the $1,000 notional.
    let fee = 1_000_000;
    let admin = storage::load_account(&mut ctx, ADMIN).unwrap();
    assert_eq!(admin.perp_wallet_balance, admin_wallet + fee, "the fee, exactly, past i64::MAX");
    let logs = JournalTr::take_logs(ctx.journal_mut());
    assert_eq!(
        headers(&logs, ADMIN, AccountUpdateReason::Order).last(),
        Some(&(admin_wallet + fee, admin_wallet + fee)),
        "the fee recipient's row, unclamped"
    );
}

/// **The views.** `getAccount` and `getAccountMargin` carry every field derived from the wallet at
/// `int128` / `uint128`. An account whose wallet is past `i64::MAX` — the fee sink, realized PnL and
/// funding all credit it uncapped — made both views REVERT (`… exceeds i64`) while they narrowed
/// those fields, so the account that most needed watching could not be read; past `u64::MAX`,
/// `maxWithdrawAmount` could not be published either. Now each field is the stored number to the
/// unit, the identities between them hold past both widths, and the event agrees.
#[test]
fn the_account_views_report_a_wallet_past_i64_and_u64_exactly() {
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    let wallet = i128::from(u64::MAX) + 1_000;
    storage::save_account(
        &mut ctx,
        ALICE,
        UserAccount { perp_wallet_balance: wallet, ..UserAccount::default() },
        AccountUpdateReason::Adjustment,
    )
    .unwrap();
    // An ISOLATED silo beside it, so the gross wallet differs from the cross one.
    storage::save_position(
        &mut ctx,
        ALICE,
        MARKET_ID,
        &PerpPosition {
            amount: QTY,
            v_quote_balance: -ENTRY_VALUE,
            margin: MARGIN,
            leverage: 5,
            margin_type: crate::types::MarginType::Isolated.code(),
            ..crate::margin::margin_type::never_set_position()
        },
        AccountUpdateReason::Adjustment,
    )
    .unwrap();
    storage::flush_account_snapshots(&mut ctx).unwrap();
    let logs = JournalTr::take_logs(ctx.journal_mut());
    let gross = wallet + i128::from(MARGIN);

    let a = getAccountCall::abi_decode_returns(
        &run_get_account(&getAccountCall { user: ALICE }.abi_encode(), &mut ctx).unwrap(),
    )
    .unwrap();
    assert_eq!(a.totalCrossWalletBalance, wallet, "the stored wallet, no cross funding");
    assert_eq!(a.totalWalletBalance, gross, "cross + the silo");
    assert_eq!(a.totalMarginBalance, gross + i128::from(a.totalUnrealizedProfit));
    assert_eq!(a.crossMarginBalance, wallet, "no cross position: E is the cross wallet");
    assert_eq!(a.availableBalance, wallet - i128::from(a.totalOpenOrderInitialMargin));
    assert_eq!(a.maxWithdrawAmount, a.availableBalance.unsigned_abs(), "X = A ≥ 0");
    assert!(a.maxWithdrawAmount > u128::from(u64::MAX), "past both old widths");
    assert_eq!(a.positions.len(), 1);
    assert_eq!(a.positions[0].isolatedWallet, MARGIN);

    let m = getAccountMarginCall::abi_decode_returns(
        &run_get_account_margin(
            &getAccountMarginCall { user: ALICE, marketIds: vec![MARKET_ID] }.abi_encode(),
            &mut ctx,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        (m.totalCrossWalletBalance, m.crossMarginBalance, m.availableBalance),
        (a.totalCrossWalletBalance, a.crossMarginBalance, a.availableBalance),
        "getAccountMargin over the index's one market: the same three numbers"
    );

    // And the event the seeding published says the same.
    assert_eq!(
        headers(&logs, ALICE, AccountUpdateReason::Adjustment).last(),
        Some(&(a.totalWalletBalance, a.totalCrossWalletBalance))
    );
}
