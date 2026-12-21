//! T2, decision 3 at match level: a maker-side arithmetic fault cancels only that maker, and a
//! maker the walk refuses leaves NOTHING of the fill behind — not on a user's order, not on a
//! liquidation's book leg.
//!
//! Two vehicles, each one a state T2 changes (challenge H9):
//! * **S4** — a maker SHORT of exactly `i64::MIN` (the position bound limits the value, not
//!   `|amount|`) whose resting buy is reached by a taker and by a liquidation's book leg. Splitting
//!   that fill negated the amount, which panics under overflow-checks (a debug build, or any
//!   validator profile with them on) — a panic no `trial!` can turn into a refusal, so the user's
//!   order died with it and the oracle tick's sweep did too.
//! * **The ordering pin** — a maker refused at the LAST fallible step of the decision (the signed
//!   fee `Trade.makerFee` reports, S2), which used to run after the working copy had adopted the
//!   fill. After the `RejectedInsolvent` the flush must show the maker's position and wallet
//!   exactly as they were: the refusal adopted nothing.

use super::*;
use crate::interface::IPerpDex::{Liquidation, OrderCancelled, Trade};
use crate::types::{CancelReason, TimeInForce};

/// One base unit at `base_decimals = 18`.
const ONE: u64 = 1_000_000_000_000_000_000;
/// The S4 market's `maxPrice` and mark: $1,000,000 at `price_decimals = 0`.
const S4_PRICE: u64 = 1_000_000;

fn market(ctx: &mut TestCtx, base_decimals: u32, max_quantity: u64, mark: u64) {
    storage::save_admin(ctx, ADMIN).unwrap();
    // Oracle-only price pushes (v44 V2b): the admin is this fixture's oracle too.
    storage::save_oracle(ctx, ADMIN).unwrap();
    crate::tests::save_live_market(
        ctx,
        &Market {
            market_id: MARKET_ID,
            base_decimals,
            price_decimals: 0,
            tick_size: 1,
            step_size: 1,
            min_quantity: 1,
            max_quantity,
            max_price: S4_PRICE,
            price_update_interval: 15,
            status: 0,
            funding_interval: 0,
            interest_rate: 0,
            liquidation_fee_rate_bps: 0,
            price_band_bps: 0,
            mark_price: 0,
            tiers: MarginTiers::default(),
            basis_mode: 0,
            deferred_work: 0,
            cumulative_funding_index: 0,
            maker_fee_ppm: 0,
            taker_fee_ppm: 0,
            min_notional: 0,
            mark_ts: 0,
        },
    )
    .unwrap();
    storage::save_mark_price(ctx, MARKET_ID, mark).unwrap();
}

fn place(
    ctx: &mut TestCtx,
    user: Address,
    side: Side,
    price: u64,
    qty: u64,
    tif: TimeInForce,
) -> Result<Bytes, PerpError> {
    run_place_order(
        &placeOrderCall {
            marketId: MARKET_ID,
            side: side as u8,
            price,
            quantity: qty,
            orderType: 0,
            tif: tif as u8,
            clientOrderId: FixedBytes::default(),
            flags: 0,
        }
        .abi_encode(),
        user,
        ctx,
    )
}

/// The maker state a refusal must leave alone: the position's money and size fields, and the
/// perp wallet.
fn money(ctx: &mut TestCtx, user: Address) -> (i64, i64, i64, i128, i128) {
    let p = position(ctx, user);
    let w = storage::load_account(ctx, user).unwrap().perp_wallet_balance;
    (p.amount, p.v_quote_balance, p.margin, p.cumulative_realized_pnl, w)
}

/// **S4: a maker short of exactly `i64::MIN` is filled, by a taker and by a liquidation's book
/// leg.** The market (`bd 18`, `pd 0`, `maxPrice` $1M) admits the position: `|i64::MIN|` units are
/// 9.22 base units, worth `9.2e12` quote units at `maxPrice`. MAKER rests a buy of one base unit at
/// $1M; a taker's sell (ALICE) or the book leg of KEEPER's liquidation (an isolated long of one unit
/// below maintenance) reaches it.
///
/// `split_position_fill` used to compute `(-position_amount) as u64`: a debug build panicked there
/// ("attempt to negate with overflow"), taking ALICE's order — and the oracle tick's whole sweep —
/// down with it. Now the fill closes one unit of MAKER's short like any other.
#[test]
fn s4_a_maker_short_of_i64_min_is_filled_by_a_taker_and_by_a_liquidation() {
    for liquidation in [false, true] {
        let mut ctx = make_ctx();
        market(&mut ctx, 18, i64::MAX as u64, S4_PRICE);
        // MAKER: short `i64::MIN` @ $1M (vQuote = calc_value($1M, 2^63) floored), 4e12 of margin
        // against a maintenance requirement of 9.2e12 / 6.
        let vq = calc_value(S4_PRICE, 1 << 63, 18, 0).unwrap() as i64;
        assert_eq!(vq, 9_223_372_036_854);
        seed_position_account(&mut ctx, MAKER, i64::MIN, vq, 4_000_000_000_000, 3, 10_000_000_000_000);
        place(&mut ctx, MAKER, Side::Buy, S4_PRICE, ONE, TimeInForce::Gtc).unwrap();
        let _ = JournalTr::take_logs(ctx.journal_mut());

        let taker = if liquidation {
            // KEEPER: long one unit @ $1M with 1e11 of margin — below the 1e12 / 6 it needs.
            seed_position_account(&mut ctx, KEEPER, ONE as i64, -1_000_000_000_000, 100_000_000_000, 3, 0);
            advance_block_to(&mut ctx, 31);
            run_update_index_price(
                &updateIndexPriceCall { marketId: MARKET_ID, indexPrice: S4_PRICE, timestamp: 31 }
                    .abi_encode(),
                ADMIN,
                &mut ctx,
            )
            .expect("the sweep must not fail on the maker its liquidation's book leg reaches");
            KEEPER
        } else {
            seed_position_account(&mut ctx, ALICE, 0, 0, 0, 3, 10_000_000_000_000);
            place(&mut ctx, ALICE, Side::Sell, S4_PRICE, ONE, TimeInForce::Ioc)
                .expect("a taker reaching the i64::MIN maker must not revert");
            ALICE
        };
        let logs = JournalTr::take_logs(ctx.journal_mut());
        let trades: Vec<(Address, Address, u64, u64)> = decode_events::<Trade>(&logs)
            .iter()
            .map(|t| (t.taker, t.maker, t.price, t.quantity))
            .collect();
        assert_eq!(trades, [(taker, MAKER, S4_PRICE, ONE)], "liquidation {liquidation}");
        assert!(decode_events::<OrderCancelled>(&logs).is_empty(), "liquidation {liquidation}");
        assert_eq!(position(&mut ctx, MAKER).amount, i64::MIN + ONE as i64);
        if liquidation {
            let liq: Vec<(Address, i64)> =
                decode_events::<Liquidation>(&logs).iter().map(|l| (l.user, l.amount)).collect();
            assert_eq!(liq, [(KEEPER, ONE as i64)]);
            assert_eq!(position(&mut ctx, KEEPER).amount, 0);
        } else {
            assert_eq!(position(&mut ctx, ALICE).amount, -(ONE as i64));
        }
    }
}

/// **The ordering pin: after `RejectedInsolvent` the maker's position and wallet are unchanged at
/// the flush.** MAKER is short 1,000,000 @ $1M (`bd 0`, `pd 0`: `1e18` of notional) and rests the
/// buy that closes it; its entry's frozen maker-fee rate is then planted at 1000% (past
/// `MAX_FEE_PPM`, the deterministic vehicle): the close's charge is `1e19`, which the `int64`
/// `Trade.makerFee` cannot carry. ALICE's sell reaches it.
///
/// Everything else of the fill is valid — the close leg, the fee off the wallet, the entry reduce —
/// and all of it was computed on the trial copies, so the refusal at the signed fee, the LAST
/// fallible step, must leave MAKER exactly as it was: cancelled `MakerInsolvent`, no `Trade`, no
/// money moved. It used to be signed after the core had adopted the fill, and its `Err` failed the
/// whole match: ALICE's order reverted.
#[test]
fn a_maker_refused_at_its_last_fallible_step_leaves_position_and_wallet_unchanged() {
    let mut ctx = make_ctx();
    market(&mut ctx, 0, 1_000_000_000, S4_PRICE);
    let qty = 1_000_000u64;
    let notional = calc_value(S4_PRICE, qty, 0, 0).unwrap();
    assert_eq!(notional, 1_000_000_000_000_000_000);
    seed_position_account(
        &mut ctx,
        MAKER,
        -(qty as i64),
        notional as i64,
        400_000_000_000_000_000,
        3,
        1_000_000_000_000,
    );
    place(&mut ctx, MAKER, Side::Buy, S4_PRICE, qty, TimeInForce::Gtc).unwrap();
    let mut buys = storage::load_buy_orders(&mut ctx, MAKER, MARKET_ID).unwrap();
    assert_eq!(buys.len(), 1);
    buys[0].maker_fee_ppm = 10_000_000;
    storage::save_buy_orders(&mut ctx, MAKER, MARKET_ID, &buys).unwrap();
    seed_position_account(&mut ctx, ALICE, 0, 0, 0, 3, 2_000_000_000_000_000_000);
    let before = money(&mut ctx, MAKER);
    let _ = JournalTr::take_logs(ctx.journal_mut());

    place(&mut ctx, ALICE, Side::Sell, S4_PRICE, qty, TimeInForce::Ioc)
        .expect("a maker the walk refuses never fails the taker's order");
    let logs = JournalTr::take_logs(ctx.journal_mut());
    assert!(decode_events::<Trade>(&logs).is_empty());
    let cancels: Vec<(Address, u8)> =
        decode_events::<OrderCancelled>(&logs).iter().map(|c| (c.user, c.reason)).collect();
    assert_eq!(cancels, [(MAKER, CancelReason::MakerInsolvent as u8)]);
    assert_eq!(money(&mut ctx, MAKER), before, "the refusal adopted nothing");
    assert_eq!(storage::book_order_count(&mut ctx, MAKER, MARKET_ID).unwrap(), 0);
    let p = position(&mut ctx, MAKER);
    assert_eq!((p.total_buy_qty, p.total_buy_notional), (0, 0), "the cancel released the entry");
    assert_eq!(position(&mut ctx, ALICE).amount, 0, "ALICE's IOC found no other liquidity");
}

/// **H11a: the flush's side-aggregate resync fails as an `[INVARIANT]`, never as an arithmetic
/// refusal.** It runs after earlier users' saves, and on consistent state it cannot overflow: each
/// list is a subset of one whose sums fit `u64` when its orders rested. The vehicle is a corrupt
/// one — a sell entry planted with a frozen basis of `u64::MAX` beside MAKER's real buy. The walk
/// fills the buy without reading the sell list; the flush's resync of it then fails, and the
/// error names the corruption for what it is (it used to read "arithmetic overflow (math:
/// value)").
#[test]
fn the_flush_resync_of_a_corrupt_list_is_an_invariant() {
    let mut ctx = make_ctx();
    market(&mut ctx, 0, 1_000_000_000, S4_PRICE);
    seed_position_account(&mut ctx, MAKER, 0, 0, 0, 3, 1_000_000_000_000_000);
    seed_position_account(&mut ctx, ALICE, 0, 0, 0, 3, 1_000_000_000_000_000);
    place(&mut ctx, MAKER, Side::Buy, S4_PRICE, 10, TimeInForce::Gtc).unwrap();
    let mut planted = storage::load_buy_orders(&mut ctx, MAKER, MARKET_ID).unwrap()[0];
    planted.order_id = [0xee; 32];
    planted.assuming_price = u64::MAX;
    planted.amount = 1_000_000_000;
    storage::save_sell_orders(&mut ctx, MAKER, MARKET_ID, &[planted].into()).unwrap();

    let err = place(&mut ctx, ALICE, Side::Sell, S4_PRICE, 10, TimeInForce::Ioc).unwrap_err();
    let PerpError::Reject(msg) = &err else { panic!("{err:?}") };
    assert!(msg.starts_with("[INVARIANT] match flush: side aggregate resync for "), "{msg}");
    assert!(!err.is_overflow(), "{msg}");
}

/// **T2 (decision 3, H8): a cancel of a CORRUPT resting entry is an `[INVARIANT]`, on the user's
/// cancel and in-match.** The vehicle: MAKER (long 5) rests a buy of 10, its entry then planted
/// with a frozen basis that cannot be valued (`assuming_price` `u64::MAX` on `1e9`) — a corrupt
/// list (the side aggregate, which holds every entry's term, could not have taken it).
///
/// * `cancelOrder`: the entry's term is the one the cancel subtracts, so it fails as an
///   `[INVARIANT]` — never "arithmetic overflow (math: value)", the item's own refusal.
/// * A taker reaching the order while MAKER is QUARANTINED (T4 A1: a non-reduce-only maker fill is
///   refused): the walk refuses the fill and cancels the order in-match, and that release fails the
///   whole match as the same `[INVARIANT]` — nothing of it is flushed — instead of an overflow
///   reject the taker would take as its own.
#[test]
fn a_cancel_of_a_corrupt_entry_is_an_invariant() {
    const CANCEL: &str = "[INVARIANT] cancel: a resting entry's margin notional does not fit u64 \
                          (its side aggregate holds it)";
    for in_match in [false, true] {
        let mut ctx = make_ctx();
        market(&mut ctx, 0, 1_000_000_000, S4_PRICE);
        // MAKER: an ISOLATED long of 5 @ $1M (so the position can be quarantined), well margined.
        let vq = -(calc_value(S4_PRICE, 5, 0, 0).unwrap() as i64);
        seed_position_account(&mut ctx, MAKER, 5, vq, -vq, 3, 1_000_000_000_000_000);
        seed_position_account(&mut ctx, ALICE, 0, 0, 0, 3, 1_000_000_000_000_000);
        let out = place(&mut ctx, MAKER, Side::Buy, S4_PRICE, 10, TimeInForce::Gtc).unwrap();
        let id = placeOrderCall::abi_decode_returns(&out).unwrap().0;
        let mut list = storage::load_buy_orders(&mut ctx, MAKER, MARKET_ID).unwrap();
        list[0].assuming_price = u64::MAX;
        list[0].amount = 1_000_000_000;
        storage::save_buy_orders(&mut ctx, MAKER, MARKET_ID, &list).unwrap();
        let err = if in_match {
            storage::quarantine_position(&mut ctx, MAKER, MARKET_ID).unwrap();
            let _ = JournalTr::take_logs(ctx.journal_mut());
            let w0 = ctx.perp_write_count();
            let err =
                place(&mut ctx, ALICE, Side::Sell, S4_PRICE, 10, TimeInForce::Ioc).unwrap_err();
            assert_eq!(ctx.perp_write_count(), w0, "nothing of the match was flushed");
            err
        } else {
            let cancel = crate::interface::IPerpDex::cancelOrderCall {
                orderId: id.into(),
                marketId: MARKET_ID,
            };
            crate::trading::run_cancel_order(
                &cancel.abi_encode(),
                MAKER,
                &mut ctx,
            )
            .unwrap_err()
        };
        let PerpError::Reject(msg) = &err else { panic!("{err:?}") };
        assert_eq!(msg, CANCEL, "in_match {in_match}");
        assert!(!err.is_overflow(), "in_match {in_match}");
    }
}
