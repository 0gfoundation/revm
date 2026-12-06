//! T2, amendment H2: validate the FINAL silo, not the intermediate funding landing — so the owner of
//! an ISOLATED position whose pending funding takes its silo past `i64` can always get out.
//!
//! * A TAKER order whose fills REDUCE the position without flipping it — by any route: a user
//!   close, a `closePosition` tranche, a reduce-only order, a fired stop — settles its funding in
//!   the liquidation's floor/cap mode (`trading::settlement`'s `taker_silo_mode`). Not only a close
//!   to 0: one order closes at most `maxQuantity` (and `closePosition` fires in `maxQuantity`
//!   tranches), so a position larger than that closes in steps, and each step must land. This
//!   keeps T4's quarantine exit (amendment A1: a quarantined position trades reduce-only, and
//!   closing it ends the quarantine), which a refused landing would have locked.
//! * `addPositionMargin` and `removePositionMargin` take the post-funding silo `M` exactly (`i128`)
//!   and need only `M ± amount` to fit (amendment Q2: every operation whose FINAL silo fits must
//!   succeed).
//! * Everything else keeps the pre-write refusal "arithmetic overflow (funding: position margin)"
//!   (amendment Q2): an order whose fills open, increase or flip the position here.
//!
//! Fixture: `setup_market` (`bd 0`, `pd 2`, mark $100), so a `QTY` = 10 position's funding is
//! `∓ ⌊index_delta / 10⌋`.

use super::*;
use crate::interface::IPerpDex::{
    AccountBalanceChanged, FundingSettled, InsuranceFundChanged, PositionChanged,
    PositionMarginAdjusted, Trade,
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

/// An IOC order of ALICE's at `price` with `flags` (1 = reduce-only).
fn ioc(ctx: &mut TestCtx, side: Side, price: u64, qty: u64, flags: u8) -> Result<Bytes, PerpError> {
    run_place_order(
        &placeOrderCall {
            marketId: MARKET_ID,
            side: side as u8,
            price,
            quantity: qty,
            orderType: 0,
            tif: 1,
            clientOrderId: FixedBytes::default(),
            flags,
        }
        .abi_encode(),
        ALICE,
        ctx,
    )
}

/// A reduce-only IOC order of ALICE's at $100.
fn reduce_only(ctx: &mut TestCtx, side: Side, qty: u64) -> Result<Bytes, PerpError> {
    ioc(ctx, side, ENTRY_PRICE, qty, 1)
}

/// Lowers the market's `maxQuantity` to `q`, so one order can carry at most `q` of a position.
fn set_max_quantity(ctx: &mut TestCtx, q: u64) {
    let mut m = storage::load_market(ctx, MARKET_ID).unwrap().unwrap();
    m.max_quantity = q;
    storage::save_market(ctx, &m).unwrap();
}

/// What a refused call must leave bit-identical, and that it logged nothing.
fn untouched(ctx: &mut TestCtx) -> (PerpPosition, UserAccount, i128, u64) {
    (
        position(ctx, ALICE),
        storage::load_account(ctx, ALICE).unwrap(),
        storage::load_insurance_fund(ctx).unwrap(),
        ctx.perp_write_count(),
    )
}

/// The insurance fund's whole absorption over `logs`: `Σ −delta` of its debits.
fn fund_absorption(logs: &[primitives::Log]) -> u128 {
    // Every absorption is published IN FULL by `InsuranceFundChanged` (O15: the signed fund takes
    // it all, going below zero by what it cannot cover); `InsuranceFundDepleted` only reports the
    // part of it the fund's positive balance did not cover, so it is not added again.
    decode_events::<InsuranceFundChanged>(logs)
        .iter()
        .filter(|e| e.delta < 0)
        .map(|e| u128::from(e.delta.unsigned_abs()))
        .sum()
}

/// **A QUARANTINED isolated long whose funding DEBT passed `i64` can still be closed by its owner —
/// in steps.** Index `1e20` on ALICE's long of 10 (silo `2e8`): she owes `1e19`, so `M =
/// −9_999_999_999_800_000_000`, below `SILO_FLOOR`. Her position is quarantined (T4), so no sweep
/// liquidates it: her own reduce-only orders are the only exit. The market's `maxQuantity` is 5, so
/// no single order can carry her 10.
///
/// The first close of 5 settles her funding in the floor mode: `FundingSettled(−1e19)`, the fund
/// absorbing `SILO_FLOOR − M` right after it, the group at the floor; the close into MAKER's bid at
/// $100 (`uPnL = 0`) books the closed slice's share of the floored silo as bad debt and leaves the
/// rest of it (`trunc0(SILO_FLOOR / 2)`) on the 5 still open. The second close books that. The fund
/// absorbs `−(uPnL + M)` in total — exactly the unfloored silo's shortfall — she goes flat, and the
/// quarantine ends with the position.
#[test]
fn a_quarantined_position_whose_funding_debt_passed_i64_can_be_closed_by_its_owner() {
    const INDEX: i128 = 100_000_000_000_000_000_000;
    const M: i128 = -9_999_999_999_800_000_000;
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    seed_alice(&mut ctx, QTY, MARGIN);
    storage::quarantine_position(&mut ctx, ALICE, MARKET_ID).unwrap();
    place_maker_order(&mut ctx, Side::Buy as u8, ENTRY_PRICE, 5);
    place_maker_order(&mut ctx, Side::Buy as u8, ENTRY_PRICE, 5);
    set_max_quantity(&mut ctx, 5);
    set_funding_index(&mut ctx, INDEX);
    let market = storage::load_market(&mut ctx, MARKET_ID).unwrap().unwrap();
    let alice = position(&mut ctx, ALICE);
    assert!(alice.liq_quarantined);
    let pf = crate::risk::funding::pending_funding_payment(INDEX, &alice, &market).unwrap();
    assert_eq!(i128::from(alice.margin) + pf, M);
    let _ = JournalTr::take_logs(ctx.journal_mut());

    // One order cannot carry the whole position.
    let before = untouched(&mut ctx);
    let err = reduce_only(&mut ctx, Side::Sell, QTY as u64).unwrap_err();
    assert_eq!(err.to_string(), "placeOrder: quantity exceeds maximum");
    assert_eq!(untouched(&mut ctx), before);
    let _ = JournalTr::take_logs(ctx.journal_mut());

    // The first half: the funding settles at the floor, the slice books its share of it.
    reduce_only(&mut ctx, Side::Sell, 5).expect("a reducing close lands at the floor");
    let first = JournalTr::take_logs(ctx.journal_mut());
    let settled = decode_events::<FundingSettled>(&first);
    assert_eq!((settled.len(), settled[0].user, settled[0].amount), (1, ALICE, pf));
    // The taker's funding group follows the maker's fill rows (the walk queues it at finalize).
    let rows = super::funding_liquidation_rows(&first);
    let at = rows.iter().position(|r| *r == "FundingSettled").unwrap();
    // The floor's excess, absorbed in full by the (empty) fund — `InsuranceFundChanged`, then
    // `InsuranceFundDepleted` for what took it below zero (O15 / Q22) — then the group.
    assert_eq!(
        rows[at..at + 5],
        [
            "FundingSettled",
            "InsuranceFundChanged",
            "InsuranceFundDepleted",
            "AccountBalanceChanged",
            "PositionChanged"
        ],
        "the payment, the floor's excess, then the group at the floor"
    );
    let alice_row = decode_events::<PositionChanged>(&first).into_iter().find(|p| p.user == ALICE);
    assert_eq!(alice_row.unwrap().margin, SILO_FLOOR, "the funding row: the floor");
    let half = position(&mut ctx, ALICE);
    assert_eq!((half.amount, half.margin), (5, SILO_FLOOR / 2), "trunc0(SILO_FLOOR · 5 / 10)");
    assert!(half.liq_quarantined, "still open, still quarantined");

    // The second half: nothing pending, the rest of the floored silo booked.
    reduce_only(&mut ctx, Side::Sell, 5).expect("the owner closes out");
    let second = JournalTr::take_logs(ctx.journal_mut());
    assert!(decode_events::<FundingSettled>(&second).is_empty(), "settled by the first close");
    let trades: Vec<(Address, u64)> = decode_events::<Trade>(&first)
        .iter()
        .chain(decode_events::<Trade>(&second).iter())
        .map(|t| (t.taker, t.quantity))
        .collect();
    assert_eq!(trades, [(ALICE, 5), (ALICE, 5)]);
    assert_eq!(
        fund_absorption(&first) + fund_absorption(&second),
        M.unsigned_abs(),
        "exactly −(uPnL + M), uPnL = 0"
    );
    let after = position(&mut ctx, ALICE);
    assert_eq!((after.amount, after.margin), (0, 0));
    assert!(!after.liq_quarantined, "the quarantine ends with the position");
}

/// **…and one whose funding CREDIT passed `i64`.** ALICE short 10 @ $100 on a silo of
/// `i64::MAX − 1`, owed `+2` at index 20: `M = i64::MAX + 1`. Quarantined; `maxQuantity` 5. The
/// first close of 5 caps the silo at `i64::MAX` and credits the `1` it cannot hold to her wallet
/// (the funding header shows it), then releases half the capped silo at $100 (`uPnL = 0`); the
/// second returns the rest. Her wallet ends at `W0 + M` exactly, less the taker fees, and the fund
/// is untouched.
#[test]
fn a_quarantined_position_whose_funding_credit_passed_i64_can_be_closed_by_its_owner() {
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    seed_alice(&mut ctx, -QTY, i64::MAX - 1);
    storage::quarantine_position(&mut ctx, ALICE, MARKET_ID).unwrap();
    place_maker_order(&mut ctx, Side::Sell as u8, ENTRY_PRICE, 5);
    place_maker_order(&mut ctx, Side::Sell as u8, ENTRY_PRICE, 5);
    set_max_quantity(&mut ctx, 5);
    set_funding_index(&mut ctx, 20);
    let market = storage::load_market(&mut ctx, MARKET_ID).unwrap().unwrap();
    let alice = position(&mut ctx, ALICE);
    assert_eq!(crate::risk::funding::pending_funding_payment(20, &alice, &market).unwrap(), 2);
    let w0 = storage::load_account(&mut ctx, ALICE).unwrap().perp_wallet_balance;
    let if0 = storage::load_insurance_fund(&mut ctx).unwrap();
    let _ = JournalTr::take_logs(ctx.journal_mut());

    reduce_only(&mut ctx, Side::Buy, 5).expect("a reducing close lands at the cap");
    let first = JournalTr::take_logs(ctx.journal_mut());
    let rows = super::funding_liquidation_rows(&first);
    let at = rows.iter().position(|r| *r == "FundingSettled").unwrap();
    assert_eq!(rows[at..at + 3], ["FundingSettled", "AccountBalanceChanged", "PositionChanged"]);
    assert_eq!(decode_events::<FundingSettled>(&first)[0].amount, 2);
    let header = decode_events::<AccountBalanceChanged>(&first);
    let alice_header = header.iter().find(|h| h.user == ALICE).unwrap();
    assert_eq!(alice_header.totalCrossWalletBalance, w0 + 1, "the spill");
    let alice_row = decode_events::<PositionChanged>(&first).into_iter().find(|p| p.user == ALICE);
    assert_eq!(alice_row.unwrap().margin, i64::MAX, "the cap");
    let half = position(&mut ctx, ALICE);
    assert_eq!((half.amount, half.margin), (-5, i64::MAX / 2), "trunc0(i64::MAX · 5 / 10)");
    assert!(half.liq_quarantined);

    reduce_only(&mut ctx, Side::Buy, 5).expect("the owner closes out");
    let second = JournalTr::take_logs(ctx.journal_mut());
    assert!(decode_events::<FundingSettled>(&second).is_empty());
    let after = position(&mut ctx, ALICE);
    assert_eq!((after.amount, after.margin), (0, 0));
    assert!(!after.liq_quarantined);
    let w = storage::load_account(&mut ctx, ALICE).unwrap().perp_wallet_balance;
    let fees: i128 = decode_events::<Trade>(&first)
        .iter()
        .chain(decode_events::<Trade>(&second).iter())
        .map(|t| i128::from(t.takerFee))
        .sum();
    assert_eq!(w, w0 + i128::from(i64::MAX) + 1 - fees, "W0 + M, less the taker fees");
    assert_eq!(storage::load_insurance_fund(&mut ctx).unwrap(), if0);
}

/// **An order whose fills INCREASE or FLIP the position keeps the pre-write refusal (Q2).** ALICE,
/// not quarantined, short 10 on a silo of `i64::MAX − 1`, owed `+2`: `M = i64::MAX + 1`.
///
/// * selling 5 more into KEEPER's bid at $100 (an increase) and buying 15 from MAKER's ask at $101
///   (a flip through 0 to a long of 5) both leave a silo open that must hold the landing: refused
///   before any write, nothing logged;
/// * buying 5 (a reduce) settles at the cap and goes through.
#[test]
fn an_increase_or_a_flip_keeps_the_pre_write_refusal() {
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    seed_alice(&mut ctx, -QTY, i64::MAX - 1);
    const ASK: u64 = ENTRY_PRICE + 100;
    place_maker_order(&mut ctx, Side::Sell as u8, ASK, 15);
    // Cash for the opening legs, so only the funding landing can refuse them; KEEPER takes the
    // increase.
    for who in [ALICE, KEEPER] {
        let mut a = storage::load_account(&mut ctx, who).unwrap();
        a.perp_wallet_balance = i128::from(MAKER_WALLET);
        storage::save_account(&mut ctx, who, a, AccountUpdateReason::Adjustment).unwrap();
    }
    place_order(&mut ctx, KEEPER, Side::Buy as u8, ENTRY_PRICE, 5);
    set_funding_index(&mut ctx, 20);
    let _ = JournalTr::take_logs(ctx.journal_mut());

    for (side, price, qty, what) in [
        (Side::Sell, ENTRY_PRICE, 5, "an increase"),
        (Side::Buy, ASK, 15, "a flip"),
    ] {
        let before = untouched(&mut ctx);
        let err = ioc(&mut ctx, side, price, qty, 0).unwrap_err();
        assert!(err.is_overflow(), "{what}: {err}");
        assert_eq!(err.to_string(), OVERFLOW, "{what}");
        assert_eq!(untouched(&mut ctx), before, "{what}: the refused order wrote");
        assert!(JournalTr::take_logs(ctx.journal_mut()).is_empty(), "{what}");
    }

    ioc(&mut ctx, Side::Buy, ASK, 5, 0).expect("a reduce lands at the cap");
    let after = position(&mut ctx, ALICE);
    assert_eq!((after.amount, after.margin), (-5, i64::MAX / 2));
}

/// **The exit holds through self-trade prevention.** ALICE's close first crosses her OWN resting
/// order, which STP (`EXPIRE_MAKER`) cancels: she joins the match as a MAKER whose silo cannot land
/// — passed over, her funding UNSETTLED — and her taker settle then runs in `get_or_load`'s
/// already-registered branch, which must pick the same floor/cap mode as a fresh join. Both the
/// floor (a long owing `1e19`) and the cap (a short owed `+2` on `i64::MAX − 1`).
#[test]
fn the_exit_holds_through_her_own_resting_order() {
    for (amount, margin, index, side) in [
        (QTY, MARGIN, 100_000_000_000_000_000_000i128, Side::Sell),
        (-QTY, i64::MAX - 1, 20, Side::Buy),
    ] {
        let mut ctx = make_ctx();
        setup_market(&mut ctx);
        seed_alice(&mut ctx, amount, margin);
        let own_side = if side == Side::Buy { Side::Sell } else { Side::Buy };
        // Hers first, so the walk reaches it before MAKER's at the same price.
        super::try_place_order(&mut ctx, ALICE, own_side as u8, ENTRY_PRICE, 1).expect("rests");
        place_maker_order(&mut ctx, own_side as u8, ENTRY_PRICE, QTY as u64);
        storage::quarantine_position(&mut ctx, ALICE, MARKET_ID).unwrap();
        set_funding_index(&mut ctx, index);
        let market = storage::load_market(&mut ctx, MARKET_ID).unwrap().unwrap();
        let alice = position(&mut ctx, ALICE);
        let pf = crate::risk::funding::pending_funding_payment(index, &alice, &market).unwrap();
        let _ = JournalTr::take_logs(ctx.journal_mut());

        reduce_only(&mut ctx, side, QTY as u64).expect("the owner closes out");
        let logs = JournalTr::take_logs(ctx.journal_mut());
        let own: Vec<u8> = decode_events::<crate::interface::IPerpDex::OrderCancelled>(&logs)
            .iter()
            .filter(|c| c.user == ALICE)
            .map(|c| c.reason)
            .collect();
        assert_eq!(own.len(), 1, "amount {amount}: her own order, cancelled by STP");
        let settled = decode_events::<FundingSettled>(&logs);
        assert_eq!((settled.len(), settled[0].amount), (1, pf), "amount {amount}");
        let trades: Vec<(Address, u64)> =
            decode_events::<Trade>(&logs).iter().map(|t| (t.taker, t.quantity)).collect();
        assert_eq!(trades, [(ALICE, QTY as u64)], "amount {amount}");
        let after = position(&mut ctx, ALICE);
        assert_eq!((after.amount, after.margin), (0, 0), "amount {amount}");
        assert!(!after.liq_quarantined, "amount {amount}");
    }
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

/// **…and so does `addPositionMargin` (amendment Q2).** ALICE long 10 @ $100 on a silo of
/// `SILO_FLOOR + 5`, owing 15 at index 150: `M = SILO_FLOOR − 10`, below the floor.
///
/// * `add(9)` would leave exactly `i64::MIN`, below the floor: refused before any write, with the
///   funding landing's text (H6 — the final silo is held to the floor too).
/// * `add(10)` leaves exactly `SILO_FLOOR`: accepted. Its funding group is `FundingSettled(−15)`
///   and the header (`wb` carrying `M` exactly) WITHOUT a position row — its `int64` margin cannot
///   carry `M` — and the call's own group, right after, carries the final row; the wallet pays the
///   10.
#[test]
fn add_position_margin_works_when_the_final_silo_fits() {
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    seed_alice(&mut ctx, QTY, SILO_FLOOR + 5);
    set_funding_index(&mut ctx, 150);
    let market = storage::load_market(&mut ctx, MARKET_ID).unwrap().unwrap();
    let alice = position(&mut ctx, ALICE);
    assert_eq!(crate::risk::funding::pending_funding_payment(150, &alice, &market).unwrap(), -15);
    let account = storage::load_account(&mut ctx, ALICE).unwrap();
    let (w0, sigma0) = (account.perp_wallet_balance, account.total_position_margin);
    let _ = JournalTr::take_logs(ctx.journal_mut());
    let add = |ctx: &mut TestCtx, amount: u64| {
        run_add_position_margin(
            &addPositionMarginCall { marketId: MARKET_ID, amount }.abi_encode(),
            ALICE,
            ctx,
        )
    };

    let before = untouched(&mut ctx);
    let err = add(&mut ctx, 9).unwrap_err();
    assert!(err.is_overflow(), "{err}");
    assert_eq!(err.to_string(), OVERFLOW);
    assert_eq!(untouched(&mut ctx), before, "the refused add wrote");
    assert!(JournalTr::take_logs(ctx.journal_mut()).is_empty());

    add(&mut ctx, 10).expect("the final silo is SILO_FLOOR");
    let logs = JournalTr::take_logs(ctx.journal_mut());
    let rows = super::funding_liquidation_rows(&logs);
    assert_eq!(
        rows,
        ["FundingSettled", "AccountBalanceChanged", "AccountBalanceChanged", "PositionChanged"],
        "the funding group has no row; the add's group carries the final one"
    );
    assert_eq!(decode_events::<FundingSettled>(&logs)[0].amount, -15);
    let headers = decode_events::<AccountBalanceChanged>(&logs);
    let m = i128::from(SILO_FLOOR) - 10;
    assert_eq!(
        (headers[0].totalCrossWalletBalance, headers[0].totalWalletBalance),
        (w0, w0 + sigma0 - i128::from(SILO_FLOOR + 5) + m),
        "the funding header: the wallet unmoved, the silo at M"
    );
    let adjusted = decode_events::<PositionMarginAdjusted>(&logs);
    assert_eq!((adjusted[0].delta, adjusted[0].margin), (10, SILO_FLOOR));
    let after = position(&mut ctx, ALICE);
    assert_eq!((after.margin, after.last_funding_index), (SILO_FLOOR, 150));
    assert_eq!(storage::load_account(&mut ctx, ALICE).unwrap().perp_wallet_balance, w0 - 10);
    assert_eq!(storage::load_insurance_fund(&mut ctx).unwrap(), before.2, "no fund leg");

    add(&mut ctx, 1_000_000).expect("an ordinary add");
    assert_eq!(position(&mut ctx, ALICE).margin, SILO_FLOOR + 1_000_000);
}

/// Fault sweep (`fault-inject`) of the H2 taker reduce in both modes — a user transaction, so every
/// hooked write faulted must revert the WHOLE call exactly (`Reject`) or discard it (`Fatal`). The
/// vehicles: ALICE's quarantined long of 10 past the floor reducing by 5 (the floor's
/// `ApplyFundingFloored` replay at the flush: `FundingSettled`, the fund's rows, the group, then
/// the close's bad debt), and her quarantined short owed past the cap closing all 10 (the spill on
/// the working copy).
#[cfg(feature = "fault-inject")]
#[test]
fn fault_sweep_a_taker_reduce_at_the_silo_floor_and_cap() {
    use crate::tests::fault_sweep::{maybe_sweep, Sweeping};
    let _lock = crate::trading::tests::lock_tripwire_counter();
    for (amount, margin, index, maker_side, side, qty) in [
        (QTY, MARGIN, 100_000_000_000_000_000_000i128, Side::Buy, Side::Sell, 5u64),
        (-QTY, i64::MAX - 1, 20, Side::Sell, Side::Buy, QTY as u64),
    ] {
        let mut ctx = make_ctx();
        setup_market(&mut ctx);
        seed_alice(&mut ctx, amount, margin);
        storage::quarantine_position(&mut ctx, ALICE, MARKET_ID).unwrap();
        place_maker_order(&mut ctx, maker_side as u8, ENTRY_PRICE, QTY as u64);
        set_funding_index(&mut ctx, index);
        let _ = JournalTr::take_logs(ctx.journal_mut());
        let input = placeOrderCall {
            marketId: MARKET_ID,
            side: side as u8,
            price: ENTRY_PRICE,
            quantity: qty,
            orderType: 0,
            tif: 1,
            clientOrderId: FixedBytes::default(),
            flags: 1,
        }
        .abi_encode();
        let sweeping = Sweeping::start(1);
        maybe_sweep(&ctx, ALICE, &input, 30_000_000);
        let s = sweeping.finish();
        println!("fault sweep H2 taker reduce, amount {amount}: {s:?}");
        assert!(s.trips > 0 && s.rejects > 0 && s.fatals > 0, "amount {amount}: {s:?}");
    }
}
