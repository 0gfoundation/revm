//! A price level lists exactly its live orders (`docs/perpdex-v47-level-prune-spec.md`), written with
//! the implementation. Every call goes through the call shell on the standalone host, one
//! transaction per call.
//!
//! `storage::level_check` holds every test of this crate to the rule. Here: that each path which
//! takes orders out of the book does it as the rule says, what a rollback and a fault leave, and
//! what a level that breaks the rule does.
//!
//! Prices are in cents (tick 10), quantities whole contracts, fees zero, positions isolated.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use alloy_sol_types::{SolCall, SolEvent};
use ed25519_dalek::{Signer, SigningKey};
use perp_core::keys::{ask_level_key, bid_level_key};
use primitives::{address, Address, FixedBytes, Log, U256};

use crate::{
    account::signing::{put, write_signed_header},
    host::{InMemoryHost, PerpHost},
    interface::IPerpDex::{
        batchCancelOrdersCall, cancelAllOrdersCall, cancelMarketOrdersCall, cancelOrderCall,
        cancelOrderSignedCall, drainDeferredWorkCall, getBookLevelCall, modifyOrderCall,
        modifyOrdersCall, placeOrderCall, setLeverageCall, setMarketStatusCall, OrderCancelled,
        OrderModified, OrderRested, PlaceItem, Trade,
    },
    margin::view::derived_available_balance,
    run_perp_dex_call,
    storage::{self, level_check::allow_faults},
    typed_store::Resident,
    types::{
        AccountUpdateReason, ApiKey, CancelReason, MarginTier, MarginTiers, Market, OrderStatus,
    },
    PerpOutput,
};

type Id = [u8; 32];

const ADMIN: Address = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
const M: u64 = 1;
const GAS: u64 = 30_000_000;
const T: u64 = 1_700_000_000;
const CHAIN: u64 = 1;
/// $100; the band is ±20 %.
const MARK: u64 = 10_000;
/// A dollar of quote.
const USD: i128 = 1_000_000;

const BUY: u8 = 0;
const SELL: u8 = 1;
const GTC: u8 = 0;
const IOC: u8 = 1;
const FOK: u8 = 2;
const POST: u8 = 3;
const RO: u8 = 1;

/// Who does what in the scenes: CHURN places and cancels, KEEPER's orders stay, ACTOR's order is
/// the one that leaves, OTHER takes the other side.
const CHURN: usize = 1;
const KEEPER: usize = 2;
const ACTOR: usize = 3;
const OTHER: usize = 4;
const USERS: usize = 8;

fn user(i: usize) -> Address {
    Address::repeat_byte(0x10 + i as u8)
}

fn key() -> SigningKey {
    SigningKey::from_bytes(&[0x5a; 32])
}

fn order(side: u8, price: u64, quantity: u64, tif: u8, flags: u8) -> Vec<u8> {
    placeOrderCall {
        marketId: M,
        side,
        price,
        quantity,
        orderType: u8::from(price == 0),
        tif,
        clientOrderId: FixedBytes::default(),
        flags,
    }
    .abi_encode()
}

fn item(side: u8, price: u64, quantity: u64) -> PlaceItem {
    PlaceItem {
        marketId: M,
        side,
        price,
        quantity,
        orderType: 0,
        tif: GTC,
        clientOrderId: FixedBytes::default(),
        flags: 0,
    }
}

fn cancel(id: Id) -> Vec<u8> {
    cancelOrderCall { orderId: id.into(), marketId: M }.abi_encode()
}

fn cancel_all() -> Vec<u8> {
    cancelAllOrdersCall { marketId: M }.abi_encode()
}

fn cancel_market() -> Vec<u8> {
    cancelMarketOrdersCall { marketId: M }.abi_encode()
}

fn modify(id: Id, price: u64, total: u64) -> Vec<u8> {
    modifyOrderCall {
        orderId: id.into(),
        price,
        totalQuantity: total,
        tpslMode: 0,
        tpTriggerPrice: 0,
        slTriggerPrice: 0,
    }
    .abi_encode()
}

/// ACTOR's `cancelOrderSigned`.
fn signed_cancel(id: Id) -> Vec<u8> {
    let account = user(ACTOR);
    let mut msg = [0u8; 102];
    let mut c = write_signed_header(&mut msg, b"perpdex_v1_cancel", CHAIN);
    c = put(&mut msg, c, account.as_slice());
    c = put(&mut msg, c, &id);
    c = put(&mut msg, c, &M.to_be_bytes());
    c = put(&mut msg, c, &T.to_be_bytes());
    c = put(&mut msg, c, &60u64.to_be_bytes());
    c = put(&mut msg, c, &[0]);
    assert_eq!(c, msg.len());
    cancelOrderSignedCall {
        account,
        orderId: id.into(),
        marketId: M,
        timestamp: T,
        recvWindow: 60,
        keyId: 0,
        signature: key().sign(&msg).to_bytes().to_vec().into(),
    }
    .abi_encode()
}

/// The ids of the `OrderCancelled` rows, with their reasons.
fn cancelled(logs: &[Log]) -> Vec<(Id, u8)> {
    let rows = logs.iter().filter_map(|l| OrderCancelled::decode_log_data(&l.data).ok());
    rows.map(|e| (e.orderId.0, e.reason)).collect()
}

/// The makers of the trades, in their order.
fn makers(logs: &[Log]) -> Vec<Id> {
    let rows = logs.iter().filter_map(|l| Trade::decode_log_data(&l.data).ok());
    rows.map(|t| t.makerOrderId.0).collect()
}

/// The book as it is listed: every price in the index, with its ids.
type Book = BTreeMap<(u8, u64), Vec<Id>>;

struct Sent {
    out: PerpOutput,
    logs: Vec<Log>,
}

#[derive(Clone)]
struct World {
    h: InMemoryHost,
}

impl World {
    fn new() -> Self {
        crate::margin::margin_type::test_gate::isolated_by_default();
        let mut h = InMemoryHost::new(T).with_chain_id(CHAIN);
        storage::save_admin(&mut h, ADMIN).unwrap();
        storage::save_oracle(&mut h, ADMIN).unwrap();
        let market = Market {
            market_id: M,
            base_decimals: 0,
            price_decimals: 2,
            tick_size: 10,
            step_size: 1,
            min_quantity: 1,
            max_quantity: 1_000_000,
            max_price: 1_000_000,
            price_update_interval: 15,
            status: 0,
            funding_interval: 0,
            interest_rate: 0,
            liquidation_fee_rate_bps: 0,
            price_band_bps: 2_000,
            mark_price: MARK,
            tiers: MarginTiers::from_tiers(&[MarginTier {
                lower_bound_notional: 0,
                max_leverage: 20,
                maint_margin_rate_ppm: 25_000,
            }])
            .unwrap(),
            basis_mode: 0,
            deferred_work: 0,
            cumulative_funding_index: 0,
            maker_fee_ppm: 0,
            taker_fee_ppm: 0,
            min_notional: 0,
            mark_ts: 0,
        };
        super::save_live_market(&mut h, &market).unwrap();
        let key = ApiKey::legacy(key().verifying_key().to_bytes(), 0);
        storage::save_api_key(&mut h, user(ACTOR), 0, key).unwrap();
        let mut w = Self { h };
        for i in 0..USERS {
            w.wallet(i, 1_000_000 * USD);
        }
        w.h.end_block();
        w
    }

    fn wallet(&mut self, i: usize, balance: i128) {
        let mut a = storage::load_account(&mut self.h, user(i)).unwrap();
        a.perp_wallet_balance = balance;
        storage::save_account(&mut self.h, user(i), a, AccountUpdateReason::Order).unwrap();
        self.h.commit_tx();
    }

    fn send(&mut self, caller: Address, input: &[u8]) -> Sent {
        let n = self.h.logs.len();
        let out = run_perp_dex_call(input, GAS, caller, U256::ZERO, false, &mut self.h).unwrap();
        self.h.commit_tx();
        Sent { out, logs: self.h.logs[n..].to_vec() }
    }

    #[track_caller]
    fn ok(&mut self, caller: Address, input: &[u8]) -> Sent {
        let sent = self.send(caller, input);
        assert!(!sent.out.reverted, "refused: {}", super::test_vault::reason(&sent.out));
        sent
    }

    #[track_caller]
    fn place(&mut self, i: usize, input: &[u8]) -> Id {
        self.ok(user(i), input).out.bytes[..32].try_into().unwrap()
    }

    /// Sets the mark, and marks the market so that the next drain runs the price sweeps on it.
    fn mark(&mut self, mark: u64) {
        storage::save_mark_price(&mut self.h, M, mark).unwrap();
        storage::save_deferred_work(&mut self.h, M, true).unwrap();
        self.h.commit_tx();
    }

    fn halt(&mut self, halted: bool) {
        let status = if halted { 2 } else { 0 };
        self.ok(ADMIN, &setMarketStatusCall { marketId: M, status }.abi_encode());
    }

    fn fifo(&mut self, side: u8, price: u64) -> Vec<Id> {
        match side {
            BUY => storage::load_bid_level(&mut self.h, M, price).unwrap(),
            _ => storage::load_ask_level(&mut self.h, M, price).unwrap(),
        }
    }

    /// The whole book, checked: every id has a live record that rests there, is listed once, and is
    /// counted.
    fn book(&mut self) -> Book {
        let mut book = Book::new();
        let mut seen = BTreeSet::new();
        for side in [BUY, SELL] {
            let prices = match side {
                BUY => storage::load_bid_prices(&mut self.h, M).unwrap(),
                _ => storage::load_ask_prices(&mut self.h, M).unwrap(),
            };
            for price in prices {
                let ids = self.fifo(side, price);
                assert_eq!(self.count(side, price), ids.len() as u64, "side {side} at {price}");
                assert!(!ids.is_empty(), "side {side} at {price}: an empty level is listed");
                for id in &ids {
                    let o = storage::load_order(&mut self.h, id).unwrap().expect("a record");
                    assert_eq!((o.side as u8, o.price, o.trigger_price), (side, price, 0));
                    assert!(matches!(o.status, OrderStatus::Open | OrderStatus::PartiallyFilled));
                    assert!(seen.insert(*id), "an id is listed twice");
                }
                book.insert((side, price), ids);
            }
        }
        book
    }

    fn count(&mut self, side: u8, price: u64) -> u64 {
        match side {
            BUY => storage::load_bid_count(&mut self.h, M, price).unwrap(),
            _ => storage::load_ask_count(&mut self.h, M, price).unwrap(),
        }
    }

    /// Plants a level that is not what its orders say.
    fn plant(&mut self, side: u8, price: u64, count: u64, ids: &[Id]) {
        match side {
            BUY => storage::save_bid_level(&mut self.h, M, price, count, ids).unwrap(),
            _ => storage::save_ask_level(&mut self.h, M, price, count, ids).unwrap(),
        }
        self.h.commit_tx();
    }

    /// What a call writes, in writes.
    fn writes(&mut self, caller: Address, input: &[u8]) -> u64 {
        let n = self.h.perp_write_count();
        self.ok(caller, input);
        self.h.perp_write_count() - n
    }
}

// ── One order ─────────────────────────────────────────────────────────────────

/// The first, a middle, the last and the only order of a level: its id is gone with it, the others
/// keep their order, and nothing but the level, the owner's list, the side totals and the record is
/// written.
#[test]
fn a_cancelled_order_takes_its_id_along() {
    for (side, price) in [(BUY, 9_900), (SELL, 10_100)] {
        let mut w = World::new();
        // An order at another price keeps the account in the market when the others are gone.
        w.place(ACTOR, &order(side, if side == BUY { 9_000 } else { 11_000 }, 1, GTC, 0));
        let rest = order(side, price, 1, GTC, 0);
        let ids: Vec<Id> = (0..5).map(|_| w.place(ACTOR, &rest)).collect();
        for (k, id) in ids.iter().enumerate() {
            let mut w = w.clone();
            assert_eq!(w.writes(user(ACTOR), &cancel(*id)), 4, "the level, once");
            let mut left = ids.clone();
            left.remove(k);
            assert_eq!(w.book()[&(side, price)], left, "side {side}, order {k}");
        }
        for (k, id) in ids.iter().enumerate() {
            w.ok(user(ACTOR), &cancel(*id));
            let left = w.book().remove(&(side, price)).unwrap_or_default();
            assert_eq!(left, ids[k + 1..]);
        }
        assert_eq!((w.fifo(side, price), w.count(side, price)), (vec![], 0), "the level is gone");
        // The view says the same.
        let input = getBookLevelCall { marketId: M, side, price }.abi_encode();
        let out = w.ok(user(OTHER), &input).out;
        assert!(getBookLevelCall::abi_decode_returns(&out.bytes).unwrap().is_empty());
    }
}

/// A removal reads no record but its own orders': with everybody's records cold, the others stay
/// unread, whatever stands around the orders that leave.
#[test]
fn a_removal_reads_no_other_record() {
    let price = 9_900;
    let rest = order(BUY, price, 1, GTC, 0);
    let mut w = World::new();
    let (mut own, mut others) = (Vec::new(), Vec::new());
    for _ in 0..10 {
        others.push(w.place(KEEPER, &rest));
        own.push(w.place(ACTOR, &rest));
    }
    w.h.end_block();
    for (_, decoded) in w.h.committed.values_mut() {
        *decoded = None;
    }
    let batch = own[..3].iter().map(|id| (*id).into()).collect();
    for input in [
        cancel(own[4]),
        modify(own[4], price, 2),
        batchCancelOrdersCall { orderIds: batch }.abi_encode(),
        cancel_all(),
    ] {
        let mut w = w.clone();
        w.ok(user(ACTOR), &input);
        for id in &others {
            assert!(matches!(w.h.live.order(id), Resident::Miss), "another order was read");
        }
        assert!(w.fifo(BUY, price).starts_with(&others[..1]));
    }
}

/// Pairs of a placement and its cancel at a price with one live order leave nothing there, and
/// neither does a match that takes away the live orders in front.
#[test]
fn cancelled_orders_leave_nothing_behind() {
    let price = 10_100;
    let mut w = World::new();
    let keeper = w.place(KEEPER, &order(SELL, price, 1, GTC, 0));
    for _ in 0..200 {
        let id = w.place(CHURN, &order(SELL, price, 1, POST, 0));
        assert_eq!(w.fifo(SELL, price), [keeper, id]);
        w.ok(user(CHURN), &cancel(id));
        assert_eq!(w.fifo(SELL, price), [keeper]);
    }
    // 128 of ACTOR's in front of one of KEEPER's, cancelled orders behind it. ACTOR's own taker
    // cancels its 64 a call and trades nothing; OTHER's fills them.
    for by_fills in [false, true] {
        let mut w = World::new();
        for _ in 0..128 {
            w.place(ACTOR, &order(SELL, price, 1, GTC, 0));
        }
        let last = w.place(KEEPER, &order(SELL, price, 1, GTC, 0));
        for _ in 0..50 {
            let id = w.place(CHURN, &order(SELL, price, 1, GTC, 0));
            w.ok(user(CHURN), &cancel(id));
        }
        for _ in 0..2 {
            let taker = if by_fills { OTHER } else { ACTOR };
            let sent = w.ok(user(taker), &order(BUY, price, 64, IOC, 0));
            assert_eq!(makers(&sent.logs).len(), if by_fills { 64 } else { 0 });
        }
        assert_eq!(w.book(), Book::from([((SELL, price), vec![last])]));
    }
}

/// A match that ends with the last order of a level ends there: the next level it crosses is not
/// written, whatever stands in it.
#[test]
fn a_match_that_ends_with_a_level_leaves_the_next_alone() {
    for (side, taker, near, next) in [(SELL, BUY, 10_100, 10_110), (BUY, SELL, 9_900, 9_890)] {
        let mut w = World::new();
        w.keep(side, near, 3);
        w.keep(side, next, 5);
        w.h.end_block();
        for (quantity, writes_next) in [(3, false), (4, true), (2, false)] {
            let mut w = w.clone();
            w.ok(user(OTHER), &order(taker, next, quantity, IOC, 0));
            assert_eq!(w.fifo(side, next).len() as u64, 8 - quantity.max(3));
            let written: BTreeSet<_> = w.h.end_block().into_iter().map(|(k, _)| k).collect();
            let key = |price| match side {
                BUY => bid_level_key(M, price),
                _ => ask_level_key(M, price),
            };
            assert!(written.contains(&key(near)));
            assert_eq!(written.contains(&key(next)), writes_next, "side {side}, {quantity}");
        }
    }
}

// ── Several orders in one call ────────────────────────────────────────────────

/// All of an account's orders at one price leave in one write of the level: together at the front,
/// in the middle or at the end, mixed with others', and as all of the level.
#[test]
fn a_cancel_all_writes_each_level_once() {
    // How many orders of ACTOR's and KEEPER's rest at the price, in turn.
    let shapes: [&[(usize, usize)]; 7] = [
        &[(ACTOR, 4), (KEEPER, 6)],
        &[(KEEPER, 3), (ACTOR, 4), (KEEPER, 3)],
        &[(KEEPER, 6), (ACTOR, 4)],
        &[(ACTOR, 1), (KEEPER, 1), (ACTOR, 2), (KEEPER, 2), (ACTOR, 1), (KEEPER, 3)],
        &[(KEEPER, 1), (ACTOR, 3), (KEEPER, 1), (ACTOR, 1)],
        &[(ACTOR, 4)],
        &[(ACTOR, 1), (KEEPER, 2)],
    ];
    for side in [BUY, SELL] {
        let at = |k: u64| if side == BUY { 9_900 - 10 * k } else { 10_100 + 10 * k };
        let mut w = World::new();
        let (mut left, mut own, mut emptied) = (Book::new(), 0, 0);
        for (k, shape) in shapes.iter().enumerate() {
            let price = at(k as u64);
            for (who, n) in shape.iter() {
                for _ in 0..*n {
                    let id = w.place(*who, &order(side, price, 1, GTC, 0));
                    if *who == KEEPER {
                        left.entry((side, price)).or_default().push(id);
                    } else {
                        own += 1;
                    }
                }
            }
            emptied += u64::from(!left.contains_key(&(side, price)));
        }
        let writes = w.writes(user(ACTOR), &cancel_all());
        assert_eq!(w.book(), left);
        // The records, the levels, the emptied prices; the list, the best, the totals, and the
        // market index ACTOR leaves.
        assert_eq!(writes, own + shapes.len() as u64 + emptied + 4, "side {side}");
    }
}

/// The taker's margin cover cancels the owner's orders from the far end, the last to arrive first,
/// and takes all of one price out of its level in one write.
#[test]
fn a_margin_cover_writes_each_level_once() {
    // Two prices. ACTOR's 200 at the mark cost $20,000 and leave money for one of the six bids.
    let mut w = World::new();
    let (mut own, mut left) = (Vec::new(), Book::new());
    for price in [9_900, 9_800] {
        for _ in 0..3 {
            own.push(w.place(ACTOR, &order(BUY, price, 10, GTC, 0)));
            let id = w.place(KEEPER, &order(BUY, price, 1, GTC, 0));
            left.entry((BUY, price)).or_default().push(id);
        }
    }
    w.place(OTHER, &order(SELL, MARK, 200, GTC, 0));
    w.wallet(ACTOR, 21_500 * USD);
    let take = order(BUY, MARK, 200, IOC, 0);
    let sent = w.ok(user(ACTOR), &take);
    let cover = CancelReason::TakerMarginCover as u8;
    let want: Vec<(Id, u8)> = own[1..].iter().rev().map(|id| (*id, cover)).collect();
    assert_eq!(cancelled(&sent.logs), want);
    left.get_mut(&(BUY, 9_900)).unwrap().insert(0, own[0]);
    assert_eq!(w.book(), left);

    // One price: three more orders cost three writes each (the record, the owner's list and side
    // totals), and none of the level.
    let writes = [2, 5].map(|n| {
        let mut w = World::new();
        for _ in 0..6 {
            w.place(ACTOR, &order(BUY, 9_900, 10, GTC, 0));
            w.place(KEEPER, &order(BUY, 9_900, 1, GTC, 0));
        }
        w.place(OTHER, &order(SELL, MARK, 200, GTC, 0));
        w.wallet(ACTOR, (20_010 + 990 * (6 - n)) * USD);
        let writes = w.writes(user(ACTOR), &take);
        assert_eq!(w.fifo(BUY, 9_900).len(), 12 - n as usize);
        writes
    });
    assert_eq!(writes[1] - writes[0], 9);
}

/// The reduce-only eviction, the third: ten reduce-only orders at one price, all of which an ordinary
/// order overtakes, cost the level one write.
#[test]
fn an_eviction_writes_each_level_once() {
    let ask = 10_100;
    let writes = [2, 10].map(|n| {
        let mut w = World::new();
        w.place(OTHER, &order(SELL, MARK, 10, GTC, 0));
        w.place(ACTOR, &order(BUY, MARK, 10, IOC, 0));
        let mut left = Vec::new();
        for _ in 0..n {
            w.place(ACTOR, &order(SELL, ask, 10 / n, GTC, RO));
            left.push(w.place(KEEPER, &order(SELL, ask, 1, GTC, 0)));
        }
        let writes = w.writes(user(ACTOR), &order(SELL, ask - 10, 10, GTC, 0));
        assert_eq!(w.fifo(SELL, ask), left);
        writes
    });
    // The record, the owner's list and the side totals of each of the eight more.
    assert_eq!(writes[1] - writes[0], 24);
}

/// Two makers lose their reduce-only asks to fills of one match. `reduce_only`: the prices of each,
/// for five; the mark has left them behind, so the match passes them by and fills an ask far above.
fn two_evictions(w: &mut World, reduce_only: [[u64; 2]; 2]) -> Vec<u8> {
    let (makers, far) = ([ACTOR, CHURN], 14_000);
    for (i, prices) in makers.into_iter().zip(reduce_only) {
        w.place(OTHER, &order(SELL, MARK, 10, GTC, 0));
        w.place(i, &order(BUY, MARK, 10, IOC, 0));
        for price in prices {
            w.place(i, &order(SELL, price, 5, GTC, RO));
        }
        w.place(i, &order(SELL, far, 10, GTC, 0));
    }
    w.mark(far);
    order(BUY, far, 20, IOC, 0)
}

/// … and so are the orders that one match evicts from several makers: a level they share is written
/// once, not once for each.
#[test]
fn a_match_evicts_from_each_level_once() {
    let writes = [10_110, 10_120].map(|other| {
        let mut w = World::new();
        let left = [10_100, 10_110, 10_120]
            .map(|price| ((SELL, price), vec![w.place(KEEPER, &order(SELL, price, 1, GTC, 0))]));
        let take = two_evictions(&mut w, [[10_100, 10_110], [10_100, other]]);
        let sent = w.clone().ok(user(OTHER), &take);
        let shrank = cancelled(&sent.logs);
        assert_eq!(shrank.len(), 4);
        assert!(shrank.iter().all(|c| c.1 == CancelReason::ReduceOnlyWouldOpen as u8));
        let writes = w.writes(user(OTHER), &take);
        assert_eq!(w.book(), Book::from(left));
        writes
    });
    // Two levels, and three.
    assert_eq!(writes[1] - writes[0], 1);
}

/// The prices empty in the order they would if the orders left one by one: the mid price sampled in
/// this second is that after the first of them, with the second maker's order still in the book.
#[test]
fn evictions_empty_the_prices_in_their_order() {
    for (first, second, sampled) in [(10_100, 10_110, 10_110), (10_110, 10_100, 14_010)] {
        let mut w = World::new();
        w.place(KEEPER, &order(SELL, 14_010, 1, GTC, 0));
        let take = two_evictions(&mut w, [[first; 2], [second; 2]]);
        w.h.now += 1;
        w.ok(user(OTHER), &take);
        let window = storage::load_price_basis_window(&mut w.h, M).unwrap();
        assert_eq!((window.last_sample_ts, window.last_mid_price), (T + 1, sampled));
        assert_eq!(storage::load_best_ask(&mut w.h, M).unwrap(), 14_010);
    }
}

// ── Every path that takes an order out ────────────────────────────────────────

/// A call that takes at least one order out of the level (`side`, `price`) and leaves others there.
struct Scene {
    name: &'static str,
    w: World,
    caller: Address,
    input: Vec<u8>,
    side: u8,
    price: u64,
    /// What the removals say in the log; `None` for `modifyOrder`, which ends no order.
    reason: Option<CancelReason>,
}

/// One scene per path. Orders of KEEPER's stand before and behind the ones that leave. `long`: the
/// two walks that take many orders out stop in the level for their budget; else they empty it, which
/// a sweep of every write can afford.
fn scenes(long: bool) -> Vec<Scene> {
    let staged = |side: u8, price: u64, target: Vec<u8>| {
        let mut w = World::new();
        w.keep(side, price, 2);
        let id = w.place(ACTOR, &target);
        w.keep(side, price, 2);
        (w, id)
    };
    let (bid, ask) = (9_900, 10_100);
    let resting = || order(BUY, bid, 3, GTC, 0);
    let actor = user(ACTOR);
    let mut out = Vec::new();
    let mut add = |name, w, caller, input, side, price, reason| {
        out.push(Scene { name, w, caller, input, side, price, reason })
    };
    let by_user = Some(CancelReason::User);

    let (w, id) = staged(BUY, bid, resting());
    add("cancelOrder", w, actor, cancel(id), BUY, bid, by_user);

    let (w, id) = staged(BUY, bid, resting());
    add("cancelOrderSigned", w, user(OTHER), signed_cancel(id), BUY, bid, by_user);

    let (mut w, id) = staged(BUY, bid, resting());
    let more = w.place(ACTOR, &resting());
    let ids = vec![[0x77; 32].into(), more.into(), id.into()];
    let batch = batchCancelOrdersCall { orderIds: ids }.abi_encode();
    add("batchCancelOrders", w, actor, batch, BUY, bid, by_user);

    let (mut w, _) = staged(BUY, bid, resting());
    w.place(ACTOR, &resting());
    w.place(ACTOR, &order(BUY, 9_800, 1, GTC, 0));
    w.place(ACTOR, &order(SELL, ask, 1, GTC, 0));
    add("cancelAllOrders", w, actor, cancel_all(), BUY, bid, by_user);

    let (w, id) = staged(BUY, bid, resting());
    let new = vec![item(BUY, bid, 4)];
    let call = modifyOrdersCall { mode: 0, cancelOrderIds: vec![id.into()], newOrders: new };
    add("modifyOrders", w, actor, call.abi_encode(), BUY, bid, by_user);

    let (w, id) = staged(BUY, bid, resting());
    add("modifyOrder away", w.clone(), actor, modify(id, 9_800, 5), BUY, bid, None);
    add("modifyOrder in place", w, actor, modify(id, bid, 5), BUY, bid, None);

    // ACTOR's taker order at the end of the money: the resting bids go to pay for it.
    let (mut w, _) = staged(BUY, bid, order(BUY, bid, 10, GTC, 0));
    w.place(ACTOR, &order(BUY, bid, 10, GTC, 0));
    w.place(OTHER, &order(SELL, MARK, 200, GTC, 0));
    w.wallet(ACTOR, 20_100 * USD);
    let take = order(BUY, MARK, 200, IOC, 0);
    add("margin cover", w, actor, take, BUY, bid, Some(CancelReason::TakerMarginCover));

    // ACTOR is long 10 and closes 5 of them: the reduce-only order for 10 no longer fits.
    let mut w = World::new();
    w.place(OTHER, &order(SELL, MARK, 10, GTC, 0));
    w.place(ACTOR, &order(BUY, MARK, 10, IOC, 0));
    w.keep(SELL, ask, 2);
    w.place(ACTOR, &order(SELL, ask, 10, GTC, RO));
    w.keep(SELL, ask, 2);
    let mut overtaken = w.clone();
    w.place(OTHER, &order(BUY, MARK, 5, GTC, 0));
    let shrank = Some(CancelReason::ReduceOnlyPositionShrank);
    add("reduce-only", w, actor, order(SELL, MARK, 5, IOC, 0), SELL, ask, shrank);
    // … or an ordinary order of ACTOR's comes to rest at the same price, which counts as ahead of
    // it: the eviction finds that order listed and its record not yet saved.
    let away = overtaken.place(ACTOR, &order(SELL, ask + 10, 1, GTC, 0));
    let reason = Some(CancelReason::ReduceOnlyOvertaken);
    let front = order(SELL, ask, 1, GTC, 0);
    add("reduce-only overtaken", overtaken.clone(), actor, front, SELL, ask, reason);
    add("overtaken by a modify", overtaken, actor, modify(away, ask, 2), SELL, ask, reason);

    // The mark leaves the asks below the band. One pass expires 64 orders.
    let mut w = World::new();
    w.keep(SELL, ask, if long { 70 } else { 6 });
    w.mark(14_000);
    let drain = drainDeferredWorkCall { marketId: M }.abi_encode();
    let band = Some(CancelReason::PriceBandExpiry);
    add("band expiry", w, user(OTHER), drain.clone(), SELL, ask, band);

    // A halted market: 256 orders a call, over two levels, the far one first.
    let mut w = World::new();
    w.keep(SELL, ask, if long { 60 } else { 3 });
    for i in [CHURN, OTHER] {
        for _ in 0..if long { 100 } else { 2 } {
            w.place(i, &order(SELL, ask + 10, 1, GTC, 0));
        }
    }
    w.halt(true);
    let reason = Some(CancelReason::MarketCancel);
    add("cancelMarketOrders", w, ADMIN, cancel_market(), SELL, ask, reason);

    // ACTOR is long at 10x and the price falls by 10 %; OTHER's bid takes the position.
    let mut w = World::new();
    w.ok(actor, &setLeverageCall { marketId: M, leverage: 10 }.abi_encode());
    w.place(OTHER, &order(SELL, MARK, 10, GTC, 0));
    w.place(ACTOR, &order(BUY, MARK, 10, IOC, 0));
    w.keep(BUY, 8_500, 2);
    w.place(ACTOR, &order(BUY, 8_500, 1, GTC, 0));
    w.place(ACTOR, &order(BUY, 8_500, 1, GTC, 0));
    w.keep(BUY, 8_500, 2);
    w.place(OTHER, &order(BUY, 8_990, 50, GTC, 0));
    w.mark(9_000);
    add("liquidation", w, user(OTHER), drain, BUY, 8_500, Some(CancelReason::Liquidation));
    out
}

impl World {
    /// `count` orders of KEEPER's at a level.
    fn keep(&mut self, side: u8, price: u64, count: u64) {
        for _ in 0..count {
            self.place(KEEPER, &order(side, price, 1, GTC, 0));
        }
    }
}

/// Each path leaves the level with the ids it had, in their order, less exactly those of the orders
/// it cancelled; an order that moves is at the end of its new level.
#[test]
fn every_path_takes_the_ids_of_its_orders_out() {
    for s in scenes(true) {
        let (mut w, what) = (s.w, s.name);
        let before = w.book();
        let sent = w.ok(s.caller, &s.input);
        let mut gone = cancelled(&sent.logs);
        let reasons: BTreeSet<u8> = gone.iter().map(|c| c.1).collect();
        assert_eq!(reasons, s.reason.into_iter().map(|r| r as u8).collect(), "{what}");
        let moved = sent.logs.iter().filter_map(|l| OrderModified::decode_log_data(&l.data).ok());
        gone.extend(moved.map(|e| (e.orderId.0, 0)));
        let filled: BTreeSet<Id> = makers(&sent.logs).into_iter().collect();

        let mut want = before;
        for ids in want.values_mut() {
            ids.retain(|id| !gone.iter().any(|g| g.0 == *id) && !filled.contains(id));
        }
        for l in &sent.logs {
            if let Ok(e) = OrderRested::decode_log_data(&l.data) {
                want.entry((e.side, e.price)).or_default().push(e.orderId.0);
            }
        }
        want.retain(|_, ids| !ids.is_empty());
        // The liquidation's close stops inside OTHER's bid.
        if what == "liquidation" {
            want.insert((BUY, 8_990), filled.iter().copied().collect());
        }
        assert!(want.contains_key(&(s.side, s.price)), "{what}: others are left");
        assert_eq!(w.book(), want, "{what}");
    }
}

/// A call that took orders out and is rolled back leaves the exact book: under one checkpoint and
/// under two, in the block that built the level and in the next, where the committed store shares
/// the blob.
#[test]
fn a_removal_rolls_back_exactly_across_nested_checkpoints() {
    // A signed call is no part of this: its spent signature outlives a rollback, by design.
    for s in scenes(true).into_iter().filter(|s| s.name != "cancelOrderSigned") {
        for next_block in [false, true] {
            let what = format!("{}, next block: {next_block}", s.name);
            let mut h = s.w.h.clone();
            if next_block {
                h.end_block();
            }
            let run = |h: &mut InMemoryHost| {
                let out = run_perp_dex_call(&s.input, GAS, s.caller, U256::ZERO, false, h).unwrap();
                assert!(!out.reverted, "{what}");
            };
            let same = |a: &InMemoryHost, b: &InMemoryHost| {
                assert_eq!(a.clone().end_block(), b.clone().end_block(), "{what}: the delta");
                assert!(a.live.resident_disagreements(&b.live).is_empty(), "{what}: the caches");
                assert_eq!(a.logs, b.logs, "{what}");
            };
            let start = h.clone();
            let outer = h.checkpoint();
            // Something of the same transaction at the same level, before the inner checkpoint.
            let rest = order(s.side, s.price, 1, GTC, 0);
            let _ = run_perp_dex_call(&rest, GAS, user(OTHER), U256::ZERO, false, &mut h).unwrap();
            let mid = h.clone();
            let inner = h.checkpoint();
            run(&mut h);
            h.checkpoint_revert(inner);
            same(&h, &mid);
            run(&mut h);
            h.checkpoint_revert(outer);
            same(&h, &start);
            let mut fresh = start.clone();
            run(&mut h);
            run(&mut fresh);
            same(&h, &fresh);
        }
    }
}

/// A fault after every write, and at every read, of a call that takes orders out: a rejected call
/// leaves the state it found, the FIFO included, a faulted expiry is skipped alone, and a storage
/// fault is never absorbed.
#[cfg(feature = "fault-inject")]
#[test]
fn fault_sweep_every_removal() {
    use super::fault_sweep::{maybe_sweep, Sweeping};
    let _lock = crate::trading::tests::lock_tripwire_counter();
    for s in scenes(false) {
        let mut cold = s.w.h.clone();
        cold.end_block();
        for h in [&s.w.h, &cold] {
            let sweeping = Sweeping::start(1);
            maybe_sweep(h, s.caller, &s.input, GAS);
            let writes = sweeping.finish();
            assert!(writes.rejects + writes.absorbed.expiry_skip > 0, "{}: {writes:?}", s.name);
            assert!(writes.fatals > 0, "{}: {writes:?}", s.name);
        }
        let sweeping = Sweeping::start_reads(1);
        maybe_sweep(&cold, s.caller, &s.input, GAS);
        let reads = sweeping.finish();
        assert!(reads.read_trips > 0, "{}: {reads:?}", s.name);
    }
}

/// One faulted expiry in the middle of a level is skipped alone: its id stays where it was, and
/// every order around it is gone.
#[test]
fn a_skipped_expiry_keeps_its_place() {
    let _lock = crate::trading::tests::lock_tripwire_counter();
    let _allow = crate::sweep_skip::allow_sweep_skip();
    let price = 10_100;
    let mut w = World::new();
    w.keep(SELL, price, 3);
    // Its owner's list does not hold it: its cancel fails after the level was written.
    let faulty = w.place(ACTOR, &order(SELL, price, 1, GTC, 0));
    w.keep(SELL, price, 3);
    let behind = w.place(OTHER, &order(SELL, 10_200, 1, GTC, 0));
    storage::save_sell_orders(&mut w.h, user(ACTOR), M, &VecDeque::new()).unwrap();
    w.mark(14_000);
    let drain = drainDeferredWorkCall { marketId: M }.abi_encode();
    let sent = w.ok(user(OTHER), &drain);
    assert_eq!(cancelled(&sent.logs).len(), 7);
    assert_eq!(cancelled(&sent.logs)[6].0, behind);
    assert_eq!((w.fifo(SELL, price), w.count(SELL, price)), (vec![faulty], 1));
}

// ── A level that breaks the rule ──────────────────────────────────────────────

/// The level does not list an order that leaves it: the call goes through all the same, the count goes
/// down for that order, and what is listed goes. (A test must plant that on purpose.)
#[test]
fn an_unlisted_order_can_leave() {
    let _planted = allow_faults();
    let price = 9_900;
    let rest = order(BUY, price, 1, GTC, 0);
    let mut w = World::new();
    let mut own = Vec::new();
    let mut others = Vec::new();
    for _ in 0..3 {
        own.push(w.place(ACTOR, &rest));
        others.push(w.place(KEEPER, &rest));
    }
    // One of ACTOR's three is not listed, but counted.
    let listed: Vec<Id> = w.fifo(BUY, price).into_iter().filter(|id| *id != own[1]).collect();
    w.plant(BUY, price, 6, &listed);
    let left = |but: &[Id]| -> Vec<Id> {
        listed.iter().copied().filter(|id| !but.contains(id)).collect()
    };
    let batch = batchCancelOrdersCall { orderIds: own.iter().map(|id| (*id).into()).collect() };
    let to_9_800 = Book::from([((BUY, 9_800), vec![own[1]])]);
    for (input, gone, moved) in [
        (cancel(own[1]), &own[1..2], None),
        (cancel(own[0]), &own[..1], None),
        (batch.abi_encode(), &own[..], None),
        (cancel_all(), &own[..], None),
        (modify(own[1], 9_800, 1), &own[1..2], Some(to_9_800)),
    ] {
        let mut w = w.clone();
        w.ok(user(ACTOR), &input);
        assert_eq!(w.fifo(BUY, price), left(gone));
        assert_eq!(w.count(BUY, price), 6 - gone.len() as u64);
        assert_eq!(w.fifo(BUY, 9_800), moved.map_or(vec![], |b| b[&(BUY, 9_800)].clone()));
    }
    // The last count goes with the unlisted order, and with it the level, whatever it lists.
    let mut w2 = w.clone();
    w2.plant(BUY, price, 1, &others);
    w2.ok(user(ACTOR), &cancel(own[1]));
    assert_eq!((w2.fifo(BUY, price), w2.count(BUY, price)), (vec![], 0));
    assert!(storage::load_bid_prices(&mut w2.h, M).unwrap().is_empty());
}

/// The checks of `storage::level_check` see each planted fault, in this build profile as in the
/// other, unless a test allows it.
#[test]
fn a_planted_fault_is_noticed() {
    let price = 9_900;
    let rest = order(BUY, price, 1, GTC, 0);
    let mut w = World::new();
    let (a, b) = (w.place(ACTOR, &rest), w.place(KEEPER, &rest));
    let stranger = w.place(KEEPER, &order(BUY, 9_800, 1, GTC, 0));
    let panics = |w: &World, input: &[u8]| {
        let mut w = w.clone();
        let run = std::panic::AssertUnwindSafe(|| drop(w.send(user(ACTOR), input)));
        *std::panic::catch_unwind(run).expect_err("noticed").downcast::<String>().unwrap()
    };
    let planted = |count: u64, ids: &[Id]| {
        let mut w = w.clone();
        w.plant(BUY, price, count, ids);
        w
    };
    // The order that leaves is not listed.
    assert!(panics(&planted(2, &[b]), &cancel(a)).contains("does not list"));
    assert!(panics(&planted(2, &[b]), &cancel_all()).contains("does not list"));
    // The level a call leaves counts too many, lists an id twice, a stranger, or a dead one.
    assert!(panics(&planted(3, &[a, b]), &cancel(a)).contains("the count and the FIFO"));
    assert!(panics(&planted(3, &[a, b, b]), &cancel(a)).contains("twice"));
    assert!(panics(&planted(3, &[a, b, stranger]), &cancel(a)).contains("does not rest there"));
    let mut dead = planted(3, &[a, b, stranger]);
    storage::delete_order(&mut dead.h, &stranger).unwrap();
    assert!(panics(&dead, &cancel(a)).contains("does not rest there"));
    // … and so with the guard, no panic.
    let _planted = allow_faults();
    planted(3, &[a, b, b]).ok(user(ACTOR), &cancel(a));
}

/// An id without a live record is skipped by the match, the FOK check and the expiry, and a match that
/// passes it drops it and counts what is left. The count can include such ids, which is what a lost
/// record leaves, or not. `cancelMarketOrders` refuses a market with a level that still counts one
/// when its live orders are gone.
#[test]
fn an_id_without_a_record_goes_with_the_next_match() {
    let _planted = allow_faults();
    let _lock = crate::trading::tests::lock_tripwire_counter();
    let price = 10_100;
    let mut w = World::new();
    w.keep(SELL, price, 3);
    let live = w.fifo(SELL, price);
    let ghost = |k: u8| [k; 32];
    let ids = [ghost(1), live[0], ghost(2), ghost(3), live[1], live[2], ghost(4)];
    let level = |w: &mut World| (w.fifo(SELL, price), w.count(SELL, price));
    let take = |w: &mut World, quantity, tif| {
        makers(&w.ok(user(OTHER), &order(BUY, price, quantity, tif, 0)).logs)
    };
    let gone = |w: &mut World| {
        assert_eq!(level(w), (vec![], 0));
        assert!(storage::load_ask_prices(&mut w.h, M).unwrap().is_empty());
        assert_eq!(storage::load_best_ask(&mut w.h, M).unwrap(), 0);
    };
    for counted in [false, true] {
        let mut w = w.clone();
        w.plant(SELL, price, if counted { 7 } else { 3 }, &ids);

        let mut all = w.clone();
        assert_eq!(take(&mut all, 4, IOC), live);
        gone(&mut all);
        // One that stops inside the level drops what it passed; the next one takes the rest along.
        for (quantity, tif, left) in [(1, IOC, 2..), (3, IOC, 6..), (3, FOK, 6..)] {
            let mut w = w.clone();
            assert_eq!(take(&mut w, quantity, tif), live[..quantity as usize]);
            assert_eq!(level(&mut w), (ids[left.clone()].to_vec(), ids[left].len() as u64));
            take(&mut w, 4, IOC);
            gone(&mut w);
        }

        let mut expired = w.clone();
        expired.mark(14_000);
        let sent = expired.ok(user(OTHER), &drainDeferredWorkCall { marketId: M }.abi_encode());
        assert_eq!(cancelled(&sent.logs).iter().map(|c| c.0).collect::<Vec<_>>(), live);
        if counted {
            assert_eq!(level(&mut expired), ([1, 2, 3, 4].map(ghost).to_vec(), 4));
            expired.mark(MARK);
            assert!(take(&mut expired, 1, IOC).is_empty());
        }
        gone(&mut expired);

        w.halt(true);
        let _reverts = crate::call::allow_backstop();
        let sent = w.send(ADMIN, &cancel_market());
        assert_eq!(sent.out.reverted, counted);
        if counted {
            assert!(super::test_vault::reason(&sent.out).contains("keeps a live count"));
            assert_eq!(level(&mut w), (ids.to_vec(), 7));
        } else {
            assert_eq!(cancelled(&sent.logs).iter().map(|c| c.0).collect::<Vec<_>>(), live);
            gone(&mut w);
        }
    }
}

/// An order whose level is gone altogether can still leave: there is nothing to take it out of, and
/// the best price, which is worse than the order's, is right.
#[test]
fn an_order_without_a_level_can_leave() {
    let _planted = allow_faults();
    for (side, price, other) in [(BUY, 9_900, 9_800), (SELL, 10_100, 10_200)] {
        let mut w = World::new();
        let rest = order(side, price, 1, GTC, 0);
        let (a, b) = (w.place(ACTOR, &rest), w.place(ACTOR, &rest));
        // Two live orders and a count of one: the first to leave takes the level along.
        w.plant(side, price, 1, &[a, b]);
        w.ok(user(ACTOR), &cancel(a));
        assert_eq!((w.fifo(side, price), w.count(side, price)), (vec![], 0));
        for worse in [false, true] {
            let mut w = w.clone();
            let mut left = Book::new();
            if worse {
                left.insert((side, other), vec![w.place(KEEPER, &order(side, other, 1, GTC, 0))]);
            }
            for (input, moved) in [(cancel(b), None), (modify(b, other, 1), Some(b))] {
                let (mut w, mut left) = (w.clone(), left.clone());
                w.ok(user(ACTOR), &input);
                if let Some(id) = moved {
                    left.entry((side, other)).or_default().push(id);
                }
                assert_eq!(w.book(), left, "side {side}");
            }
        }
    }
}

// ── Random books ──────────────────────────────────────────────────────────────

/// SplitMix64.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        (z ^ (z >> 31)) % n
    }
    fn pick<T: Copy>(&mut self, xs: &[T]) -> T {
        xs[self.below(xs.len() as u64) as usize]
    }
}

/// The book as the events alone tell it: an order rests at the back of its level, and leaves it when
/// it is cancelled, modified or filled up.
#[derive(Default)]
struct Told {
    book: Book,
    /// Where each order rests, and what it has left.
    orders: BTreeMap<Id, ((u8, u64), u64)>,
}

impl Told {
    fn leaves(&mut self, id: &Id) -> bool {
        let Some((at, _)) = self.orders.remove(id) else { return false };
        let ids = self.book.get_mut(&at).unwrap();
        ids.retain(|i| i != id);
        if ids.is_empty() {
            self.book.remove(&at);
        }
        true
    }

    /// Every maker is the first of its level when it fills.
    fn hear(&mut self, logs: &[Log], at: &str) {
        for l in logs {
            if let Ok(e) = OrderRested::decode_log_data(&l.data) {
                let place = (e.side, e.price);
                self.book.entry(place).or_default().push(e.orderId.0);
                assert!(self.orders.insert(e.orderId.0, (place, e.quantity)).is_none(), "{at}");
            } else if let Ok(e) = OrderCancelled::decode_log_data(&l.data) {
                assert!(self.leaves(&e.orderId.0), "{at}: a cancel of an order that did not rest");
            } else if let Ok(e) = OrderModified::decode_log_data(&l.data) {
                assert!(self.leaves(&e.orderId.0), "{at}: a move of an order that did not rest");
            } else if let Ok(t) = Trade::decode_log_data(&l.data) {
                let maker = t.makerOrderId.0;
                let (place, left) = self.orders.get_mut(&maker).unwrap();
                assert_eq!(self.book[place][0], maker, "{at}: a maker fills out of turn");
                *left -= t.quantity;
                if *left == 0 {
                    self.leaves(&maker);
                }
            }
        }
    }
}

/// Random calls of every kind on a book of a few prices. After every call the levels list what the
/// events say, in that order, and every maker filled in its turn.
#[test]
fn random_books_list_what_the_events_say() {
    let mut reasons: BTreeMap<u8, u32> = BTreeMap::new();
    let (mut trades, mut moved, mut deepest) = (0, 0, 0);
    for seed in 1..=8 {
        let mut rng = Rng(seed);
        let mut w = World::new();
        let mut told = Told::default();
        let mut mark = MARK;
        let mut ids: Vec<(usize, Id)> = Vec::new();
        for i in 1..USERS {
            w.ok(user(i), &setLeverageCall { marketId: M, leverage: 20 }.abi_encode());
            // Three thin accounts, so that some run out of margin.
            if i <= 3 {
                w.wallet(i, 150 * USD);
            }
        }
        for step in 0..4_000 {
            let i = 1 + rng.below(USERS as u64 - 1) as usize;
            let near = |rng: &mut Rng| (mark / 10 - 3 + rng.below(6)) * 10;
            let last = &ids[ids.len().saturating_sub(60)..];
            let recent = (!last.is_empty()).then(|| rng.pick(last));
            let (caller, input) = match (rng.below(100), recent) {
                // For a little more than the money at hand: the resting orders have to pay for it.
                (0..=7, _) if i <= 3 => {
                    let free = derived_available_balance(&mut w.h, user(i)).unwrap().max(0);
                    let each = i128::from(mark) * 10_000 / 20;
                    let quantity = (free / each) as u64 + 1 + rng.below(3);
                    (user(i), order(rng.below(2) as u8, 0, quantity, IOC, 0))
                }
                (0..=53, _) | (_, None) => {
                    let tif = rng.pick(&[GTC, GTC, GTC, GTC, IOC, FOK, POST, POST]);
                    let price = if tif == IOC && rng.below(2) == 0 { 0 } else { near(&mut rng) };
                    let stp = (rng.below(3) as u8) << 2;
                    let position = storage::load_position(&mut w.h, user(i), M).unwrap().amount;
                    // Some reduce-only, for a part of the position; some large.
                    let (side, quantity, flags) = match rng.below(8) {
                        0 | 1 if position != 0 => {
                            let part = 1 + rng.below(position.unsigned_abs());
                            (if position > 0 { SELL } else { BUY }, part, stp | RO)
                        }
                        2 => (rng.below(2) as u8, 10 + rng.below(12), stp),
                        _ => (rng.below(2) as u8, 1 + rng.below(9), stp),
                    };
                    (user(i), order(side, price, quantity, tif, flags))
                }
                (54..=69, Some((owner, id))) => (user(owner), cancel(id)),
                (70..=74, Some((owner, _))) => {
                    let of_owner = ids.iter().rev().filter(|x| x.0 == owner);
                    let ids = of_owner.take(4).map(|x| x.1.into()).collect();
                    (user(owner), batchCancelOrdersCall { orderIds: ids }.abi_encode())
                }
                (75..=77, _) => (user(i), cancel_all()),
                (78..=86, Some((owner, id))) => {
                    (user(owner), modify(id, near(&mut rng), 1 + rng.below(12)))
                }
                (87..=90, Some((owner, id))) => {
                    let new = item(rng.below(2) as u8, near(&mut rng), 1 + rng.below(9));
                    let mode = rng.below(3) as u8;
                    let call = modifyOrdersCall {
                        mode,
                        cancelOrderIds: vec![id.into()],
                        newOrders: vec![new],
                    };
                    (user(owner), call.abi_encode())
                }
                (91..=96, _) => {
                    // Small steps liquidate at this leverage; a gap leaves the book out of band.
                    let far = [mark * 3 / 4, mark * 5 / 4][rng.below(2) as usize];
                    let step = mark - mark / 30 + rng.below(mark / 15);
                    let next = if rng.below(5) == 0 { far } else { step };
                    mark = next.clamp(5_000, 20_000) / 10 * 10;
                    w.mark(mark);
                    (user(0), drainDeferredWorkCall { marketId: M }.abi_encode())
                }
                (97, _) if rng.below(3) == 0 => {
                    w.halt(true);
                    (ADMIN, cancel_market())
                }
                _ => {
                    w.h.end_block();
                    for i in 1..=3 {
                        let thin = storage::load_account(&mut w.h, user(i)).unwrap();
                        if thin.perp_wallet_balance < 50 * USD {
                            w.wallet(i, 150 * USD);
                        }
                    }
                    continue;
                }
            };
            let sent = w.send(caller, &input);
            let at = format!("seed {seed}, step {step}");
            told.hear(&sent.logs, &at);
            assert_eq!(w.book(), told.book, "{at}");
            deepest = deepest.max(told.book.values().map(Vec::len).max().unwrap_or(0));
            if caller == ADMIN {
                w.halt(false);
            }
            if !sent.out.reverted && input[..4] == placeOrderCall::SELECTOR {
                let who = (0..USERS).find(|i| user(*i) == caller).unwrap();
                ids.push((who, sent.out.bytes[..32].try_into().unwrap()));
            }
            trades += makers(&sent.logs).len();
            moved += u32::from(!sent.out.reverted && input[..4] == modifyOrderCall::SELECTOR);
            for (_, reason) in cancelled(&sent.logs) {
                *reasons.entry(reason).or_default() += 1;
            }
        }
    }
    assert!(trades > 4_000 && moved > 100 && deepest > 5, "{trades}, {moved}, {deepest}");
    for reason in [
        CancelReason::User,
        CancelReason::TakerMarginCover,
        CancelReason::Liquidation,
        CancelReason::PriceBandExpiry,
        CancelReason::ReduceOnlyPositionShrank,
        CancelReason::ReduceOnlyWouldOpen,
        CancelReason::ReduceOnlyOvertaken,
        CancelReason::SelfTradePrevention,
        CancelReason::MarketCancel,
    ] {
        let n = reasons.get(&(reason as u8)).copied().unwrap_or(0);
        assert!(n >= 5, "{reason:?}: {reasons:?}");
    }
}
