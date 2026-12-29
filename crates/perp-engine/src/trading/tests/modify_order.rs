//! `modifyOrder` / `modifyOrderSigned` (v47, `docs/perpdex-v47-modify-order-spec.md`), written with
//! the implementation. Everything goes through the call shell on the standalone host, one
//! transaction per call, so the undo backstop's strict check and the log guards watch every call;
//! after each one [`World::check`] holds the book to its invariants, the FIFO rule first of all: a
//! live order's id is in exactly one level, once, and the level is the order's own.
//!
//! Prices are in cents (tick 10), quantities whole contracts, fees zero, leverage 1, every position
//! isolated unless a test says crossed.

use std::collections::{BTreeMap, BTreeSet};

use super::batch_cancel::revert_reason;
use super::*;
use crate::account::signing::{put, write_signed_header};
use crate::host::InMemoryHost;
use crate::interface::IPerpDex::{
    asSubAccountCall, cancelAllOrdersCall, cancelMarketOrdersCall, createSubAccountCall,
    drainDeferredWorkCall, internalTransferCall, modifyOrderCall, modifyOrderSignedCall,
    placeOrderWithTpslCall, setMarketMinNotionalCall, setMarketStatusCall, IPerpDexEvents,
};
use crate::types::{attached_leg_ids, Order, OrderEntry, Side};
use alloy_sol_types::SolEventInterface;
use ed25519_dalek::{Signer, SigningKey};
use perp_core::keys::is_replay_guard_key;
use primitives::{Log, B256};

type Id = [u8; 32];

const DAVE: Address = address!("4444444444444444444444444444444444444444");
const USERS: [Address; 4] = [ALICE, BOB, CAROL, DAVE];
const GAS: u64 = 30_000_000;
const T: u64 = 1_700_000_000;
/// The mark, $100; the band is ±20 %.
const MARK: u64 = 10_000;
const MAX_QTY: u64 = 1_000;
/// ALICE's wallet, $20,000; the others hold far more than they need.
const ALICE_WALLET: i128 = 20_000_000_000;
const RICH: i128 = 1_000_000_000_000;
/// Where the order under test rests, below the mark, and its take-profit and stop-loss.
const AT: u64 = 9_900;
const TP: u64 = 10_500;
const SL: u64 = 9_000;

const BUY: u8 = 0;
const SELL: u8 = 1;
const GTC: u8 = 0;
const IOC: u8 = 1;
const POST: u8 = 3;
const RO: u8 = 1;
const EXPIRE_TAKER: u8 = 1 << 2;

/// `modifyOrder`'s arguments; `tp` / `sl` are `None` when their mode bit is not set.
#[derive(Clone, Copy, Debug)]
struct Terms {
    price: u64,
    total: u64,
    tp: Option<u64>,
    sl: Option<u64>,
}

fn to(price: u64, total: u64) -> Terms {
    Terms { price, total, tp: None, sl: None }
}

impl Terms {
    fn tp(self, tp: u64) -> Self {
        Self { tp: Some(tp), ..self }
    }
    fn sl(self, sl: u64) -> Self {
        Self { sl: Some(sl), ..self }
    }
    fn mode(self) -> u8 {
        u8::from(self.tp.is_some()) | u8::from(self.sl.is_some()) << 1
    }
    fn input(self, id: Id) -> Vec<u8> {
        modifyOrderCall {
            orderId: id.into(),
            price: self.price,
            totalQuantity: self.total,
            tpslMode: self.mode(),
            tpTriggerPrice: self.tp.unwrap_or(0),
            slTriggerPrice: self.sl.unwrap_or(0),
        }
        .abi_encode()
    }
}

fn key() -> SigningKey {
    SigningKey::from_bytes(&[0x5a; 32])
}

/// `modifyOrderSigned` for ALICE; `raw` is the call as the arguments stand, whatever they are.
fn signed(raw: &modifyOrderCall, recv: u64) -> Vec<u8> {
    let mut msg = [0u8; 134];
    let mut c = write_signed_header(&mut msg, b"perpdex_v1_single_modify", TEST_CHAIN_ID);
    c = put(&mut msg, c, ALICE.as_slice());
    c = put(&mut msg, c, raw.orderId.as_slice());
    c = put(&mut msg, c, &raw.price.to_be_bytes());
    c = put(&mut msg, c, &raw.totalQuantity.to_be_bytes());
    c = put(&mut msg, c, &[raw.tpslMode]);
    c = put(&mut msg, c, &raw.tpTriggerPrice.to_be_bytes());
    c = put(&mut msg, c, &raw.slTriggerPrice.to_be_bytes());
    c = put(&mut msg, c, &T.to_be_bytes());
    c = put(&mut msg, c, &recv.to_be_bytes());
    c = put(&mut msg, c, &[0]);
    assert_eq!(c, msg.len());
    modifyOrderSignedCall {
        account: ALICE,
        orderId: raw.orderId,
        price: raw.price,
        totalQuantity: raw.totalQuantity,
        tpslMode: raw.tpslMode,
        tpTriggerPrice: raw.tpTriggerPrice,
        slTriggerPrice: raw.slTriggerPrice,
        timestamp: T,
        recvWindow: recv,
        keyId: 0,
        signature: key().sign(&msg).to_bytes().to_vec().into(),
    }
    .abi_encode()
}

/// A limit order, or a market order at price 0.
fn plain(side: u8, price: u64, quantity: u64, tif: u8, flags: u8) -> Vec<u8> {
    placeOrderCall {
        marketId: MARKET_ID,
        side,
        price,
        quantity,
        orderType: u8::from(price == 0),
        tif,
        clientOrderId: FixedBytes([7; 16]),
        flags,
    }
    .abi_encode()
}

/// A GTC limit order with TP/SL.
fn entry(side: u8, price: u64, quantity: u64, tif: u8, flags: u8, [tp, sl]: [u64; 2]) -> Vec<u8> {
    placeOrderWithTpslCall {
        marketId: MARKET_ID,
        side,
        price,
        quantity,
        orderType: 0,
        tif,
        clientOrderId: FixedBytes([7; 16]),
        flags,
        tpTriggerPrice: tp,
        slTriggerPrice: sl,
    }
    .abi_encode()
}

fn cancel_all() -> Vec<u8> {
    cancelAllOrdersCall { marketId: MARKET_ID }.abi_encode()
}

/// The log stream as one short line per order event: `"<user> <what> …"`, and the trades.
fn trace(logs: &[Log]) -> Vec<String> {
    use IPerpDexEvents as E;
    let who = |u: Address| {
        USERS.iter().position(|x| *x == u).map_or('x', |i| (b'a' + i as u8) as char)
    };
    logs.iter()
        .filter_map(|l| {
            Some(match IPerpDexEvents::decode_raw_log(l.data.topics(), &l.data.data).unwrap() {
                E::OrderPlaced(e) => format!("{} placed {} @ {}", who(e.user), e.quantity, e.price),
                E::OrderModified(e) => format!(
                    "{} modified {}/{} @ {}",
                    who(e.user),
                    e.filledQuantity,
                    e.quantity,
                    e.price
                ),
                E::OrderRested(e) => {
                    assert_eq!(e.clientOrderId.is_zero(), logs_hold_a_modify(logs, e.orderId.0));
                    format!("{} rested {} @ {}", who(e.user), e.quantity, e.price)
                }
                E::OrderCancelled(e) => format!("{} cancelled ({})", who(e.user), e.reason),
                E::OrderExpired(e) => format!(
                    "{} expired {}+{} ({})",
                    who(e.user),
                    e.filledQuantity,
                    e.expiredQuantity,
                    e.reason
                ),
                E::OrderTpslAttached(e) => {
                    format!("{} attached {}/{}", who(e.user), e.tpTriggerPrice, e.slTriggerPrice)
                }
                E::OrderTpslResolved(e) => {
                    format!("{} resolved {} ({})", who(e.user), e.quantity, e.outcome)
                }
                E::AlgoOrderPlaced(e) => {
                    format!("{} leg {} @ {}", who(e.user), e.quantity, e.triggerPrice)
                }
                E::Trade(e) => format!("trade {} @ {}", e.quantity, e.price),
                _ => return None,
            })
        })
        .collect()
}

/// The order `id` was modified in this call: its client id is not known to it.
fn logs_hold_a_modify(logs: &[Log], id: Id) -> bool {
    logs.iter().any(|l| {
        matches!(
            IPerpDexEvents::decode_raw_log(l.data.topics(), &l.data.data).unwrap(),
            IPerpDexEvents::OrderModified(e) if e.orderId.0 == id
        )
    })
}

/// The block's net perp delta so far, without the replay guard's sticky keys.
fn delta(h: &InMemoryHost) -> BTreeMap<B256, Vec<u8>> {
    let delta = h.clone().end_block();
    delta
        .into_iter()
        .filter(|(k, _)| !is_replay_guard_key(k))
        .map(|(k, e)| (k, e.bytes))
        .collect()
}

#[derive(Clone)]
struct World {
    h: InMemoryHost,
}

impl World {
    fn new() -> Self {
        crate::margin::margin_type::test_gate::isolated_by_default();
        Self::crossed()
    }

    /// [`Self::new`] with the engine's own default, every position crossed (in a test that has not
    /// called `new` before: that one's choice holds for the whole test).
    fn crossed() -> Self {
        let mut h = InMemoryHost::new(T).with_chain_id(TEST_CHAIN_ID);
        storage::save_admin(&mut h, ADMIN).unwrap();
        storage::save_oracle(&mut h, ADMIN).unwrap();
        let market = Market {
            market_id: MARKET_ID,
            base_decimals: 0,
            price_decimals: 2,
            tick_size: 10,
            step_size: 1,
            min_quantity: 1,
            max_quantity: MAX_QTY,
            max_price: 1_000_000,
            price_update_interval: 15,
            status: 0,
            funding_interval: 0,
            interest_rate: 0,
            liquidation_fee_rate_bps: 0,
            price_band_bps: 2_000,
            mark_price: MARK,
            tiers: MarginTiers::default(),
            basis_mode: 0,
            deferred_work: 0,
            cumulative_funding_index: 0,
            maker_fee_ppm: 0,
            taker_fee_ppm: 0,
            min_notional: 0,
            mark_ts: 0,
        };
        crate::tests::save_live_market(&mut h, &market).unwrap();
        for u in USERS {
            let mut a = storage::load_account(&mut h, u).unwrap();
            a.perp_wallet_balance = if u == ALICE { ALICE_WALLET } else { RICH };
            storage::save_account(&mut h, u, a, crate::types::AccountUpdateReason::Order).unwrap();
        }
        let key = crate::types::ApiKey::legacy(key().verifying_key().to_bytes(), 0);
        storage::save_api_key(&mut h, ALICE, 0, key).unwrap();
        h.end_block();
        Self { h }
    }

    /// One transaction through the shell; the return data and the trace, or the refusal.
    fn send(&mut self, user: Address, input: &[u8]) -> Result<(Vec<u8>, Vec<String>), String> {
        let n = self.h.logs.len();
        let out = run_perp_dex_call(input, GAS, user, U256::ZERO, false, &mut self.h).unwrap();
        self.h.commit_tx();
        self.check();
        let logs = &self.h.logs[n..];
        if out.reverted {
            assert!(logs.is_empty(), "a refused call logged");
            return Err(revert_reason(&out));
        }
        Ok((out.bytes.to_vec(), trace(logs)))
    }

    #[track_caller]
    fn ok(&mut self, user: Address, input: &[u8]) -> Vec<String> {
        self.send(user, input).unwrap_or_else(|e| panic!("refused: {e}")).1
    }

    /// Places an order and returns its id.
    #[track_caller]
    fn place(&mut self, user: Address, input: &[u8]) -> Id {
        self.send(user, input).unwrap_or_else(|e| panic!("refused: {e}")).0[..32]
            .try_into()
            .unwrap()
    }

    /// ALICE modifies `id`.
    #[track_caller]
    fn modify(&mut self, id: Id, terms: Terms) -> Vec<String> {
        self.ok(ALICE, &terms.input(id))
    }

    /// ALICE opens a position and closes it, so that her next one is her second.
    fn round_trip(&mut self) {
        self.place(BOB, &plain(SELL, MARK, 1, GTC, 0));
        self.ok(ALICE, &plain(BUY, MARK, 1, IOC, 0));
        self.place(BOB, &plain(BUY, MARK, 1, GTC, 0));
        self.ok(ALICE, &plain(SELL, MARK, 1, IOC, 0));
        assert_eq!(self.amount(ALICE), 0);
    }

    /// Sets the market's trading status.
    fn status(&mut self, status: u8) {
        self.ok(ADMIN, &setMarketStatusCall { marketId: MARKET_ID, status }.abi_encode());
    }

    fn order(&mut self, id: Id) -> Option<Order> {
        storage::load_order(&mut self.h, &id).unwrap()
    }

    /// `(filled, total, price)` of a live order.
    fn shape(&mut self, id: Id) -> (u64, u64, u64) {
        let o = self.order(id).expect("the order is live");
        (o.filled, o.quantity, o.price)
    }

    fn fifo(&mut self, side: u8, price: u64) -> Vec<Id> {
        match side {
            BUY => storage::load_bid_level(&mut self.h, MARKET_ID, price).unwrap(),
            _ => storage::load_ask_level(&mut self.h, MARKET_ID, price).unwrap(),
        }
    }

    fn best(&mut self) -> (u64, u64) {
        let hot = storage::load_market_hot(&mut self.h, MARKET_ID).unwrap();
        (hot.best_bid, hot.best_ask)
    }

    fn amount(&mut self, user: Address) -> i64 {
        storage::load_position(&mut self.h, user, MARKET_ID).unwrap().amount
    }

    fn entries(&mut self, user: Address, side: Side) -> Vec<OrderEntry> {
        let h = &mut self.h;
        match side {
            Side::Buy => storage::load_buy_orders(h, user, MARKET_ID).unwrap().into(),
            Side::Sell => storage::load_sell_orders(h, user, MARKET_ID).unwrap().into(),
        }
    }

    /// `user`'s conditional orders as `(trigger, quantity)`, in list order.
    fn legs(&mut self, user: Address) -> Vec<(u64, u64)> {
        let ids = storage::load_user_algo_orders(&mut self.h, user, MARKET_ID).unwrap();
        ids.into_iter()
            .map(|id| self.order(id).unwrap())
            .map(|o| (o.trigger_price, o.quantity))
            .collect()
    }

    /// The book's invariants.
    fn check(&mut self) {
        let mut resting: BTreeMap<Id, (Side, u64)> = BTreeMap::new();
        for side in [Side::Buy, Side::Sell] {
            let h = &mut self.h;
            let prices = match side {
                Side::Buy => storage::load_bid_prices(h, MARKET_ID).unwrap(),
                Side::Sell => storage::load_ask_prices(h, MARKET_ID).unwrap(),
            };
            let best = match side {
                Side::Buy => prices.last(),
                Side::Sell => prices.first(),
            };
            let (bid, ask) = self.best();
            let cached = if side == Side::Buy { bid } else { ask };
            assert_eq!(cached, best.copied().unwrap_or(0), "{side:?}: the cached best");
            for price in prices {
                let level = match side {
                    Side::Buy => storage::load_bid_level_arc(&mut self.h, MARKET_ID, price),
                    Side::Sell => storage::load_ask_level_arc(&mut self.h, MARKET_ID, price),
                }
                .unwrap();
                let mut live = 0;
                for id in &level.ids {
                    // A dead id is one without a record.
                    let Some(o) = self.order(*id) else { continue };
                    assert_eq!((o.side, o.price), (side, price), "a level lists a live stranger");
                    assert!(resting.insert(*id, (side, price)).is_none(), "an id is listed twice");
                    live += 1;
                }
                assert!(live > 0, "{side:?} {price}: an empty level is listed");
                assert_eq!(live, level.count, "{side:?} {price}: the live count");
            }
        }
        for user in USERS {
            let mut reserved = 0;
            for side in [Side::Buy, Side::Sell] {
                for e in self.entries(user, side) {
                    let o = self.order(e.order_id).expect("an entry has its order");
                    assert_eq!(resting.remove(&e.order_id), Some((side, e.price)));
                    assert_eq!((e.price, e.amount), (o.price, o.quantity - o.filled));
                    assert_eq!(e.attached_legs, o.attached.legs(), "the entry mirror");
                    assert_eq!(e.reduce_only, o.reduce_only);
                    let status = if o.filled == 0 {
                        OrderStatus::Open
                    } else {
                        OrderStatus::PartiallyFilled
                    };
                    assert_eq!(o.status, status);
                    assert!(o.attached.opened <= o.filled);
                    reserved += e.attached_legs.count_ones() as usize;
                }
            }
            assert!(self.legs(user).len() + reserved <= 32);
        }
        assert!(resting.is_empty(), "live orders on no owner's list: {resting:?}");
    }

    /// The call is refused with `text`, and it is as if it had never been sent: the state, the logs,
    /// the caches, and everything the calls after it do. In the block of the calls before it, and
    /// in the next one. A signed one has spent its signature, and nothing else.
    #[track_caller]
    fn refused(&self, input: &[u8], text: &str) {
        let is_signed = input[..4] == modifyOrderSignedCall::SELECTOR;
        let caller = if is_signed { DAVE } else { ALICE };
        for next_block in [false, true] {
            let mut never = self.clone();
            if next_block {
                never.h.end_block();
            }
            let mut w = never.clone();
            assert_eq!(w.send(caller, input).map(|r| r.1), Err(text.to_string()));
            assert_eq!(delta(&w.h), delta(&never.h), "{text}: the state");
            assert!(!next_block || delta(&w.h).is_empty());
            let off = w.h.live.resident_disagreements(&never.h.live);
            assert!(off.iter().all(is_replay_guard_key), "{text}: the caches: {off:?}");
            if is_signed {
                let again = w.clone().send(caller, input).map(|r| r.1);
                let spent = "modifyOrderSigned: duplicate signature (already submitted)";
                assert_eq!(again, Err(spent.to_string()));
            }
            assert_eq!(aftermath(w), aftermath(never), "{text}: the calls that follow");
        }
    }
}

/// What the book does after the call under test: DAVE sells into the bids and buys the asks, order by
/// order, then everybody leaves. The logs, the refusals and the state at the end of the block.
fn aftermath(mut w: World) -> (Vec<Result<Vec<String>, String>>, BTreeMap<B256, Vec<u8>>) {
    let mut out = Vec::new();
    for (side, quantity) in [(SELL, 2), (SELL, 3), (BUY, 2), (SELL, 200), (BUY, 200)] {
        out.push(w.send(DAVE, &plain(side, 0, quantity, IOC, 0)).map(|r| r.1));
    }
    for u in USERS {
        out.push(w.send(u, &cancel_all()).map(|r| r.1));
    }
    let end = delta(&w.h);
    (out, end)
}

// ── Refusals ──────────────────────────────────────────────────────────────────

/// How the order under test rests: ALICE's bid for 10 at [`AT`].
#[derive(Clone, Copy, Debug)]
struct Scene {
    /// DAVE has sold her 4 of it.
    filled: bool,
    tpsl: bool,
    /// BOB (unless `filled`: he would have been first) and CAROL rest there too.
    queued: bool,
    tif: u8,
    flags: u8,
}

/// The world of `s`, and the order. CAROL also rests an ask of 5 at 10_100.
fn scene(s: Scene) -> (World, Id) {
    let mut w = World::new();
    w.place(CAROL, &plain(SELL, 10_100, 5, GTC, 0));
    if s.queued && !s.filled {
        w.place(BOB, &plain(BUY, AT, 3, GTC, 0));
    }
    let input = if s.tpsl {
        entry(BUY, AT, 10, s.tif, s.flags, [TP, SL])
    } else {
        plain(BUY, AT, 10, s.tif, s.flags)
    };
    let id = w.place(ALICE, &input);
    if s.filled {
        w.ok(DAVE, &plain(SELL, 0, 4, IOC, 0));
    }
    if s.queued {
        w.place(CAROL, &plain(BUY, AT, 2, GTC, 0));
    }
    (w, id)
}

/// Every scene of a GTC bid with the default self-trade prevention.
fn scenes() -> impl Iterator<Item = Scene> {
    (0..8).map(|k| Scene {
        filled: k & 1 != 0,
        tpsl: k & 2 != 0,
        queued: k & 4 != 0,
        tif: GTC,
        flags: 0,
    })
}

/// `terms` for `id`, direct and signed, are refused with `text`.
#[track_caller]
fn both_refused(w: &World, id: Id, terms: Terms, text: &str) {
    let raw = modifyOrderCall::abi_decode(&terms.input(id)).unwrap();
    w.refused(&raw.abi_encode(), text);
    w.refused(&signed(&raw, 60), text);
}

/// Spec §4 and §8.2: every refusal of a move, before its match, after it and at the rest, leaves
/// the order exactly as it was.
#[test]
fn a_refused_move_leaves_everything_as_it_was() {
    type Prep = fn(&mut World);
    let nothing: Prep = |_| {};
    for s in scenes() {
        let (w, id) = scene(s);
        let cases: [(Prep, Terms, &str); 12] = [
            (nothing, to(0, 10), "placeOrder: limit order price must be > 0"),
            (nothing, to(AT + 5, 10), "placeOrder: price not multiple of tick_size"),
            (nothing, to(AT, MAX_QTY + 1), "placeOrder: quantity exceeds maximum"),
            (nothing, to(AT - 10, 900), "placeOrder: insufficient perp wallet for margin"),
            // Crosses CAROL's ask; the rest would be a best bid above the band.
            (
                nothing,
                to(12_500, 20).tp(13_000),
                "placeOrder: a new best quote must be inside the price band",
            ),
            // Crosses it too, and the rest is not affordable: refused with the match decided.
            (nothing, to(10_100, 250), "placeOrder: insufficient perp wallet for margin"),
            (nothing, to(AT, 10), "modifyOrder: nothing to change"),
            (|w| w.status(2), to(AT - 10, 10), "placeOrder: market halted"),
            (|w| w.status(2), to(AT, 10).tp(TP + 10).sl(SL), "modifyOrder: market halted"),
            (
                |w| w.status(1),
                to(AT, 9),
                "placeOrder: market is reduce-only; only reduce-only orders are accepted",
            ),
            (
                |w| {
                    let call = setMarketMinNotionalCall {
                        marketId: MARKET_ID,
                        minNotional: 1_000_000_000,
                    };
                    w.ok(ADMIN, &call.abi_encode());
                },
                to(AT - 10, 10),
                "placeOrder: notional below minimum",
            ),
            // 65 sellers in the way.
            (
                |w| {
                    for _ in 0..65 {
                        w.place(BOB, &plain(SELL, 10_050, 1, GTC, 0));
                    }
                },
                to(10_050, 100),
                super::super::TOUCH_CAP_REJECT,
            ),
        ];
        for (prep, terms, text) in cases {
            let mut w = w.clone();
            prep(&mut w);
            both_refused(&w, id, terms, text);
        }
        // The triggers, against the new price: kept ones and those of the call.
        if s.tpsl {
            let text = "placeOrderWithTpsl: take-profit trigger must be above the order price";
            both_refused(&w, id, to(TP, 10), text);
            let text = "placeOrderWithTpsl: stop-loss trigger must be below the order price";
            both_refused(&w, id, to(SL, 10), text);
            both_refused(&w, id, to(SL, 10).tp(TP + 10), text);
        }
        let text = "placeOrderWithTpsl: tpTriggerPrice must be a multiple of tickSize";
        both_refused(&w, id, to(AT + 10, 10).tp(TP + 1), text);
        both_refused(&w, id, to(AT, 10).tp(TP + 1), text);
    }
}

/// The price is too old: a move is judged as a new order.
#[test]
fn a_move_with_a_stale_price_is_refused() {
    for s in scenes() {
        let (mut w, id) = scene(s);
        w.h.end_block();
        w.h.now += 76;
        let text = "placeOrder: market price is stale; only reduce-only orders are accepted";
        w.refused(&to(AT - 10, 10).input(id), text);
        // Its TP/SL can still be changed, and it can still be ended.
        w.modify(id, to(AT, 10).tp(TP + 10));
        if s.filled {
            w.modify(id, to(AT, 4));
            assert!(w.order(id).is_none());
        }
    }
}

/// A PostOnly order that would cross stays where it is, and an order that would meet its owner's
/// own one is not lost to self-trade prevention.
#[test]
fn a_move_that_would_only_lose_the_order_is_refused() {
    for s in scenes() {
        let (w, id) = scene(Scene { tif: POST, ..s });
        both_refused(&w, id, to(10_100, 10), "placeOrder: PostOnly order would match");
        for mode in [EXPIRE_TAKER, 2 * EXPIRE_TAKER] {
            let (mut w, id) = scene(Scene { flags: mode, ..s });
            w.place(ALICE, &plain(SELL, 10_050, 1, GTC, 0));
            let text = "modifyOrder: the order would meet your own order";
            both_refused(&w, id, to(10_050, 10), text);
            both_refused(&w, id, to(10_100, 30), text);
        }
    }
}

/// The refusals before anything of the order is judged. Those that need only the arguments spend no
/// signature; from the target on, a signed call has spent it.
#[test]
fn the_refusals_before_the_order_is_judged() {
    let (mut w, id) = scene(Scene { filled: true, tpsl: true, queued: true, tif: GTC, flags: 0 });
    let raw = modifyOrderCall::abi_decode(&to(AT, 9).input(id)).unwrap();
    for (call, text) in [
        (modifyOrderCall { totalQuantity: 0, ..raw.clone() }, "totalQuantity must be > 0"),
        (modifyOrderCall { tpslMode: 4, ..raw.clone() }, "invalid tpslMode"),
        (modifyOrderCall { tpslMode: 255, ..raw.clone() }, "invalid tpslMode"),
        (
            modifyOrderCall { tpslMode: 2, tpTriggerPrice: TP, ..raw.clone() },
            "a trigger price needs its tpslMode bit",
        ),
        (
            modifyOrderCall { tpslMode: 1, slTriggerPrice: SL, ..raw.clone() },
            "a trigger price needs its tpslMode bit",
        ),
    ] {
        let text = format!("modifyOrder: {text}");
        let writes = PerpHost::perp_write_count(&w.h);
        for (user, input) in [(ALICE, call.abi_encode()), (DAVE, signed(&call, 60))] {
            for _ in 0..2 {
                assert_eq!(w.send(user, &input).map(|r| r.1), Err(text.clone()));
            }
        }
        assert_eq!(PerpHost::perp_write_count(&w.h), writes, "{text}: a write");
    }
    let short = &raw.abi_encode()[..100];
    assert_eq!(w.send(ALICE, short).unwrap_err(), "modifyOrder: invalid calldata");
    let short = &signed(&raw, 60)[..200];
    assert_eq!(w.send(DAVE, short).unwrap_err(), "modifyOrderSigned: invalid calldata");

    // The target.
    w.refused(&to(AT, 9).input([9; 32]), "modifyOrder: order not found");
    let bobs = w.place(BOB, &plain(BUY, AT, 1, GTC, 0));
    both_refused(&w, bobs, to(AT, 9), "modifyOrder: not owner");
    // Its end creates the legs, which are no targets.
    w.modify(id, to(0, 1));
    assert_eq!(w.legs(ALICE), [(TP, 4), (SL, 4)]);
    both_refused(&w, id, to(AT, 9), "modifyOrder: order not found");
    for leg in <[Id; 2]>::from(attached_leg_ids(&id)) {
        both_refused(&w, leg, to(AT, 9), "modifyOrder: order not modifiable");
    }
}

// ── What a modify does ────────────────────────────────────────────────────────

/// (iii): the order goes to the back of the queue under its own id, with what it has filled; what it
/// held is free for itself; and the total is the whole order's, over any chain of modifies.
#[test]
fn a_moved_order_is_the_same_order() {
    let mut w = World::new();
    w.round_trip();
    let id = w.place(ALICE, &entry(BUY, AT, 10, GTC, 0, [TP, SL]));
    w.place(BOB, &plain(BUY, AT, 3, GTC, 0));
    w.ok(DAVE, &plain(SELL, 0, 4, IOC, 0));
    let before = w.order(id).unwrap();
    assert_eq!((before.filled, before.attached.opened, before.position_generation), (4, 4, 1));

    assert_eq!(w.modify(id, to(AT - 100, 12)), ["a modified 4/12 @ 9800", "a rested 8 @ 9800"]);
    let moved = w.order(id).unwrap();
    assert_eq!(moved, Order { price: AT - 100, quantity: 12, ..before.clone() });
    assert!(w.legs(ALICE).is_empty(), "no leg while it rests");
    // A smaller total at the same price moves it too.
    let carols = w.place(CAROL, &plain(BUY, AT - 100, 1, GTC, 0));
    assert_eq!(w.modify(id, to(AT - 100, 9)), ["a modified 4/9 @ 9800", "a rested 5 @ 9800"]);
    assert_eq!(w.fifo(BUY, AT - 100), [carols, id]);

    // It never fills more than the total, whatever is sold: 9, 4 of them before.
    w.ok(BOB, &cancel_all());
    w.ok(CAROL, &cancel_all());
    let end = w.ok(DAVE, &plain(SELL, 0, 100, IOC, 0));
    assert_eq!(end[1], "trade 5 @ 9800");
    assert_eq!(w.amount(ALICE), 9);
    // The legs at its end are for everything it opened.
    assert_eq!(w.legs(ALICE), [(TP, 9), (SL, 9)]);
}

/// A move changes nothing in what the TP/SL protect: what the order opened into a position that has
/// ended since stays out, whether it was moved before that or after.
#[test]
fn a_move_keeps_to_the_position_the_order_opened() {
    for moved_first in [false, true] {
        let (mut w, id) =
            scene(Scene { filled: true, tpsl: true, queued: false, tif: GTC, flags: 0 });
        let up = to(AT + 10, 10);
        if moved_first {
            w.modify(id, up);
        }
        // She closes her 4.
        w.place(BOB, &plain(BUY, MARK, 4, GTC, 0));
        w.ok(ALICE, &plain(SELL, MARK, 4, IOC, 0));
        if !moved_first {
            w.modify(id, up);
        }
        w.ok(DAVE, &plain(SELL, 0, 2, IOC, 0));
        assert_eq!((w.shape(id).0, w.amount(ALICE)), (6, 2));
        // Its end.
        w.modify(id, to(AT, 6));
        assert_eq!(w.legs(ALICE), [(TP, 2), (SL, 2)]);
    }
}

/// ALICE can move an order for all her wallet holds: the margin it takes is its own.
#[test]
fn what_the_order_held_is_free_for_itself() {
    let mut w = World::new();
    // 200 × $99 of her $20,000; 202 is the most she can afford there.
    let id = w.place(ALICE, &plain(BUY, AT, 200, GTC, 0));
    w.modify(id, to(AT, 202));
    w.modify(id, to(AT - 10, 202));
    w.refused(&to(AT, 203).input(id), "placeOrder: insufficient perp wallet for margin");
    // The slots: 200 open orders, or 32 triggers.
    let mut w = World::new();
    let mut last = [0; 32];
    for k in 0..16 {
        last = w.place(ALICE, &entry(BUY, AT - 10 * k, 1, GTC, 0, [TP, SL]));
    }
    w.modify(last, to(AT, 2));
    w.modify(last, to(AT, 2).tp(TP + 10).sl(SL - 10));
    let plain_one = w.place(ALICE, &plain(BUY, AT, 1, GTC, 0));
    let full = "placeOrderWithTpsl: too many open conditional orders in this market";
    both_refused(&w, plain_one, to(AT, 1).tp(TP), full);
    both_refused(&w, plain_one, to(AT, 2).tp(TP), full);
    // One trigger less, then one more.
    w.modify(last, to(AT, 2).tp(0));
    w.modify(plain_one, to(AT, 2).tp(TP));
    for k in 0..200 - 32 - 17 {
        w.place(ALICE, &plain(BUY, AT - 10 * (k % 7), 1, GTC, 0));
    }
    let full = w.send(ALICE, &plain(BUY, AT, 1, GTC, 0)).unwrap_err();
    assert_eq!(full, "placeOrder: max open orders reached");
    w.modify(plain_one, to(AT - 50, 3));
    w.modify(last, to(AT - 50, 3));
    w.modify(last, to(AT - 50, 3).sl(SL - 20));
}

/// No more than what it held is free: with the available balance negative, less of the order, or the
/// order at a cheaper price, is refused as a new one would be. A cancel is not, nor is a total small
/// enough to bring the balance back.
#[test]
fn a_short_balance_refuses_a_smaller_order_too() {
    let mut w = World::new();
    w.place(BOB, &plain(BUY, MARK, 100, GTC, 0));
    w.ok(ALICE, &plain(SELL, 0, 100, IOC, 0));
    let id = w.place(ALICE, &plain(BUY, AT, 295, GTC, 0));
    storage::save_mark_price(&mut w.h, MARKET_ID, 9_200).unwrap();
    w.h.commit_tx();
    let short = "placeOrder: insufficient perp wallet for margin";
    w.refused(&to(AT, 290).input(id), short);
    w.refused(&to(AT - 50, 295).input(id), short);
    assert_eq!(w.clone().modify(id, to(AT, 280))[0], "a modified 0/280 @ 9900");
    let cancel = cancelOrderCall { orderId: id.into(), marketId: MARKET_ID };
    assert_eq!(w.ok(ALICE, &cancel.abi_encode()), ["a cancelled (0)"]);
}

/// The caps where an order ends with a trigger more: the place it gives up is free for the leg, and
/// the conditional cap can still refuse it, before anything is written.
#[test]
fn an_ending_order_has_its_slots_for_its_legs() {
    for conditionals in [31, 32] {
        let mut w = World::new();
        // Hers, filled in part, with a stop-loss alone.
        let id = w.place(ALICE, &entry(BUY, AT, 3, GTC, 0, [0, SL]));
        w.ok(DAVE, &plain(SELL, 0, 2, IOC, 0));
        for k in 0..15 {
            w.place(ALICE, &entry(BUY, AT - 100 - 10 * k, 1, GTC, 0, [TP, SL]));
        }
        if conditionals == 32 {
            w.place(ALICE, &entry(BUY, AT - 100, 1, GTC, 0, [TP, 0]));
        }
        for k in 0..200 - conditionals - (16 + conditionals - 31) {
            w.place(ALICE, &plain(BUY, AT - 100 - 10 * (k % 7), 1, GTC, 0));
        }
        let one_more = plain(BUY, AT - 100, 1, GTC, 0);
        assert_eq!(w.send(ALICE, &one_more).unwrap_err(), "placeOrder: max open orders reached");
        let end = to(AT, 2).tp(TP);
        if conditionals == 32 {
            let full = "placeOrderWithTpsl: too many open conditional orders in this market";
            both_refused(&w, id, end, full);
        } else {
            w.modify(id, end);
            assert_eq!(w.legs(ALICE), [(TP, 2), (SL, 2)]);
        }
    }
}

/// (i): a total that has already filled ends the order like a cancel, and what its TP/SL become are
/// the new ones.
#[test]
fn a_total_that_has_filled_ends_the_order() {
    let half = |tpsl: bool| {
        scene(Scene { filled: true, tpsl, queued: true, tif: GTC, flags: 0 })
    };
    for total in [1, 3, 4] {
        // The price plays no part.
        let (mut w, id) = half(true);
        let legs = ["a leg 4 @ 10500", "a leg 4 @ 9000"];
        let ended = ["a cancelled (0)", "a resolved 4 (0)", legs[0], legs[1]];
        assert_eq!(w.modify(id, to(3, total)), ended);
        assert!(w.order(id).is_none());
        assert_eq!(w.amount(ALICE), 4);
    }
    let (mut w, id) = half(true);
    assert_eq!(
        w.modify(id, to(AT, 4).tp(TP + 10)),
        [
            "a attached 10510/9000",
            "a cancelled (0)",
            "a resolved 4 (0)",
            "a leg 4 @ 10510",
            "a leg 4 @ 9000"
        ]
    );
    // Both removed: the order has none when it ends.
    let (mut w, id) = half(true);
    let removed = w.modify(id, to(AT, 4).tp(0).sl(0));
    assert_eq!(removed, ["a resolved 0 (4)", "a cancelled (0)"]);
    // It had none, so it did not count what it opened: nothing is protected, and nothing of the
    // triggers is judged.
    let (mut w, id) = half(false);
    let out = w.modify(id, to(AT, 4).tp(3));
    assert_eq!(out, ["a attached 3/0", "a cancelled (0)", "a resolved 0 (2)"]);
    // A trigger that becomes a leg is judged against the mark, before anything is written; one the
    // order keeps is not.
    let (mut w, id) = half(true);
    for (terms, text) in [
        (to(AT, 4).tp(MARK), "take-profit trigger must be above the mark price"),
        (to(AT, 4).sl(MARK), "stop-loss trigger must be below the mark price"),
        (to(AT, 4).sl(SL + 5), "slTriggerPrice must be a multiple of tickSize"),
        (to(AT, 4).tp(1_000_010), "tpTriggerPrice exceeds maxPrice"),
    ] {
        both_refused(&w, id, terms, &format!("placeOrderWithTpsl: {text}"));
    }
    storage::save_mark_price(&mut w.h, MARKET_ID, TP + 100).unwrap();
    let out = w.modify(id, to(AT, 4).sl(SL + 10));
    assert_eq!(out[0], "a attached 10500/9010");
    assert_eq!(w.legs(ALICE), [(TP, 4), (SL + 10, 4)]);
}

/// (ii): only the TP/SL change: the order keeps its place, and its price is not judged again.
#[test]
fn tpsl_change_in_place() {
    for filled in [false, true] {
        let (mut w, id) = scene(Scene { filled, tpsl: false, queued: true, tif: GTC, flags: 0 });
        let queue = w.fifo(BUY, AT);
        let same = to(AT, 10);
        for (terms, event) in [
            (same.sl(SL), "a attached 0/9000"),
            (same.tp(TP), "a attached 10500/9000"),
            (same.sl(0), "a attached 10500/0"),
            (same.tp(TP + 10).sl(SL), "a attached 10510/9000"),
            (same.tp(0).sl(0), "a resolved 0 (4)"),
            (same.tp(TP), "a attached 10500/0"),
        ] {
            assert_eq!(w.modify(id, terms), [event]);
            assert_eq!(w.fifo(BUY, AT), queue);
        }
        let nothing = "modifyOrder: nothing to change";
        both_refused(&w, id, same.tp(TP), nothing);
        both_refused(&w, id, same.tp(TP).sl(0), nothing);
        // The legs cover what the order opens from here on.
        let done = if filled { 4 } else { 0 };
        w.modify(id, to(AT + 10, 10));
        w.ok(DAVE, &plain(SELL, 0, 10 - done, IOC, 0));
        assert_eq!(w.legs(ALICE), [(TP, 10 - done)]);
        assert_eq!(w.amount(ALICE), 10);
    }
}

/// Without TP/SL an order counts nothing: once both are removed, what it had opened before is not
/// protected by those added later, in place or with a move.
#[test]
fn removed_tpsl_forget_what_the_order_opened() {
    for price in [AT, AT + 10] {
        let (mut w, id) =
            scene(Scene { filled: true, tpsl: true, queued: false, tif: GTC, flags: 0 });
        assert_eq!(w.order(id).unwrap().attached.opened, 4);
        w.modify(id, to(price, 10).tp(0).sl(0));
        assert_eq!(w.order(id).unwrap().attached, Default::default());
        w.modify(id, to(AT, 10).tp(TP).sl(SL));
        w.ok(DAVE, &plain(SELL, 0, 6, IOC, 0));
        assert_eq!((w.amount(ALICE), w.legs(ALICE)), (10, vec![(TP, 6), (SL, 6)]));
    }
}

/// What the order filled before it carried TP/SL is not theirs: it ends as "nothing open" (2) with
/// that position open, and no leg.
#[test]
fn late_tpsl_do_not_cover_an_earlier_fill() {
    let (mut w, id) =
        scene(Scene { filled: true, tpsl: false, queued: false, tif: GTC, flags: 0 });
    assert_eq!(w.modify(id, to(AT, 10).tp(TP).sl(SL)), ["a attached 10500/9000"]);
    let cancel = cancelOrderCall { orderId: id.into(), marketId: MARKET_ID };
    assert_eq!(w.ok(ALICE, &cancel.abi_encode()), ["a cancelled (0)", "a resolved 0 (2)"]);
    assert_eq!((w.amount(ALICE), w.legs(ALICE)), (4, vec![]));
}

/// A move that crosses: the order is the taker of its call and may fill, rest or expire; its fills
/// count for its TP/SL with those before.
#[test]
fn a_move_that_crosses_takes() {
    let entry_of_10 = Scene { filled: true, tpsl: true, queued: false, tif: GTC, flags: 0 };
    let (mut w, id) = scene(entry_of_10);
    assert_eq!(
        w.modify(id, to(10_100, 10)),
        ["a modified 4/10 @ 10100", "trade 5 @ 10100", "a rested 1 @ 10100"]
    );
    assert_eq!(w.shape(id), (9, 10, 10_100));
    assert_eq!(w.order(id).unwrap().attached.opened, 9);
    assert!(w.legs(ALICE).is_empty());

    // Exactly filled: no terminal event but its TP/SL's.
    let (mut w, id) = scene(entry_of_10);
    let legs = ["a leg 9 @ 10510", "a leg 9 @ 9000"];
    assert_eq!(
        w.modify(id, to(10_100, 9).tp(TP + 10)),
        [
            "a modified 4/9 @ 10100",
            "a attached 10510/9000",
            "trade 5 @ 10100",
            "a resolved 9 (0)",
            legs[0],
            legs[1]
        ]
    );
    assert!(w.order(id).is_none());

    // Self-trade prevention ends it after a fill: accepted, and the expiry counts the whole order.
    let (mut w, id) = scene(Scene { flags: EXPIRE_TAKER, ..entry_of_10 });
    let own = w.place(ALICE, &plain(SELL, 10_200, 1, GTC, 0));
    assert_eq!(
        w.modify(id, to(10_200, 20)),
        [
            "a modified 4/20 @ 10200",
            "trade 5 @ 10100",
            "a expired 9+11 (9)",
            "a resolved 9 (0)",
            "a leg 9 @ 10500",
            "a leg 9 @ 9000"
        ]
    );
    assert!(w.order(own).is_some());
    // The default mode cancels her own order and goes on.
    let (mut w, id) = scene(entry_of_10);
    w.place(ALICE, &plain(SELL, 10_050, 1, GTC, 0));
    assert_eq!(
        w.modify(id, to(10_050, 10)),
        ["a modified 4/10 @ 10050", "a cancelled (9)", "a rested 6 @ 10050"]
    );
}

/// The basis window gets one sample per call, from the book the call leaves: never the one without
/// the order, which is one-sided here. A refused call, and one that leaves the best quotes alone,
/// record none; and the scope of the deferred samples is closed afterwards.
#[test]
fn a_move_samples_the_mid_once() {
    let mut w = World::new();
    let id = w.place(ALICE, &plain(BUY, AT, 5, GTC, 0));
    w.place(BOB, &plain(SELL, 10_100, 5, GTC, 0));
    let sampled = |w: &mut World| {
        let b = storage::load_price_basis_window(&mut w.h, MARKET_ID).unwrap();
        (b.last_sample_ts, b.last_mid_price)
    };
    w.h.now += 1;
    w.modify(id, to(AT + 50, 5));
    assert_eq!(sampled(&mut w), (T + 1, (AT + 50 + 10_100) / 2));
    w.h.now += 1;
    w.modify(id, to(AT + 50, 5).sl(SL));
    assert!(w.send(ALICE, &to(0, 5).input(id)).is_err());
    assert_eq!(sampled(&mut w).0, T + 1);
    // Behind BOB's new best bid; then an ordinary cancel is sampled at once again.
    let best = w.place(BOB, &plain(BUY, 10_000, 1, GTC, 0));
    w.h.now += 1;
    w.modify(id, to(AT, 5));
    assert_eq!(sampled(&mut w).0, T + 2);
    let cancel = cancelOrderCall { orderId: best.into(), marketId: MARKET_ID };
    w.ok(BOB, &cancel.abi_encode());
    assert_eq!(sampled(&mut w), (T + 3, (AT + 10_100) / 2));
}

/// A reduce-only order is moved as far as its position allows. It is never made smaller than both
/// what it asks for and what it had left; room for more than that is used silently, as at a
/// placement.
#[test]
fn a_reduce_only_order_keeps_its_size_or_stays() {
    let world = |normal: u64| {
        let mut w = World::new();
        w.place(BOB, &plain(SELL, MARK, 10, GTC, 0));
        w.ok(ALICE, &plain(BUY, 0, 10, IOC, 0));
        let id = w.place(ALICE, &plain(SELL, 10_100, 6, GTC, RO));
        w.place(ALICE, &plain(SELL, 10_200, normal, GTC, 0));
        (w, id)
    };
    let small = "modifyOrder: reduce-only capacity is smaller than the order";
    // Behind her own order for 6 there is room for 4 of the 10.
    let (mut w, id) = world(6);
    both_refused(&w, id, to(10_300, 6), small);
    both_refused(&w, id, to(10_300, 5), small);
    both_refused(&w, id, to(10_300, 20), small);
    assert_eq!(w.modify(id, to(10_300, 4)), ["a modified 0/4 @ 10300", "a rested 4 @ 10300"]);
    // In front of it for all 10: more than the 4 it had, less than the 20 it asks for.
    assert_eq!(w.modify(id, to(10_100, 20)), ["a modified 0/10 @ 10100", "a rested 10 @ 10100"]);
    // Nothing at all is the placement's own refusal.
    let (w, id) = world(10);
    let none = "placeOrder: reduce-only capacity exhausted (position 10, ahead 10, resting \
                reduce-only 0, step 1)";
    both_refused(&w, id, to(10_300, 6), none);
    let plain_only = "placeOrderWithTpsl: a reduce-only order cannot carry TP/SL";
    both_refused(&w, id, to(10_100, 6).sl(SL), plain_only);
    both_refused(&w, id, to(10_110, 6).sl(SL), plain_only);
}

/// The step grew under a partly filled reduce-only order: its rest is off the grid, as a normal
/// order's may be, and is not cut for that.
#[test]
fn a_rest_off_the_step_is_not_cut() {
    for flags in [0, RO] {
        let mut w = World::new();
        w.place(BOB, &plain(SELL, MARK, 10, GTC, 0));
        w.ok(ALICE, &plain(BUY, 0, 10, IOC, 0));
        let id = w.place(ALICE, &plain(SELL, 10_100, 8, GTC, flags));
        w.ok(DAVE, &plain(BUY, 0, 3, IOC, 0));
        let mut m = storage::load_market(&mut w.h, MARKET_ID).unwrap().unwrap();
        m.step_size = 2;
        storage::save_market(&mut w.h, &m).unwrap();
        w.modify(id, to(10_110, 8));
        assert_eq!(w.shape(id), (3, 8, 10_110));
    }
}

// ── The FIFO rule ─────────────────────────────────────────────────────────────

/// Spec §2 "The stale id", §8.4: an order leaves its old level for good. Moved away and back, or in
/// place with a new total, it is last; a level it leaves empty is gone; dead ids stay where they
/// are; and everything that walks the old and the new level afterwards finds each order once, where
/// it rests ([`World::check`] after every call).
#[test]
fn an_order_is_listed_only_where_it_rests() {
    let world = || {
        let mut w = World::new();
        let dead = w.place(BOB, &plain(BUY, AT, 1, GTC, 0));
        let bobs = w.place(BOB, &plain(BUY, AT, 3, GTC, 0));
        let id = w.place(ALICE, &plain(BUY, AT, 5, GTC, 0));
        let carols = w.place(CAROL, &plain(BUY, AT, 2, GTC, 0));
        let cancel = cancelOrderCall { orderId: dead.into(), marketId: MARKET_ID };
        w.ok(BOB, &cancel.abi_encode());
        assert_eq!(w.fifo(BUY, AT), [dead, bobs, id, carols]);
        (w, id, [dead, bobs, carols])
    };
    let (mut w, id, others @ [dead, bobs, carols]) = world();
    // Away and back.
    w.modify(id, to(AT + 50, 5));
    assert_eq!((w.fifo(BUY, AT), w.fifo(BUY, AT + 50)), (others.to_vec(), vec![id]));
    assert_eq!(w.best(), (AT + 50, 0));
    w.modify(id, to(AT, 5));
    assert_eq!((w.fifo(BUY, AT), w.fifo(BUY, AT + 50)), (vec![dead, bobs, carols, id], vec![]));
    assert_eq!(storage::load_bid_prices(&mut w.h, MARKET_ID).unwrap(), [AT]);
    // The same price: a new total, larger or smaller.
    let (mut w, id, _) = world();
    w.modify(id, to(AT, 6));
    assert_eq!(w.fifo(BUY, AT), [dead, bobs, carols, id]);
    let bobs_too = w.place(BOB, &plain(BUY, AT, 1, GTC, 0));
    w.modify(id, to(AT, 4));
    assert_eq!(w.fifo(BUY, AT), [dead, bobs, carols, bobs_too, id]);

    // Afterwards, on both levels, with the order at the old one again or at the new one.
    type After = fn(&mut World);
    let afters: [After; 5] = [
        // Matches that end inside and between the levels.
        |w| {
            for q in [1, 3, 2, 1, 20] {
                w.ok(DAVE, &plain(SELL, 0, q, IOC, 0));
            }
        },
        |w| {
            for u in USERS {
                w.ok(u, &cancel_all());
            }
        },
        // The mark falls until the bids are above the band; the next push expires them.
        |w| {
            storage::save_mark_price(&mut w.h, MARKET_ID, 8_000).unwrap();
            storage::save_deferred_work(&mut w.h, MARKET_ID, true).unwrap();
            w.h.commit_tx();
            w.ok(DAVE, &drainDeferredWorkCall { marketId: MARKET_ID }.abi_encode());
        },
        |w| {
            w.status(2);
            w.ok(ADMIN, &cancelMarketOrdersCall { marketId: MARKET_ID }.abi_encode());
        },
        // A FOK for everything: its feasibility walk counts each order once.
        |w| {
            let fok = |q| plain(SELL, AT - 50, q, 2, 0);
            let text = "placeOrder: FOK order cannot be fully filled";
            assert_eq!(w.send(DAVE, &fok(11)).unwrap_err(), text);
            w.ok(DAVE, &fok(10));
        },
    ];
    for moves in [&[AT - 50, AT][..], &[AT + 50, AT], &[AT + 50], &[AT - 50], &[AT, AT + 50, AT]] {
        for after in afters {
            let (mut w, id, _) = world();
            for (k, price) in moves.iter().enumerate() {
                // The totals differ, so that every one of them is a move; the last is 5.
                w.modify(id, to(*price, 5 + (moves.len() - 1 - k) as u64));
            }
            after(&mut w);
            assert!(storage::load_bid_prices(&mut w.h, MARKET_ID).unwrap().is_empty());
        }
    }
}

// ── Signed, and for a sub-account ─────────────────────────────────────────────

/// `modifyOrderSigned` does what the direct call does, for the account that signed, whoever relays
/// it; a fill between the signing and the execution is no overfill.
#[test]
fn a_signed_modify_is_the_direct_one() {
    let (w, id) = scene(Scene { filled: false, tpsl: true, queued: true, tif: GTC, flags: 0 });
    let terms = to(AT + 10, 6).sl(SL + 10);
    let input = signed(&modifyOrderCall::abi_decode(&terms.input(id)).unwrap(), 60);
    for sold in [0, 5, 9] {
        let (mut a, mut b) = (w.clone(), w.clone());
        for w in [&mut a, &mut b] {
            if sold > 0 {
                w.ok(DAVE, &plain(SELL, 0, sold, IOC, 0));
            }
        }
        let direct = a.modify(id, terms);
        assert_eq!(b.ok(DAVE, &input), direct);
        assert_eq!(delta(&a.h), delta(&b.h));
        // BOB's 3 are first in the queue; at 6 or more of her 10, the order has ended.
        assert_eq!(b.order(id).is_some(), sold < 9);
    }
}

#[test]
fn a_sub_account_modifies_through_its_master() {
    let mut w = World::new();
    let create = createSubAccountCall { name: "desk".into() }.abi_encode();
    let sub = createSubAccountCall::abi_decode_returns(&w.send(ALICE, &create).unwrap().0).unwrap();
    let give = internalTransferCall { to: sub, fromWallet: 1, toWallet: 1, amount: 5_000_000_000 };
    w.ok(ALICE, &give.abi_encode());
    let as_sub = |data: Vec<u8>| {
        asSubAccountCall { subAccount: sub, data: data.into() }.abi_encode()
    };
    // Straight through the shell: `check` knows only the four users.
    let mut call = |input: Vec<u8>| {
        let out = run_perp_dex_call(&input, GAS, ALICE, U256::ZERO, false, &mut w.h).unwrap();
        w.h.commit_tx();
        (out.gas_used, out.reverted, out.bytes)
    };
    let (_, _, ret) = call(as_sub(plain(BUY, AT, 5, GTC, 0)));
    let id: Id = ret[..32].try_into().unwrap();
    // Not hers, though she is its master.
    let (_, reverted, _) = call(to(AT - 10, 5).input(id));
    assert!(reverted);
    let (gas, reverted, ret) = call(as_sub(to(AT - 10, 5).input(id)));
    assert_eq!((gas, reverted, ret.len()), (685_000, false, 0));
    // Refused after the order was taken out, through the wrapper: rolled back and not a violation.
    let (_, reverted, _) = call(as_sub(to(AT - 10, 900).input(id)));
    assert!(reverted);
    assert_eq!(w.shape(id), (0, 5, AT - 10));
}

// ── Random calls against a model ──────────────────────────────────────────────

/// Mixed calls of three accounts around the mark, with [`World::check`] after each and a model of
/// the total and the fills of every order: no order ever fills more than its total, a live order
/// has exactly the model's numbers, and every ended one filled what the model says.
#[test]
fn random_modifies_keep_totals_and_fills() {
    random_modifies(World::new);
}

/// The same with crossed positions.
#[test]
fn random_modifies_keep_totals_and_fills_crossed() {
    random_modifies(World::crossed);
}

fn random_modifies(world: fn() -> World) {
    let mut seen: BTreeMap<&str, u32> = BTreeMap::new();
    for seed in 0..10u64 {
        let mut state = 0x9E37_79B9_7F4A_7C15u64.wrapping_mul(seed + 1);
        let mut below = |n: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % n
        };
        let mut w = world();
        let mut a = storage::load_account(&mut w.h, ALICE).unwrap();
        a.perp_wallet_balance = RICH;
        storage::save_account(&mut w.h, ALICE, a, crate::types::AccountUpdateReason::Order).unwrap();
        // id -> (owner, side, total, filled)
        let mut model: BTreeMap<Id, (Address, u8, u64, u64)> = BTreeMap::new();
        let mut ended: BTreeSet<Id> = BTreeSet::new();
        for step in 0..500 {
            let user = USERS[below(3) as usize];
            let price = MARK - 100 + 10 * below(21);
            let live: Vec<Id> = model.keys().filter(|id| !ended.contains(*id)).copied().collect();
            let n = w.h.logs.len();
            let target = (!live.is_empty()).then(|| live[below(live.len() as u64) as usize]);
            let result = match (below(10), target) {
                (0..=3, _) | (_, None) => {
                    let (side, tif) = (below(2) as u8, [GTC, GTC, IOC, POST][below(4) as usize]);
                    let (quantity, flags) = (1 + below(12), (below(3) as u8) << 2);
                    let input = if below(2) == 0 {
                        let up = |yes: bool| if yes { MARK + 300 } else { MARK - 300 };
                        entry(side, price, quantity, tif, flags, [up(side == BUY), up(side == SELL)])
                    } else {
                        plain(side, price, quantity, tif, flags)
                    };
                    let placed = w.send(user, &input);
                    if let Ok((ret, _)) = &placed {
                        model.insert(ret[..32].try_into().unwrap(), (user, side, quantity, 0));
                    }
                    placed
                }
                (4..=8, Some(id)) => {
                    let (owner, side, total, _) = model[&id];
                    let mut terms = to(price, 1 + below(16));
                    if below(3) == 0 {
                        terms = to(w.shape(id).2, total);
                    }
                    let up = |yes: bool| if yes { MARK + 310 } else { MARK - 310 };
                    if below(3) == 0 {
                        terms = terms.tp([0, up(side == BUY)][below(2) as usize]);
                    }
                    if below(3) == 0 {
                        terms = terms.sl([0, up(side == SELL)][below(2) as usize]);
                    }
                    let done = w.send(owner, &terms.input(id));
                    if done.is_ok() && terms.total > model[&id].3 {
                        model.get_mut(&id).unwrap().2 = terms.total;
                    }
                    *seen.entry(if done.is_ok() { "modified" } else { "refused" }).or_default() += 1;
                    done
                }
                (_, Some(id)) => {
                    let cancel = cancelOrderCall { orderId: id.into(), marketId: MARKET_ID };
                    w.send(model[&id].0, &cancel.abi_encode())
                }
            };
            if step % 7 == 0 {
                w.h.end_block();
            }
            let _ = result;
            for log in w.h.logs[n..].to_vec() {
                use IPerpDexEvents as E;
                match IPerpDexEvents::decode_raw_log(log.data.topics(), &log.data.data).unwrap() {
                    E::Trade(e) => {
                        for id in [e.takerOrderId.0, e.makerOrderId.0] {
                            // A leg's fire is no order of the model; none fires here.
                            let (_, _, total, filled) = model.get_mut(&id).unwrap();
                            *filled += e.quantity;
                            assert!(*filled <= *total, "filled {filled} of {total}");
                            if *filled == *total {
                                ended.insert(id);
                            }
                        }
                    }
                    E::OrderModified(e) => {
                        let (_, _, total, _) = model[&e.orderId.0];
                        assert_eq!(e.quantity, total);
                        *seen.entry("moved").or_default() += 1;
                    }
                    E::OrderCancelled(e) => {
                        assert!(ended.insert(e.orderId.0));
                    }
                    E::OrderExpired(e) => {
                        let (_, _, total, filled) = model[&e.orderId.0];
                        assert_eq!((e.filledQuantity, e.expiredQuantity), (filled, total - filled));
                        assert!(ended.insert(e.orderId.0));
                        *seen.entry("expired").or_default() += 1;
                    }
                    _ => {}
                }
            }
            for (id, (_, side, total, filled)) in &model {
                let live = w.order(*id).map(|o| (o.side as u8, o.quantity, o.filled));
                let want = (!ended.contains(id)).then_some((*side, *total, *filled));
                assert_eq!(live, want);
            }
        }
        for u in USERS {
            w.ok(u, &cancel_all());
            assert!(!storage::has_open_orders(&mut w.h, u, MARKET_ID).unwrap());
        }
        assert_eq!(USERS.iter().map(|u| w.amount(*u)).sum::<i64>(), 0);
    }
    for (what, at_least) in [("modified", 500), ("refused", 100), ("moved", 400), ("expired", 10)] {
        assert!(seen.get(what).is_some_and(|n| *n >= at_least), "{what}: {seen:?}");
    }
}
