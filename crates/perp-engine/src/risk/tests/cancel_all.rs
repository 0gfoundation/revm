//! v44 V5a — the user cancel-all (`docs/perpdex-v44-spec.md` §2.7 Q33–Q39, §5.7, §6.7, §7.2 V5a;
//! owner decision 2026-12-13 「5.都做吧」).
//!
//! `cancelAllOrders(marketId)` cancels the caller's book orders on both sides AND every untriggered
//! conditional it holds in the market — fixed stop / take-profit, closePosition, pending, active and
//! re-armed trailing stops — with reason 0 (User), and returns the two counts. Its signed twin
//! `cancelAllOrdersSigned` (prefix `perpdex_v1_mass_cancel`, 75 bytes) is the API-key path. Both
//! run the generalised `risk::cancel_all_orders_for_market` (Q38), which writes only what changes,
//! so a call with nothing to cancel writes nothing at all.
//!
//! Every call here goes through the full shell, so the write-then-revert tripwire watches it.

use super::*;
use crate::interface::IPerpDex::{
    asSubAccountCall, cancelAllOrdersCall, cancelAllOrdersSignedCall, createSubAccountCall,
    getOpenAlgoOrdersCall, getOpenOrdersCall, internalTransferCall, placeAlgoOrderCall,
    setGlobalStatusCall, setGuardianAddressCall, setMarketStatusCall, setWithdrawalsPausedCall,
    AccountBalanceChanged, AlgoOrderCancelled, OrderCancelled, Trade,
};
use crate::account::signing::{put, write_signed_header};
use crate::host::InMemoryHost;
use crate::storage::keys::{user_buy_orders_key, user_sell_orders_key};
use crate::types::{AlgoOrderType, ApiKey};
use ed25519_dalek::{Signer, SigningKey};

/// One contract at $100, in quote units (base 0 / price 2 decimals).
pub(super) const UNIT: i64 = 100_000_000;
pub(super) const BIG: i64 = 1_000_000_000_000_000;
pub(super) const GAS: u64 = 30_000_000;
/// The widest valid band (±50%), so no order here is ever out of band.
pub(super) const WIDE_BAND_BPS: u32 = 5_000;
/// Where MAKER's single-lot bids rest, and the mark the firing tick publishes.
pub(super) const BID: u64 = 9_500;
pub(super) const RO: u8 = 1;
pub(super) const CP: u8 = 2;
pub(super) const BUY: u8 = 0;
pub(super) const SELL: u8 = 1;

const E_UNKNOWN: &str = "cancelAllOrders: unknown market";
const E_SIGNED_UNKNOWN: &str = "cancelAllOrdersSigned: unknown market";

// ── helpers (shared with `market_cancel`, v44 V5b) ───────────────────────────────────────────

pub(super) fn reason(out: &crate::PerpOutput) -> String {
    use alloy_sol_types::SolError as _;
    alloy_sol_types::Revert::abi_decode(&out.bytes)
        .map(|r| r.reason)
        .unwrap_or_else(|_| format!("<not an Error(string)>: {:?}", out.bytes))
}

pub(super) fn take(ctx: &mut TestCtx) -> Vec<primitives::Log> {
    JournalTr::take_logs(ctx.journal_mut())
}

pub(super) fn writes(ctx: &mut TestCtx) -> u64 {
    JournalTr::perp_write_count(ctx.journal_mut())
}

/// A shell call by `caller`; its output and exactly its logs.
pub(super) fn call(ctx: &mut TestCtx, caller: Address, input: &[u8]) -> (crate::PerpOutput, Vec<primitives::Log>) {
    let _ = take(ctx);
    let out = run_perp_dex_call(input, GAS, caller, U256::ZERO, false, ctx)
        .expect("a call must succeed or revert cleanly, not hard-fail");
    (out, take(ctx))
}

/// A shell call that must succeed; its return data and logs.
pub(super) fn ok(ctx: &mut TestCtx, caller: Address, input: &[u8]) -> (Bytes, Vec<primitives::Log>) {
    let (out, logs) = call(ctx, caller, input);
    assert!(!out.reverted, "unexpected revert: {}", reason(&out));
    (out.bytes, logs)
}

/// `cancelAllOrders(marketId)` by `caller`: the two counts and the logs.
fn cancel_all(ctx: &mut TestCtx, caller: Address, market_id: u64) -> ((u32, u32), Vec<primitives::Log>) {
    let (ret, logs) = ok(ctx, caller, &cancelAllOrdersCall { marketId: market_id }.abi_encode());
    let r = cancelAllOrdersCall::abi_decode_returns(&ret).unwrap();
    ((r.cancelledOrders, r.cancelledAlgoOrders), logs)
}

pub(super) fn fund(ctx: &mut TestCtx, user: Address) {
    JournalTr::load_account(ctx.journal_mut(), user).unwrap();
    storage::save_account(
        ctx,
        user,
        UserAccount { perp_wallet_balance: i128::from(BIG), ..UserAccount::default() },
        AccountUpdateReason::Adjustment,
    )
    .unwrap();
}

/// A GTC limit order of `user` through the shell; its id.
pub(super) fn rest(ctx: &mut TestCtx, user: Address, side: u8, price: u64, qty: u64) -> [u8; 32] {
    let input = placeOrderCall {
        marketId: MARKET_ID,
        side,
        price,
        quantity: qty,
        orderType: 0,
        tif: 0,
        clientOrderId: FixedBytes::default(),
        flags: 0,
    }
    .abi_encode();
    let (ret, _) = ok(ctx, user, &input);
    ret[..32].try_into().unwrap()
}

/// An IOC limit order of `user`; the maker order ids its `Trade`s filled, in order.
pub(super) fn take_book(ctx: &mut TestCtx, user: Address, side: u8, price: u64, qty: u64) -> Vec<[u8; 32]> {
    let input = placeOrderCall {
        marketId: MARKET_ID,
        side,
        price,
        quantity: qty,
        orderType: 0,
        tif: 1,
        clientOrderId: FixedBytes::default(),
        flags: 0,
    }
    .abi_encode();
    let (_, logs) = ok(ctx, user, &input);
    decode_events::<Trade>(&logs).into_iter().map(|t| t.makerOrderId.0).collect()
}

/// A reduce-only (or closePosition) conditional of `user` through the shell; its id.
#[allow(clippy::too_many_arguments)]
pub(super) fn arm(
    ctx: &mut TestCtx,
    user: Address,
    kind: AlgoOrderType,
    side: u8,
    trigger: u64,
    price: u64,
    qty: u64,
    flags: u8,
) -> [u8; 32] {
    let input = placeAlgoOrderCall {
        algoType: 0,
        marketId: MARKET_ID,
        side,
        orderType: kind as u8,
        triggerPrice: trigger,
        price,
        quantity: qty,
        tif: 0,
        workingType: 0,
        clientAlgoId: FixedBytes::default(),
        flags,
    }
    .abi_encode();
    let (ret, _) = ok(ctx, user, &input);
    ret[..32].try_into().unwrap()
}

/// The oracle tick at `index`, `ts` (ADMIN is this fixture's oracle).
pub(super) fn tick(ctx: &mut TestCtx, index: u64, ts: u64) -> Vec<primitives::Log> {
    advance_block_to(ctx, ts);
    let input =
        updateIndexPriceCall { marketId: MARKET_ID, indexPrice: index, timestamp: ts }.abi_encode();
    ok(ctx, ADMIN, &input).1
}

pub(super) fn open_orders(ctx: &mut TestCtx, user: Address) -> Vec<[u8; 32]> {
    let ret = crate::trading::run_get_open_orders(
        &getOpenOrdersCall { user, marketId: MARKET_ID }.abi_encode(),
        ctx,
    )
    .unwrap();
    getOpenOrdersCall::abi_decode_returns(&ret).unwrap().orderIds.into_iter().map(|b| b.0).collect()
}

pub(super) fn open_algo_orders(ctx: &mut TestCtx, user: Address) -> Vec<[u8; 32]> {
    let ret = crate::trading::algo::run_get_open_algo_orders(
        &getOpenAlgoOrdersCall { user, marketId: MARKET_ID }.abi_encode(),
        ctx,
    )
    .unwrap();
    getOpenAlgoOrdersCall::abi_decode_returns(&ret).unwrap().into_iter().map(|b| b.0).collect()
}

/// `(OrderCancelled ids, AlgoOrderCancelled ids)` of `logs`, in order, each checked to be `user`'s
/// with `reason`.
fn cancels(logs: &[primitives::Log], user: Address, reason: CancelReason) -> (Vec<[u8; 32]>, Vec<[u8; 32]>) {
    let book = decode_events::<OrderCancelled>(logs)
        .into_iter()
        .map(|e| {
            assert_eq!((e.user, e.marketId, e.reason), (user, MARKET_ID, reason as u8));
            e.orderId.0
        })
        .collect();
    let algo = decode_events::<AlgoOrderCancelled>(logs)
        .into_iter()
        .map(|e| {
            assert_eq!((e.user, e.marketId, e.reason), (user, MARKET_ID, reason as u8));
            e.algoId.0
        })
        .collect();
    (book, algo)
}

pub(super) fn aggregates(ctx: &mut TestCtx, user: Address) -> (u64, u64, u64, u64) {
    let p = position(ctx, user);
    (p.total_buy_qty, p.total_buy_notional, p.total_sell_qty, p.total_sell_notional)
}

/// `setup_market` at the widest band, ADMIN as the oracle; MAKER, KEEPER and WHALE funded with a
/// large perp wallet; ALICE a 1x long of `alice_long` at $100 with the same wallet.
pub(super) fn fixture(alice_long: i64) -> TestCtx {
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    let mut m = storage::load_market(&mut ctx, MARKET_ID).unwrap().unwrap();
    m.price_band_bps = WIDE_BAND_BPS;
    storage::save_market(&mut ctx, &m).unwrap();
    for u in [MAKER, KEEPER, WHALE] {
        fund(&mut ctx, u);
    }
    seed_position_account(&mut ctx, ALICE, alice_long, -alice_long * UNIT, alice_long * UNIT, 1, BIG);
    let _ = take(&mut ctx);
    ctx
}

// ── §7.2 V5a item 1: the mixed book and every algo kind ──────────────────────────────────────

/// **Only the caller's orders go — every kind of them — and the book stays exact around them.**
///
/// ALICE (1x long 100 at $100) first gets a RE-ARMED trailing stop the real way: a trailing sell of
/// 100 (callback 1%) fires at the $95 tick against 70 single-lot MAKER bids, the 64-touch cap stops
/// it after 64 fills, and it is re-armed as a fixed stop of 36 at 9_900. Then, at the $95 mark, she
/// rests two bids (9_400 for 2, between MAKER's and KEEPER's bids at that level, and 9_300 alone) and
/// two asks (9_800 for 3 behind KEEPER's ask, and 9_900 alone), and arms a STOP_MARKET, a
/// TAKE_PROFIT limit, a closePosition stop, a pending and an active trailing stop. KEEPER (short 50)
/// holds a bid, an ask and three conditionals of his own.
///
/// `cancelAllOrders` returns `(4, 6)`, emits exactly 4 `OrderCancelled` (buys DESC, then sells ASC)
/// and 6 `AlgoOrderCancelled` (her list's stored order), all reason 0, and nothing else — no
/// `AccountBalanceChanged`. Her open-order views are empty, her aggregates zero and her available
/// balance exactly what it was before she rested; the levels count only the others' orders, the
/// emptied prices are gone, the bests are the others', every conditional index and the trailing
/// structure hold only KEEPER's — and the book still matches: a taker sweeping the bids fills
/// MAKER's and KEEPER's orders in FIFO order, and one lifting 9_800 fills KEEPER's ask.
#[test]
fn only_the_callers_orders_of_every_kind_are_cancelled_and_the_book_stays_exact() {
    let mut ctx = fixture(100);
    // The re-armed trailing stop.
    for _ in 0..70 {
        rest(&mut ctx, MAKER, BUY, BID, 1);
    }
    let rearmed = arm(&mut ctx, ALICE, AlgoOrderType::TrailingStopMarket, SELL, 0, 100, 100, RO);
    let logs = tick(&mut ctx, BID, 31);
    assert_eq!(decode_events::<Trade>(&logs).len(), 64, "the touch cap stopped the fire");
    let r = storage::load_order(&mut ctx, &rearmed).unwrap().expect("re-armed");
    assert_eq!((r.quantity, r.trigger_price, r.trigger_up, r.trail_bps), (36, 9_900, false, 100));
    assert!(crate::trading::algo::trailing::load_link(&mut ctx, &rearmed).unwrap().is_none());
    assert_eq!(position(&mut ctx, ALICE).amount, 36);
    assert_eq!(storage::load_mark_price(&mut ctx, MARKET_ID).unwrap(), BID);

    // KEEPER: short 50, two book orders and three conditionals.
    seed_position_account(&mut ctx, KEEPER, -50, 50 * UNIT, 50 * UNIT, 1, BIG);
    let maker_9400 = rest(&mut ctx, MAKER, BUY, 9_400, 1);
    let keeper_ask = rest(&mut ctx, KEEPER, SELL, 9_800, 1);
    let available_before = crate::margin::view::derived_available_balance(&mut ctx, ALICE).unwrap();

    // ALICE's book: two bids, two asks, sharing levels with the others.
    let a_bid_9400 = rest(&mut ctx, ALICE, BUY, 9_400, 2);
    let keeper_bid = rest(&mut ctx, KEEPER, BUY, 9_400, 1);
    let a_bid_9300 = rest(&mut ctx, ALICE, BUY, 9_300, 1);
    let a_ask_9800 = rest(&mut ctx, ALICE, SELL, 9_800, 3);
    let a_ask_9900 = rest(&mut ctx, ALICE, SELL, 9_900, 1);
    // ALICE's conditionals, at the $95 mark.
    let stop = arm(&mut ctx, ALICE, AlgoOrderType::StopMarket, SELL, 9_000, 0, 5, RO);
    let tp = arm(&mut ctx, ALICE, AlgoOrderType::TakeProfit, SELL, 10_500, 10_490, 5, RO);
    let cp = arm(&mut ctx, ALICE, AlgoOrderType::StopMarket, SELL, 8_800, 0, 0, CP);
    let pending = arm(&mut ctx, ALICE, AlgoOrderType::TrailingStopMarket, SELL, 10_200, 100, 5, RO);
    let active = arm(&mut ctx, ALICE, AlgoOrderType::TrailingStopMarket, SELL, 0, 200, 5, RO);
    // KEEPER's conditionals.
    let k_stop = arm(&mut ctx, KEEPER, AlgoOrderType::StopMarket, BUY, 10_000, 0, 5, RO);
    let k_active = arm(&mut ctx, KEEPER, AlgoOrderType::TrailingStopMarket, BUY, 0, 100, 5, RO);
    let k_pending = arm(&mut ctx, KEEPER, AlgoOrderType::TrailingStopMarket, BUY, 9_000, 100, 5, RO);
    for id in [pending, active, k_active, k_pending] {
        assert!(crate::trading::algo::trailing::load_link(&mut ctx, &id).unwrap().is_some());
    }
    let algo_list = storage::load_user_algo_orders(&mut ctx, ALICE, MARKET_ID).unwrap();
    assert_eq!(algo_list, vec![rearmed, stop, tp, cp, pending, active], "her list's stored order");
    assert_ne!(aggregates(&mut ctx, ALICE), (0, 0, 0, 0));

    let (counts, logs) = cancel_all(&mut ctx, ALICE, MARKET_ID);
    assert_eq!(counts, (4, 6));
    let (book, algo) = cancels(&logs, ALICE, CancelReason::User);
    assert_eq!(book, vec![a_bid_9400, a_bid_9300, a_ask_9800, a_ask_9900], "buys DESC, sells ASC");
    assert_eq!(algo, algo_list, "the conditionals in stored order");
    assert_eq!(logs.len(), 10, "nothing but the ten cancels");
    assert!(decode_events::<AccountBalanceChanged>(&logs).is_empty(), "no money moved");

    // ALICE holds nothing; her money is where it was.
    assert!(open_orders(&mut ctx, ALICE).is_empty());
    assert!(open_algo_orders(&mut ctx, ALICE).is_empty());
    for id in [a_bid_9400, a_bid_9300, a_ask_9800, a_ask_9900, rearmed, stop, tp, cp, pending, active] {
        assert!(storage::load_order(&mut ctx, &id).unwrap().is_none());
    }
    assert_eq!(aggregates(&mut ctx, ALICE), (0, 0, 0, 0));
    assert_eq!(position(&mut ctx, ALICE).amount, 36, "the position is untouched");
    let available_after = crate::margin::view::derived_available_balance(&mut ctx, ALICE).unwrap();
    assert_eq!(available_after, available_before, "available is restored exactly");

    // The book: the others' orders only.
    assert_eq!(storage::load_bid_prices(&mut ctx, MARKET_ID).unwrap(), vec![9_400, BID]);
    assert_eq!(storage::load_ask_prices(&mut ctx, MARKET_ID).unwrap(), vec![9_800]);
    assert_eq!(storage::load_bid_count(&mut ctx, MARKET_ID, 9_400).unwrap(), 2);
    assert_eq!(storage::load_bid_count(&mut ctx, MARKET_ID, 9_300).unwrap(), 0);
    assert_eq!(storage::load_ask_count(&mut ctx, MARKET_ID, 9_800).unwrap(), 1);
    assert_eq!(storage::load_ask_count(&mut ctx, MARKET_ID, 9_900).unwrap(), 0);
    assert_eq!(storage::load_best_bid(&mut ctx, MARKET_ID).unwrap(), BID);
    assert_eq!(storage::load_best_ask(&mut ctx, MARKET_ID).unwrap(), 9_800);
    // The conditional indexes and the trailing structure: KEEPER's only.
    assert_eq!(storage::load_algo_down_prices(&mut ctx, MARKET_ID).unwrap(), Vec::<u64>::new());
    assert_eq!(storage::load_algo_up_prices(&mut ctx, MARKET_ID).unwrap(), vec![10_000]);
    for id in [pending, active] {
        assert!(crate::trading::algo::trailing::load_link(&mut ctx, &id).unwrap().is_none());
    }
    for id in [k_active, k_pending] {
        assert!(crate::trading::algo::trailing::load_link(&mut ctx, &id).unwrap().is_some());
    }
    assert_eq!(open_algo_orders(&mut ctx, KEEPER), vec![k_stop, k_active, k_pending]);
    assert_eq!(open_orders(&mut ctx, KEEPER), vec![keeper_bid, keeper_ask]);

    // The book still matches, FIFO.
    assert_eq!(
        storage::load_bid_level(&mut ctx, MARKET_ID, 9_400).unwrap(),
        [maker_9400, keeper_bid],
        "her bid stood between them"
    );
    let mut want = storage::load_bid_level(&mut ctx, MARKET_ID, BID).unwrap();
    assert_eq!(want.len(), 6);
    let filled = take_book(&mut ctx, WHALE, SELL, 9_400, 8);
    want.extend([maker_9400, keeper_bid]);
    assert_eq!(filled, want, "MAKER's six at $95, then MAKER's and KEEPER's at $94");
    assert_eq!(take_book(&mut ctx, WHALE, BUY, 9_800, 1), vec![keeper_ask]);
    assert!(storage::load_bid_prices(&mut ctx, MARKET_ID).unwrap().is_empty());
    assert!(storage::load_ask_prices(&mut ctx, MARKET_ID).unwrap().is_empty());
}

// ── §7.2 V5a item 2: a one-sided book ────────────────────────────────────────────────────────

/// The standalone host with the risk fixture's market (ADMIN its admin and oracle) and `funded`'s
/// perp wallets — every call there a transaction of its own ([`send`]).
fn standalone(funded: &[Address]) -> InMemoryHost {
    let mut h = InMemoryHost::new(1);
    storage::save_admin(&mut h, ADMIN).unwrap();
    storage::save_oracle(&mut h, ADMIN).unwrap();
    crate::tests::save_live_market(&mut h, &risk_market()).unwrap();
    for u in funded {
        storage::save_account(
            &mut h,
            *u,
            UserAccount { perp_wallet_balance: i128::from(BIG), ..UserAccount::default() },
            AccountUpdateReason::Adjustment,
        )
        .unwrap();
    }
    h
}

/// One successful call by `caller` on the standalone host, as its own transaction: its output and
/// the perp writes it made.
fn send(h: &mut InMemoryHost, caller: Address, input: &[u8]) -> (crate::PerpOutput, u64) {
    let w = crate::host::PerpHost::perp_write_count(h);
    let out = run_perp_dex_call(input, GAS, caller, U256::ZERO, false, h).unwrap();
    assert!(!out.reverted, "{}", reason(&out));
    let writes = crate::host::PerpHost::perp_write_count(h) - w;
    h.commit_tx();
    (out, writes)
}

/// **A one-sided book writes nothing for the other side.** On the standalone host, whose block
/// delta shows every key a call wrote: ALICE rests two bids and no ask (block ended), then cancels
/// all. Her buy list is written (empty), her sell list is NOT — it never existed and still does not.
/// And the mirror: asks only, the buy list untouched.
///
/// Both cached bests live in the one market-hot blob, so the untouched side's best (Q38 item 3:
/// refreshed only if that side had entries) shows in the write COUNT, not in the key set: exactly
/// 8 — the 2 records deleted, the level both leave in one step, its price removed, the emptied
/// list, the touched side's best, the zeroed aggregates and her market index (she holds nothing
/// there any more). A refresh of the other side would make it 9.
#[test]
fn a_one_sided_book_writes_no_empty_list_for_the_other_side() {
    for side in [BUY, SELL] {
        let mut h = standalone(&[ALICE]);
        let price = if side == BUY { 9_900 } else { 10_100 };
        for _ in 0..2 {
            let input = placeOrderCall {
                marketId: MARKET_ID,
                side,
                price,
                quantity: 1,
                orderType: 0,
                tif: 0,
                clientOrderId: FixedBytes::default(),
                flags: 0,
            }
            .abi_encode();
            send(&mut h, ALICE, &input);
        }
        h.end_block();

        let input = cancelAllOrdersCall { marketId: MARKET_ID }.abi_encode();
        let (out, writes) = send(&mut h, ALICE, &input);
        let r = cancelAllOrdersCall::abi_decode_returns(&out.bytes).unwrap();
        assert_eq!((r.cancelledOrders, r.cancelledAlgoOrders), (2, 0));
        assert_eq!(writes, 8, "side {side}: a write past the touched side's");
        let delta = h.clone().end_block();
        let (touched, other) = if side == BUY {
            (user_buy_orders_key(ALICE, MARKET_ID), user_sell_orders_key(ALICE, MARKET_ID))
        } else {
            (user_sell_orders_key(ALICE, MARKET_ID), user_buy_orders_key(ALICE, MARKET_ID))
        };
        assert!(delta.contains_key(&touched), "side {side}: the cancelled side's list is written");
        assert!(!delta.contains_key(&other), "side {side}: the other side's list was written");
        assert!(storage::load_blob(&mut h, other).unwrap().is_empty(), "side {side}: no key");
    }
}

/// **An algo-only cancel-all writes no book key and no position** (Q38 items 2–4): with no book
/// order cancelled, neither side's entry list nor best is touched, and the reservation-only
/// position is not written (an algo order holds no aggregates). On the standalone host: ALICE long
/// 1 (she lifted MAKER's ask) arms one reduce-only stop (block ended), then cancels all: `(0, 1)`.
/// The block delta holds her stop's record, her conditional list and the trigger index — and none
/// of her position, her two entry lists, the market's bests, the book's price lists or her market
/// index.
#[test]
fn an_algo_only_cancel_all_writes_no_book_key_and_no_position() {
    use crate::storage::keys::{
        algo_down_prices_key, ask_prices_key, bid_prices_key, market_hot_key, order_key,
        position_key, user_algo_orders_key, user_markets_key,
    };
    let mut h = standalone(&[ALICE, MAKER]);
    let order = |side: u8, tif: u8| placeOrderCall {
        marketId: MARKET_ID,
        side,
        price: 10_000,
        quantity: 1,
        orderType: 0,
        tif,
        clientOrderId: FixedBytes::default(),
        flags: 0,
    };
    send(&mut h, MAKER, &order(SELL, 0).abi_encode());
    send(&mut h, ALICE, &order(BUY, 1).abi_encode());
    let stop = placeAlgoOrderCall {
        algoType: 0,
        marketId: MARKET_ID,
        side: SELL,
        orderType: AlgoOrderType::StopMarket as u8,
        triggerPrice: 9_000,
        price: 0,
        quantity: 1,
        tif: 0,
        workingType: 0,
        clientAlgoId: FixedBytes::default(),
        flags: RO,
    };
    let (out, _) = send(&mut h, ALICE, &stop.abi_encode());
    let stop_id: [u8; 32] = out.bytes[..32].try_into().unwrap();
    h.end_block();
    assert_eq!(storage::load_position(&mut h, ALICE, MARKET_ID).unwrap().amount, 1, "long 1");
    assert!(storage::load_buy_orders(&mut h, ALICE, MARKET_ID).unwrap().is_empty());

    let input = cancelAllOrdersCall { marketId: MARKET_ID }.abi_encode();
    let (out, _) = send(&mut h, ALICE, &input);
    let r = cancelAllOrdersCall::abi_decode_returns(&out.bytes).unwrap();
    assert_eq!((r.cancelledOrders, r.cancelledAlgoOrders), (0, 1));
    let delta = h.clone().end_block();
    for (what, key) in [
        ("the stop's record", order_key(&stop_id)),
        ("her conditional list", user_algo_orders_key(ALICE, MARKET_ID)),
        ("the trigger list", algo_down_prices_key(MARKET_ID)),
    ] {
        assert!(delta.contains_key(&key), "{what} not written");
    }
    for (what, key) in [
        ("her position", position_key(ALICE, MARKET_ID)),
        ("her buy list", user_buy_orders_key(ALICE, MARKET_ID)),
        ("her sell list", user_sell_orders_key(ALICE, MARKET_ID)),
        ("the bests", market_hot_key(MARKET_ID)),
        ("the bid prices", bid_prices_key(MARKET_ID)),
        ("the ask prices", ask_prices_key(MARKET_ID)),
        ("her market index", user_markets_key(ALICE)),
    ] {
        assert!(!delta.contains_key(&key), "{what} written by an algo-only cancel-all");
    }
}

/// The risk fixture's market as `setup_market` stores it (its $100 mark included), at the widest
/// band, read off a throwaway context so the standalone-host suite here runs on the same market.
fn risk_market() -> Market {
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    let mut m = storage::load_market(&mut ctx, MARKET_ID).unwrap().unwrap();
    m.price_band_bps = WIDE_BAND_BPS;
    m
}

// ── §7.2 V5a items 3 and 4: nothing to cancel, an unknown market ─────────────────────────────

/// **Nothing to cancel: `(0, 0)`, zero writes, zero events — and no key for a fresh address.**
/// A fresh address (no account, no position, nothing ever written) and ALICE (a position, no
/// order) both get `(0, 0)` with the write counter unmoved and no log; the fresh address still has
/// no account record and no order lists afterwards.
#[test]
fn nothing_to_cancel_returns_zero_and_writes_nothing() {
    const FRESH: Address = address!("f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7f7");
    let mut ctx = fixture(10);
    JournalTr::load_account(ctx.journal_mut(), FRESH).unwrap();
    for who in [FRESH, ALICE] {
        let w = writes(&mut ctx);
        let ((orders, algo), logs) = cancel_all(&mut ctx, who, MARKET_ID);
        assert_eq!((orders, algo), (0, 0), "{who}");
        assert_eq!(writes(&mut ctx), w, "{who}: a write");
        assert!(logs.is_empty(), "{who}: a log");
    }
    for key in [user_buy_orders_key(FRESH, MARKET_ID), user_sell_orders_key(FRESH, MARKET_ID)] {
        assert!(storage::load_blob(&mut ctx, key).unwrap().is_empty(), "a key for a fresh address");
    }
    assert_eq!(storage::load_account(&mut ctx, FRESH).unwrap(), UserAccount::default());
}

/// **An unknown market is refused as a pure read**: the exact text, no write, no log — and the
/// caller's orders in the real market are untouched.
#[test]
fn an_unknown_market_is_refused_as_a_pure_read() {
    let mut ctx = fixture(10);
    let id = rest(&mut ctx, ALICE, BUY, 9_900, 1);
    let w = writes(&mut ctx);
    let (out, logs) = call(&mut ctx, ALICE, &cancelAllOrdersCall { marketId: 99 }.abi_encode());
    assert!(out.reverted);
    assert_eq!(reason(&out), E_UNKNOWN);
    assert_eq!(writes(&mut ctx), w, "a refusal wrote");
    assert!(logs.is_empty());
    assert!(storage::load_order(&mut ctx, &id).unwrap().is_some());
    // Bad calldata too.
    let (out, _) = call(&mut ctx, ALICE, &cancelAllOrdersCall::SELECTOR);
    assert_eq!(reason(&out), "cancelAllOrders: invalid calldata");
    assert_eq!(writes(&mut ctx), w);
}

/// **A conditional id whose record is gone is dropped from the owner's list** (spec Q38 (5);
/// unreachable while the invariants hold — it used to be skipped and kept for ever): ALICE's list
/// names her stop and an id whose record was deleted under it. `cancelAllOrders` cancels the stop,
/// counts only it, logs nothing for the missing one, and leaves her list empty.
#[test]
fn a_conditional_id_without_a_record_is_dropped_from_the_list() {
    let mut ctx = fixture(10);
    let stop = arm(&mut ctx, ALICE, AlgoOrderType::StopMarket, SELL, 9_000, 0, 1, RO);
    let ghost = arm(&mut ctx, ALICE, AlgoOrderType::StopMarket, SELL, 8_900, 0, 1, RO);
    storage::delete_order(&mut ctx, &ghost).unwrap();
    let list = storage::load_user_algo_orders(&mut ctx, ALICE, MARKET_ID).unwrap();
    assert_eq!(list, vec![stop, ghost]);
    let (counts, logs) = cancel_all(&mut ctx, ALICE, MARKET_ID);
    assert_eq!(counts, (0, 1));
    assert_eq!(cancels(&logs, ALICE, CancelReason::User), (vec![], vec![stop]));
    assert_eq!(logs.len(), 1);
    assert!(storage::load_user_algo_orders(&mut ctx, ALICE, MARKET_ID).unwrap().is_empty());

    // The same when no id of the list has a record.
    let ghost = arm(&mut ctx, ALICE, AlgoOrderType::StopMarket, SELL, 8_900, 0, 1, RO);
    storage::delete_order(&mut ctx, &ghost).unwrap();
    let (counts, logs) = cancel_all(&mut ctx, ALICE, MARKET_ID);
    assert_eq!((counts, logs.len()), ((0, 0), 0));
    assert!(storage::load_user_algo_orders(&mut ctx, ALICE, MARKET_ID).unwrap().is_empty());
}

// ── §7.2 V5a item 5: every trading status ────────────────────────────────────────────────────

/// **A cancel is always allowed** (spec Q37): with the market reduce-only or halted (its own
/// status), the global status reduce-only or halted, withdrawals paused, and ALICE flagged in
/// liquidation, `cancelAllOrders` still cancels her bid and her stop.
#[test]
fn every_trading_status_and_the_liquidation_flag_allow_it() {
    const GUARDIAN: Address = address!("9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a");
    let cases: [(&str, u8, u8, bool, bool); 7] = [
        ("normal", 0, 0, false, false),
        ("market reduce-only", 1, 0, false, false),
        ("market halted", 2, 0, false, false),
        ("global reduce-only", 0, 1, false, false),
        ("global halted", 0, 2, false, false),
        ("withdrawals paused", 0, 0, true, false),
        ("in liquidation", 0, 0, false, true),
    ];
    for (name, market, global, paused, in_liq) in cases {
        let mut ctx = fixture(10);
        JournalTr::load_account(ctx.journal_mut(), GUARDIAN).unwrap();
        ok(&mut ctx, ADMIN, &setGuardianAddressCall { guardian: GUARDIAN }.abi_encode());
        let bid = rest(&mut ctx, ALICE, BUY, 9_900, 1);
        let stop = arm(&mut ctx, ALICE, AlgoOrderType::StopMarket, SELL, 9_000, 0, 1, RO);
        if market != 0 {
            let input = setMarketStatusCall { marketId: MARKET_ID, status: market };
            ok(&mut ctx, GUARDIAN, &input.abi_encode());
        }
        if global != 0 {
            ok(&mut ctx, GUARDIAN, &setGlobalStatusCall { status: global }.abi_encode());
        }
        if paused {
            ok(&mut ctx, GUARDIAN, &setWithdrawalsPausedCall { paused: true }.abi_encode());
        }
        if in_liq {
            storage::set_in_liquidation_for_test(&mut ctx, ALICE, true).unwrap();
        }
        let (counts, logs) = cancel_all(&mut ctx, ALICE, MARKET_ID);
        assert_eq!(counts, (1, 1), "[{name}]");
        assert_eq!(cancels(&logs, ALICE, CancelReason::User), (vec![bid], vec![stop]), "[{name}]");
    }
}

// ── §7.2 V5a item 6: the signed twin ─────────────────────────────────────────────────────────

const SIGNED_RECV: u64 = 60;

/// ALICE's signed cancel-all of `market_id` at `(ts, recv)` under `chain_id`.
fn signed_input(sk: &SigningKey, chain_id: u64, market_id: u64, ts: u64, recv: u64) -> Vec<u8> {
    let mut msg = [0u8; 75];
    let mut c = write_signed_header(&mut msg, b"perpdex_v1_mass_cancel", chain_id);
    c = put(&mut msg, c, ALICE.as_slice());
    c = put(&mut msg, c, &market_id.to_be_bytes());
    c = put(&mut msg, c, &ts.to_be_bytes());
    c = put(&mut msg, c, &recv.to_be_bytes());
    c = put(&mut msg, c, &[0]);
    assert_eq!(c, 75, "the 75-byte layout");
    cancelAllOrdersSignedCall {
        account: ALICE,
        marketId: market_id,
        timestamp: ts,
        recvWindow: recv,
        keyId: 0,
        signature: sk.sign(&msg).to_bytes().to_vec().into(),
    }
    .abi_encode()
}

fn sig_hash(input: &[u8]) -> [u8; 32] {
    let args = cancelAllOrdersSignedCall::abi_decode(input).unwrap();
    primitives::keccak256(args.signature.as_ref()).0
}

/// **The signed twin**: relayed by KEEPER it cancels ALICE's orders and returns the counts; the
/// same bytes again are a duplicate; a signature for another chain, past its window, or under an
/// expired key is refused before anything is written; an unknown market is refused AFTER the burn
/// (the signature is spent); from a contract frame it is refused (signed calls are EOA-direct) —
/// where the plain `cancelAllOrders` is allowed.
#[test]
fn the_signed_twin_verifies_burns_and_cancels() {
    let mut ctx = fixture(10);
    let sk = SigningKey::from_bytes(&[0x6d; 32]);
    let key = ApiKey::legacy(sk.verifying_key().to_bytes(), 0);
    storage::save_api_key(&mut ctx, ALICE, 0, key).unwrap();
    let chain = ctx.chain_id();
    let now: u64 = ctx.block.timestamp.to();
    let bid = rest(&mut ctx, ALICE, BUY, 9_900, 1);
    let stop = arm(&mut ctx, ALICE, AlgoOrderType::StopMarket, SELL, 9_000, 0, 1, RO);

    // Refused before the burn, nothing written.
    let refused_clean = |ctx: &mut TestCtx, input: &[u8], want: &str| {
        let w = writes(ctx);
        let (out, logs) = call(ctx, KEEPER, input);
        assert!(out.reverted);
        assert_eq!(reason(&out), want);
        assert_eq!(writes(ctx), w, "{want}: a write");
        assert!(logs.is_empty());
        assert!(!storage::is_signature_seen(ctx, &sig_hash(input)).unwrap(), "{want}: burned");
    };
    refused_clean(
        &mut ctx,
        &signed_input(&sk, chain + 1, MARKET_ID, now, SIGNED_RECV),
        "cancelAllOrdersSigned: signature verification failed",
    );
    advance_block_to(&mut ctx, now + SIGNED_RECV + 1);
    refused_clean(
        &mut ctx,
        &signed_input(&sk, chain, MARKET_ID, now, SIGNED_RECV),
        "cancelAllOrdersSigned: timestamp expired (outside recvWindow)",
    );
    let now: u64 = ctx.block.timestamp.to();
    // From a contract frame: the caller gate refuses a signed selector before anything runs.
    ctx.journal_mut().inner.depth = 2;
    ctx.journal_mut().set_precompile_call_target(Some(PERP_DEX_ADDRESS));
    refused_clean(
        &mut ctx,
        &signed_input(&sk, chain, MARKET_ID, now, SIGNED_RECV),
        "perpdex: signed calls must be sent directly by an EOA",
    );
    ctx.journal_mut().set_precompile_call_target(None);
    ctx.journal_mut().inner.depth = 0;

    // Success: relayed, ALICE's orders cancelled with reason 0.
    let input = signed_input(&sk, chain, MARKET_ID, now, SIGNED_RECV);
    let (ret, logs) = ok(&mut ctx, KEEPER, &input);
    let r = cancelAllOrdersSignedCall::abi_decode_returns(&ret).unwrap();
    assert_eq!((r.cancelledOrders, r.cancelledAlgoOrders), (1, 1));
    assert_eq!(cancels(&logs, ALICE, CancelReason::User), (vec![bid], vec![stop]));
    assert!(storage::is_signature_seen(&mut ctx, &sig_hash(&input)).unwrap());
    // The same bytes again: a duplicate, refused before any write.
    let w = writes(&mut ctx);
    let (out, _) = call(&mut ctx, KEEPER, &input);
    assert_eq!(reason(&out), "cancelAllOrdersSigned: duplicate signature (already submitted)");
    assert_eq!(writes(&mut ctx), w);
    // Nothing left to cancel: `(0, 0)`, the signature spent.
    let input = signed_input(&sk, chain, MARKET_ID, now, SIGNED_RECV - 1);
    let (ret, logs) = ok(&mut ctx, KEEPER, &input);
    let r = cancelAllOrdersSignedCall::abi_decode_returns(&ret).unwrap();
    assert_eq!((r.cancelledOrders, r.cancelledAlgoOrders), (0, 0));
    assert!(logs.is_empty());
    assert!(storage::is_signature_seen(&mut ctx, &sig_hash(&input)).unwrap());
    // An unknown market is refused AFTER the burn: the signature is spent all the same.
    let input = signed_input(&sk, chain, 99, now, SIGNED_RECV);
    let (out, logs) = call(&mut ctx, KEEPER, &input);
    assert_eq!(reason(&out), E_SIGNED_UNKNOWN);
    assert!(logs.is_empty());
    assert!(storage::is_signature_seen(&mut ctx, &sig_hash(&input)).unwrap(), "spent by submission");
    let (out, _) = call(&mut ctx, KEEPER, &input);
    assert_eq!(reason(&out), "cancelAllOrdersSigned: duplicate signature (already submitted)");
    // An expired key: refused before the burn.
    let key = ApiKey::legacy(sk.verifying_key().to_bytes(), now);
    storage::save_api_key(&mut ctx, ALICE, 0, key).unwrap();
    refused_clean(
        &mut ctx,
        &signed_input(&sk, chain, MARKET_ID, now, SIGNED_RECV - 2),
        "cancelAllOrdersSigned: api key has expired",
    );
    // No key at all.
    storage::delete_api_key(&mut ctx, ALICE, 0).unwrap();
    refused_clean(
        &mut ctx,
        &signed_input(&sk, chain, MARKET_ID, now, SIGNED_RECV - 3),
        "cancelAllOrdersSigned: no api key registered for account",
    );

    // The plain selector from a contract frame (CALL): allowed — a contract cancels its own.
    let bid = rest(&mut ctx, ALICE, BUY, 9_900, 1);
    ctx.journal_mut().inner.depth = 2;
    ctx.journal_mut().set_precompile_call_target(Some(PERP_DEX_ADDRESS));
    let (counts, logs) = cancel_all(&mut ctx, ALICE, MARKET_ID);
    ctx.journal_mut().set_precompile_call_target(None);
    ctx.journal_mut().inner.depth = 0;
    assert_eq!(counts, (1, 0));
    assert_eq!(cancels(&logs, ALICE, CancelReason::User).0, vec![bid]);
}

// ── §7.2 V5a item 7: through asSubAccount ────────────────────────────────────────────────────

/// **Through `asSubAccount` it cancels the SUB's orders only**, billed the inner 200_000 plus the
/// wrapper's 5_000. ALICE (the master) keeps her own bid; the sub's bid and stop go, with the sub
/// as the events' user.
#[test]
fn as_sub_account_cancels_only_the_subs_orders() {
    let mut ctx = fixture(10);
    let (ret, _) = ok(&mut ctx, ALICE, &createSubAccountCall { name: "desk".into() }.abi_encode());
    let sub = createSubAccountCall::abi_decode_returns(&ret).unwrap();
    JournalTr::load_account(ctx.journal_mut(), sub).unwrap();
    let fund = internalTransferCall { to: sub, fromWallet: 1, toWallet: 1, amount: 1_000_000_000 };
    ok(&mut ctx, ALICE, &fund.abi_encode());
    // A long of 1 for the sub's reduce-only stop — the position only: its account (the master
    // link) stays as `createSubAccount` wrote it.
    let long = PerpPosition {
        amount: 1,
        v_quote_balance: -UNIT,
        margin: UNIT,
        leverage: 1,
        ..crate::margin::margin_type::never_set_position()
    };
    storage::save_position(&mut ctx, sub, MARKET_ID, &long, AccountUpdateReason::Adjustment)
        .unwrap();
    let as_sub = |inner: Vec<u8>| asSubAccountCall { subAccount: sub, data: inner.into() }.abi_encode();

    let mine = rest(&mut ctx, ALICE, BUY, 9_900, 1);
    let place = placeOrderCall {
        marketId: MARKET_ID,
        side: BUY,
        price: 9_800,
        quantity: 1,
        orderType: 0,
        tif: 0,
        clientOrderId: FixedBytes::default(),
        flags: 0,
    };
    let (ret, _) = ok(&mut ctx, ALICE, &as_sub(place.abi_encode()));
    let sub_bid: [u8; 32] = ret[..32].try_into().unwrap();
    let stop = placeAlgoOrderCall {
        algoType: 0,
        marketId: MARKET_ID,
        side: SELL,
        orderType: AlgoOrderType::StopMarket as u8,
        triggerPrice: 9_000,
        price: 0,
        quantity: 1,
        tif: 0,
        workingType: 0,
        clientAlgoId: FixedBytes::default(),
        flags: RO,
    };
    let (ret, _) = ok(&mut ctx, ALICE, &as_sub(stop.abi_encode()));
    let sub_stop: [u8; 32] = ret[..32].try_into().unwrap();

    let (out, logs) =
        call(&mut ctx, ALICE, &as_sub(cancelAllOrdersCall { marketId: MARKET_ID }.abi_encode()));
    assert!(!out.reverted, "{}", reason(&out));
    assert_eq!(out.gas_used, 200_000 + 5_000, "the inner charge plus the wrapper's");
    let r = cancelAllOrdersCall::abi_decode_returns(&out.bytes).unwrap();
    assert_eq!((r.cancelledOrders, r.cancelledAlgoOrders), (1, 1));
    assert_eq!(cancels(&logs, sub, CancelReason::User), (vec![sub_bid], vec![sub_stop]));
    assert_eq!(open_orders(&mut ctx, ALICE), vec![mine], "the master's order stays");
    assert!(open_orders(&mut ctx, sub).is_empty() && open_algo_orders(&mut ctx, sub).is_empty());
}

// ── §7.2 V5a item 9: the 200-order worst case ────────────────────────────────────────────────

/// **The worst case: 200 orders** — `MAX_OPEN_ORDERS_PER_MARKET`, which counts book and
/// conditional orders together. ALICE rests 168 book orders (84 bids and 84 asks over 12 shared
/// levels, interleaved with KEEPER's) and 32 conditionals (`MAX_ALGO_ORDERS_PER_MARKET`); one call
/// at the flat 200_000 cancels all 200 and leaves only KEEPER's levels.
#[test]
fn the_two_hundred_order_worst_case_is_one_call() {
    use crate::trading::algo::{MAX_ALGO_ORDERS_PER_MARKET, MAX_OPEN_ORDERS_PER_MARKET};
    let mut ctx = fixture(1_000);
    let algo = MAX_ALGO_ORDERS_PER_MARKET as u32;
    let book = MAX_OPEN_ORDERS_PER_MARKET as u32 - algo;
    assert_eq!((book, algo), (168, 32));
    for i in 0..u64::from(book) / 2 {
        rest(&mut ctx, ALICE, BUY, 9_900 - (i % 6) * 10, 1);
        rest(&mut ctx, ALICE, SELL, 10_100 + (i % 6) * 10, 1);
        if i < 6 {
            rest(&mut ctx, KEEPER, BUY, 9_900 - i * 10, 1);
            rest(&mut ctx, KEEPER, SELL, 10_100 + i * 10, 1);
        }
    }
    for i in 0..u64::from(algo) {
        arm(&mut ctx, ALICE, AlgoOrderType::StopMarket, SELL, 9_000 - i * 10, 0, 1, RO);
    }
    let (out, logs) = call(&mut ctx, ALICE, &cancelAllOrdersCall { marketId: MARKET_ID }.abi_encode());
    assert!(!out.reverted, "{}", reason(&out));
    assert_eq!(out.gas_used, 200_000);
    let r = cancelAllOrdersCall::abi_decode_returns(&out.bytes).unwrap();
    assert_eq!((r.cancelledOrders, r.cancelledAlgoOrders), (book, algo));
    let (b, a) = cancels(&logs, ALICE, CancelReason::User);
    assert_eq!((b.len() as u32, a.len() as u32), (book, algo));
    assert!(open_orders(&mut ctx, ALICE).is_empty() && open_algo_orders(&mut ctx, ALICE).is_empty());
    assert_eq!(aggregates(&mut ctx, ALICE), (0, 0, 0, 0));
    let levels: Vec<u64> = (0..6).map(|i| 9_850 + i * 10).collect();
    assert_eq!(storage::load_bid_prices(&mut ctx, MARKET_ID).unwrap(), levels);
    for p in levels {
        assert_eq!(storage::load_bid_count(&mut ctx, MARKET_ID, p).unwrap(), 1, "KEEPER's at {p}");
    }
    assert_eq!(storage::load_ask_prices(&mut ctx, MARKET_ID).unwrap().len(), 6);
    assert!(storage::load_algo_down_prices(&mut ctx, MARKET_ID).unwrap().is_empty());
}

/// **The conditionals leave the trigger index and the owner's list in one edit each** (v47): the
/// 32 ALICE may hold, at 16 trigger prices in each direction or at one. The call writes every record,
/// every level, each price list and her list once; cancelling them one by one writes her list and a
/// level for every order, and a price list for every price. Both leave the same events in the same
/// order and the same block delta.
#[test]
fn a_cancel_all_writes_each_price_list_and_the_owners_list_once() {
    use crate::interface::IPerpDex::cancelAlgoOrderCall;
    use AlgoOrderType::{StopMarket, TakeProfitMarket};
    let armed = |step: u64| {
        let mut ctx = fixture(100);
        for i in 0..16 {
            arm(&mut ctx, ALICE, StopMarket, SELL, 9_000 - i * step, 0, 1, RO);
            arm(&mut ctx, ALICE, TakeProfitMarket, SELL, 11_000 + i * step, 0, 1, RO);
        }
        ctx
    };
    for (step, one_call, one_by_one) in [(10, 32 + 32 + 2 + 1, 32 * 4), (0, 32 + 2 + 2 + 1, 32 * 3 + 2)] {
        let (mut all, mut single) = (armed(step), armed(step));
        let (w_all, w_single) = (writes(&mut all), writes(&mut single));
        let (counts, logs) = cancel_all(&mut all, ALICE, MARKET_ID);
        assert_eq!(counts, (0, 32));
        assert_eq!(writes(&mut all) - w_all, one_call, "triggers {step} apart");

        let mut single_logs = Vec::new();
        for id in open_algo_orders(&mut single, ALICE) {
            let input = cancelAlgoOrderCall { algoId: id.into(), marketId: MARKET_ID }.abi_encode();
            single_logs.extend(ok(&mut single, ALICE, &input).1);
        }
        assert_eq!(writes(&mut single) - w_single, one_by_one, "triggers {step} apart");
        assert_eq!(logs, single_logs);
        let delta = |ctx: &mut TestCtx| -> std::collections::BTreeMap<primitives::B256, Vec<u8>> {
            let delta = JournalTr::take_perp_delta(ctx.journal_mut());
            delta.into_iter().map(|(k, e)| (k, e.bytes.to_vec())).collect()
        };
        assert_eq!(delta(&mut all), delta(&mut single), "triggers {step} apart");
    }
}

// ── §7.2 V5a item 10: liquidation and ADL keep their reasons ────────────────────────────────

/// **The shared walk still says WHY for liquidation (3) and ADL (8)**: driven directly with each
/// reason, it cancels the same book order and conditional and stamps that reason on both events,
/// returning the counts. (The end-to-end paths are pinned where they live:
/// `adl_fills_against_an_order_holder_and_cancels_their_orders`, the trailing suite's
/// `cancel_all_removes_pending_and_active_trailing_orders`, and the goldens' event streams.)
#[test]
fn liquidation_and_adl_keep_their_reasons() {
    for why in [CancelReason::Liquidation, CancelReason::Adl] {
        let mut ctx = fixture(10);
        let bid = rest(&mut ctx, ALICE, BUY, 9_900, 1);
        let ask = rest(&mut ctx, ALICE, SELL, 10_100, 1);
        let stop = arm(&mut ctx, ALICE, AlgoOrderType::StopMarket, SELL, 9_000, 0, 1, RO);
        let m = storage::load_market(&mut ctx, MARKET_ID).unwrap().unwrap();
        let _ = take(&mut ctx);
        let counts =
            crate::risk::cancel_all_orders_for_market(&mut ctx, ALICE, MARKET_ID, &m, why).unwrap();
        assert_eq!(counts, (2, 1), "{why:?}");
        let logs = take(&mut ctx);
        assert_eq!(cancels(&logs, ALICE, why), (vec![bid, ask], vec![stop]), "{why:?}");
    }
}

/// **`liquidate()` end to end**: an underwater ALICE holding an ask and a stop is liquidated by a
/// keeper; both are cancelled with reason 3 (Liquidation).
#[test]
fn a_liquidation_cancels_the_owners_orders_with_reason_three() {
    let mut ctx = fixture(10);
    // KEEPER's bids absorb the close; ALICE an isolated 5x long of 10 entered at $118 — equity $20
    // at the $100 mark, under maintenance. Her ask reduces, so it needs no margin.
    for _ in 0..10 {
        rest(&mut ctx, KEEPER, BUY, 9_800, 1);
    }
    seed_position_account(&mut ctx, ALICE, QTY, -1_180_000_000, MARGIN, 5, 0);
    let ask = rest(&mut ctx, ALICE, SELL, 10_500, 1);
    let stop = arm(&mut ctx, ALICE, AlgoOrderType::StopMarket, SELL, 9_000, 0, 1, RO);
    let _ = take(&mut ctx);
    liquidate(&mut ctx, ALICE).unwrap();
    let logs = take(&mut ctx);
    let book: Vec<_> = decode_events::<OrderCancelled>(&logs)
        .into_iter()
        .filter(|e| e.user == ALICE)
        .map(|e| (e.orderId.0, e.reason))
        .collect();
    let algo: Vec<_> = decode_events::<AlgoOrderCancelled>(&logs)
        .into_iter()
        .map(|e| (e.user, e.algoId.0, e.reason))
        .collect();
    assert_eq!(book, vec![(ask, CancelReason::Liquidation as u8)]);
    assert_eq!(algo, vec![(ALICE, stop, CancelReason::Liquidation as u8)]);
    assert_eq!(position(&mut ctx, ALICE).amount, 0);
}
