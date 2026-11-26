//! T2, amendment H2: validate the FINAL silo, not the intermediate funding landing — so the owner of
//! an ISOLATED position whose pending funding takes its silo past `i64` can always get out.
//!
//! * A close that takes the position to 0 — by any route: a user close, `closePosition`, a
//!   reduce-only fill to zero, a fired stop that closes fully — settles its funding in the
//!   liquidation's floor/cap mode (`trading::settlement`'s `taker_silo_mode`): its final silo is 0,
//!   so the landing's range does not matter. This keeps T4's quarantine exit (amendment A1: a
//!   quarantined position trades reduce-only, and closing it ends the quarantine), which a refused
//!   landing would have locked.
//! * `removePositionMargin` takes the post-funding silo `M` exactly (`i128`) and needs only
//!   `M − amount` to fit.
//! * Everything else that leaves the silo open keeps the pre-write refusal
//!   "arithmetic overflow (funding: position margin)" (amendment Q2): a partial close here.
//!
//! Fixture: `setup_market` (`bd 0`, `pd 2`, mark $100), so a `QTY` = 10 position's funding is
//! `∓ ⌊index_delta / 10⌋`.

use super::*;
use crate::interface::IPerpDex::{
    AccountBalanceChanged, FundingSettled, InsuranceFundChanged, InsuranceFundDepleted,
    PositionChanged, PositionMarginAdjusted, Trade,
};
use crate::risk::funding::SILO_FLOOR;

const OVERFLOW: &str = "arithmetic overflow (funding: position margin)";

/// ALICE's ISOLATED position of `amount` @ $100 on a silo of `margin`, anchored at index 0.
fn seed_alice(ctx: &mut TestCtx, amount: i64, margin: i64) {
    storage::save_position(
        ctx,
        ALICE,
        MARKET_ID,
        &PerpPosition {
            amount,
            v_quote_balance: -amount * 100_000_000,
            margin,
            leverage: 5,
            last_funding_index: 0,
            ..crate::margin::margin_type::never_set_position()
        },
        AccountUpdateReason::Adjustment,
    )
    .unwrap();
}

/// A reduce-only IOC order of ALICE's at $100.
fn reduce_only(ctx: &mut TestCtx, side: Side, qty: u64) -> Result<Bytes, PerpError> {
    run_place_order(
        &placeOrderCall {
            marketId: MARKET_ID,
            side: side as u8,
            price: ENTRY_PRICE,
            quantity: qty,
            orderType: 0,
            tif: 1,
            clientOrderId: FixedBytes::default(),
            flags: 1,
        }
        .abi_encode(),
        ALICE,
        ctx,
    )
}

/// What a refused call must leave bit-identical, and that it logged nothing.
fn untouched(ctx: &mut TestCtx) -> (PerpPosition, UserAccount, u128, u64) {
    (
        position(ctx, ALICE),
        storage::load_account(ctx, ALICE).unwrap(),
        storage::load_insurance_fund(ctx).unwrap(),
        ctx.perp_write_count(),
    )
}

/// The insurance fund's whole absorption over `logs`: `Σ −delta` of its debits plus `Σ badDebt`.
fn fund_absorption(logs: &[primitives::Log]) -> u128 {
    decode_events::<InsuranceFundChanged>(logs)
        .iter()
        .filter(|e| e.delta < 0)
        .map(|e| u128::from(e.delta.unsigned_abs()))
        .chain(decode_events::<InsuranceFundDepleted>(logs).iter().map(|e| u128::from(e.badDebt)))
        .sum()
}

/// **A QUARANTINED isolated long whose funding DEBT passed `i64` can still be fully closed by its
/// owner.** Index `1e20` on ALICE's long of 10 (silo `2e8`): she owes `1e19`, so `M =
/// −9_999_999_999_800_000_000`, below `SILO_FLOOR`. Her position is quarantined (T4), so no sweep
/// liquidates it: her own reduce-only close is the only exit.
///
/// A PARTIAL close leaves the silo open and is refused before any write (Q2). The FULL close settles
/// her funding in the floor mode: `FundingSettled(−1e19)`, the fund absorbing `SILO_FLOOR − M` right
/// after it, the group at the floor; the close into MAKER's bid at $100 (`uPnL = 0`) books the
/// floored silo's shortfall as bad debt. The fund absorbs `−(uPnL + M)` in total — exactly the
/// unfloored silo's shortfall — she goes flat, and the quarantine ends with the position.
#[test]
fn a_quarantined_position_whose_funding_debt_passed_i64_can_be_closed_by_its_owner() {
    const INDEX: i128 = 100_000_000_000_000_000_000;
    const M: i128 = -9_999_999_999_800_000_000;
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    seed_alice(&mut ctx, QTY, MARGIN);
    storage::quarantine_position(&mut ctx, ALICE, MARKET_ID).unwrap();
    place_maker_order(&mut ctx, Side::Buy as u8, ENTRY_PRICE, QTY as u64);
    set_funding_index(&mut ctx, INDEX);
    let market = storage::load_market(&mut ctx, MARKET_ID).unwrap().unwrap();
    let alice = position(&mut ctx, ALICE);
    assert!(alice.liq_quarantined);
    let pf = crate::risk::funding::pending_funding_payment(INDEX, &alice, &market).unwrap();
    assert_eq!(i128::from(alice.margin) + pf, M);
    let _ = JournalTr::take_logs(ctx.journal_mut());

    // Half of it leaves the silo open: the landing must fit, and does not.
    let before = untouched(&mut ctx);
    let err = reduce_only(&mut ctx, Side::Sell, 5).unwrap_err();
    assert!(err.is_overflow(), "{err}");
    assert_eq!(err.to_string(), OVERFLOW);
    assert_eq!(untouched(&mut ctx), before, "the refused partial close wrote");
    assert!(JournalTr::take_logs(ctx.journal_mut()).is_empty());

    // All of it: the final silo is 0.
    reduce_only(&mut ctx, Side::Sell, QTY as u64).expect("the owner closes out");
    let logs = JournalTr::take_logs(ctx.journal_mut());
    let settled = decode_events::<FundingSettled>(&logs);
    assert_eq!((settled.len(), settled[0].user, settled[0].amount), (1, ALICE, pf));
    // The taker's funding group follows the maker's fill rows (the walk queues it at finalize).
    let rows = super::funding_liquidation_rows(&logs);
    let at = rows.iter().position(|r| *r == "FundingSettled").unwrap();
    assert_eq!(
        rows[at..at + 4],
        ["FundingSettled", "InsuranceFundDepleted", "AccountBalanceChanged", "PositionChanged"],
        "the payment, the floor's excess, then the group at the floor"
    );
    let alice_row = decode_events::<PositionChanged>(&logs).into_iter().find(|p| p.user == ALICE);
    assert_eq!(alice_row.unwrap().margin, SILO_FLOOR, "the funding row: the floor");
    let trades: Vec<(Address, u64)> =
        decode_events::<Trade>(&logs).iter().map(|t| (t.taker, t.quantity)).collect();
    assert_eq!(trades, [(ALICE, QTY as u64)]);
    assert_eq!(fund_absorption(&logs), M.unsigned_abs(), "exactly −(uPnL + M), uPnL = 0");
    let after = position(&mut ctx, ALICE);
    assert_eq!((after.amount, after.margin), (0, 0));
    assert!(!after.liq_quarantined, "the quarantine ends with the position");
}

/// **…and one whose funding CREDIT passed `i64`.** ALICE short 10 @ $100 on a silo of
/// `i64::MAX − 1`, owed `+2` at index 20: `M = i64::MAX + 1`. Quarantined. A partial close is
/// refused (Q2); the FULL close caps the silo at `i64::MAX` and credits the `1` it cannot hold to
/// her wallet (the funding header shows it), then the close at $100 (`uPnL = 0`) returns the capped
/// silo: her wallet ends at `W0 + M` exactly, and the fund is untouched.
#[test]
fn a_quarantined_position_whose_funding_credit_passed_i64_can_be_closed_by_its_owner() {
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    seed_alice(&mut ctx, -QTY, i64::MAX - 1);
    storage::quarantine_position(&mut ctx, ALICE, MARKET_ID).unwrap();
    place_maker_order(&mut ctx, Side::Sell as u8, ENTRY_PRICE, QTY as u64);
    set_funding_index(&mut ctx, 20);
    let market = storage::load_market(&mut ctx, MARKET_ID).unwrap().unwrap();
    let alice = position(&mut ctx, ALICE);
    assert_eq!(crate::risk::funding::pending_funding_payment(20, &alice, &market).unwrap(), 2);
    let w0 = storage::load_account(&mut ctx, ALICE).unwrap().perp_wallet_balance;
    let if0 = storage::load_insurance_fund(&mut ctx).unwrap();
    let _ = JournalTr::take_logs(ctx.journal_mut());

    let before = untouched(&mut ctx);
    let err = reduce_only(&mut ctx, Side::Buy, 5).unwrap_err();
    assert_eq!(err.to_string(), OVERFLOW);
    assert_eq!(untouched(&mut ctx), before, "the refused partial close wrote");
    assert!(JournalTr::take_logs(ctx.journal_mut()).is_empty());

    reduce_only(&mut ctx, Side::Buy, QTY as u64).expect("the owner closes out");
    let logs = JournalTr::take_logs(ctx.journal_mut());
    let rows = super::funding_liquidation_rows(&logs);
    let at = rows.iter().position(|r| *r == "FundingSettled").unwrap();
    assert_eq!(rows[at..at + 3], ["FundingSettled", "AccountBalanceChanged", "PositionChanged"]);
    assert_eq!(decode_events::<FundingSettled>(&logs)[0].amount, 2);
    let header = decode_events::<AccountBalanceChanged>(&logs);
    let alice_header = header.iter().find(|h| h.user == ALICE).unwrap();
    assert_eq!(alice_header.totalCrossWalletBalance, w0 + 1, "the spill");
    let alice_row = decode_events::<PositionChanged>(&logs).into_iter().find(|p| p.user == ALICE);
    assert_eq!(alice_row.unwrap().margin, i64::MAX, "the cap");
    let after = position(&mut ctx, ALICE);
    assert_eq!((after.amount, after.margin), (0, 0));
    assert!(!after.liq_quarantined);
    let w = storage::load_account(&mut ctx, ALICE).unwrap().perp_wallet_balance;
    let fee = i128::from(decode_events::<Trade>(&logs)[0].takerFee);
    assert_eq!(w, w0 + i128::from(i64::MAX) + 1 - fee, "W0 + M, less the taker fee");
    assert_eq!(storage::load_insurance_fund(&mut ctx).unwrap(), if0);
}

/// **`removePositionMargin` validates the FINAL silo.** ALICE long 10 @ $100 (mark $100, so
/// `uPnL = 0`) on a silo of `i64::MAX − 1`, owed `+200` at index −2_000: `M = i64::MAX + 199`.
///
/// * `remove(100)` would leave `i64::MAX + 99`: refused before any write (Q2 — the silo stays open).
/// * `remove(199)` leaves exactly `i64::MAX`: accepted. Its funding group is `FundingSettled(200)`
///   and the header (`wb` carrying `M` exactly) WITHOUT a position row — its `int64` margin cannot
///   carry `M` — and the call's own group, right after, carries the final row.
/// * A later `remove(1_000_000)` (nothing pending) works as always.
#[test]
fn remove_position_margin_works_when_the_final_silo_fits() {
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    seed_alice(&mut ctx, QTY, i64::MAX - 1);
    set_funding_index(&mut ctx, -2_000);
    let market = storage::load_market(&mut ctx, MARKET_ID).unwrap().unwrap();
    let alice = position(&mut ctx, ALICE);
    assert_eq!(crate::risk::funding::pending_funding_payment(-2_000, &alice, &market).unwrap(), 200);
    let account = storage::load_account(&mut ctx, ALICE).unwrap();
    let (w0, sigma0) = (account.perp_wallet_balance, account.total_position_margin);
    let _ = JournalTr::take_logs(ctx.journal_mut());
    let remove = |ctx: &mut TestCtx, amount: u64| {
        run_remove_position_margin(
            &removePositionMarginCall { marketId: MARKET_ID, amount }.abi_encode(),
            ALICE,
            ctx,
        )
    };

    let before = untouched(&mut ctx);
    let err = remove(&mut ctx, 100).unwrap_err();
    assert!(err.is_overflow(), "{err}");
    assert_eq!(err.to_string(), OVERFLOW);
    assert_eq!(untouched(&mut ctx), before, "the refused removal wrote");
    assert!(JournalTr::take_logs(ctx.journal_mut()).is_empty());

    remove(&mut ctx, 199).expect("the final silo is i64::MAX");
    let logs = JournalTr::take_logs(ctx.journal_mut());
    let rows = super::funding_liquidation_rows(&logs);
    assert_eq!(
        rows,
        ["FundingSettled", "AccountBalanceChanged", "AccountBalanceChanged", "PositionChanged"],
        "the funding group has no row; the removal's group carries the final one"
    );
    assert_eq!(decode_events::<FundingSettled>(&logs)[0].amount, 200);
    let headers = decode_events::<AccountBalanceChanged>(&logs);
    let m = i128::from(i64::MAX) + 199;
    assert_eq!(
        (headers[0].totalCrossWalletBalance, headers[0].totalWalletBalance),
        (w0, w0 + sigma0 - (i128::from(i64::MAX) - 1) + m),
        "the funding header: the wallet unmoved, the silo at M"
    );
    let adjusted = decode_events::<PositionMarginAdjusted>(&logs);
    assert_eq!((adjusted[0].delta, adjusted[0].margin), (-199, i64::MAX));
    let after = position(&mut ctx, ALICE);
    assert_eq!((after.margin, after.last_funding_index), (i64::MAX, -2_000));
    assert_eq!(storage::load_account(&mut ctx, ALICE).unwrap().perp_wallet_balance, w0 + 199);

    remove(&mut ctx, 1_000_000).expect("an ordinary removal");
    assert_eq!(position(&mut ctx, ALICE).margin, i64::MAX - 1_000_000);
}
