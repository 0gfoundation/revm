//! TP/SL attached to an entry (v47, `docs/perpdex-v47-attached-tpsl-spec.md`), written with the
//! implementation. Everything goes through the call shell, so the undo tripwire and the log guards
//! watch every call, and after each call [`World::check`] holds the whole market to the state
//! invariants: no orphan in an index, a list or the records, the two caps with the reserved legs,
//! the entry mirror, and one `OrderTpslResolved` per `OrderTpslAttached`.
//!
//! Prices are in cents (tick 10), quantities whole contracts, fees zero, and every account has far
//! more money than it needs unless a test says otherwise.

use std::collections::{BTreeMap, BTreeSet};

use super::*;
use crate::interface::IPerpDex::{
    asSubAccountCall, cancelAlgoOrderCall, cancelAllOrdersCall, cancelMarketOrdersCall,
    createSubAccountCall, drainDeferredWorkCall, getAlgoOrderCall, getOrderTpslCall,
    internalTransferCall, modifyOrdersCall, placeAlgoOrderCall, placeOrderWithTpslCall,
    setLeverageCall, setMarginTypeCall, setMarketStatusCall, IPerpDexEvents, PlaceItem,
};
use crate::types::{
    attached_leg_ids, AlgoOrderType, AttachedTpsl, CancelReason, MarginTier, Order, TpslOutcome,
};
use alloy_sol_types::{SolError, SolEventInterface};
use primitives::{Bytes, Log};

type Id = [u8; 32];

const GAS: u64 = 30_000_000;
const DAVE: Address = address!("4444444444444444444444444444444444444444");
const USERS: [Address; 4] = [ALICE, BOB, CAROL, DAVE];
/// The mark every test starts at, $100.
const MARK: u64 = 10_000;
const TK: u64 = 10;
const MAX_QTY: u64 = 1_000;
const RICH: u64 = 1_000_000_000_000;

const BUY: u8 = 0;
const SELL: u8 = 1;
const GTC: u8 = 0;
const IOC: u8 = 1;
const FOK: u8 = 2;
const POST: u8 = 3;
/// `flags` bits 3:2.
const EXPIRE_TAKER: u8 = 1 << 2;

fn opposite(side: u8) -> u8 {
    1 - side
}

/// One order to place. `price == 0` is a market order.
#[derive(Clone, Copy, Debug)]
struct Ask {
    side: u8,
    price: u64,
    qty: u64,
    tif: u8,
    flags: u8,
    tpsl: Option<(u64, u64)>,
}

fn limit(side: u8, price: u64, qty: u64) -> Ask {
    Ask { side, price, qty, tif: GTC, flags: 0, tpsl: None }
}

fn market(side: u8, qty: u64) -> Ask {
    limit(side, 0, qty)
}

impl Ask {
    fn tif(self, tif: u8) -> Self {
        Self { tif, ..self }
    }
    fn flags(self, flags: u8) -> Self {
        Self { flags, ..self }
    }
    fn tpsl(self, tp: u64, sl: u64) -> Self {
        Self { tpsl: Some((tp, sl)), ..self }
    }
    fn input(self) -> Vec<u8> {
        let order_type = u8::from(self.price == 0);
        let client = FixedBytes::default();
        match self.tpsl {
            Some((tp, sl)) => placeOrderWithTpslCall {
                marketId: MARKET_ID,
                side: self.side,
                price: self.price,
                quantity: self.qty,
                orderType: order_type,
                tif: self.tif,
                clientOrderId: client,
                flags: self.flags,
                tpTriggerPrice: tp,
                slTriggerPrice: sl,
            }
            .abi_encode(),
            None => placeOrderCall {
                marketId: MARKET_ID,
                side: self.side,
                price: self.price,
                quantity: self.qty,
                orderType: order_type,
                tif: self.tif,
                clientOrderId: client,
                flags: self.flags,
            }
            .abi_encode(),
        }
    }
}

struct World {
    ctx: TestCtx,
    /// Entries whose `OrderTpslAttached` has no `OrderTpslResolved` yet.
    pending: BTreeSet<Id>,
    /// Every account the invariants cover.
    users: Vec<Address>,
}

impl World {
    fn new() -> Self {
        let mut ctx = make_ctx();
        storage::save_admin(&mut ctx, ADMIN).unwrap();
        storage::save_oracle(&mut ctx, ADMIN).unwrap();
        crate::tests::save_live_market(&mut ctx, &the_market()).unwrap();
        for u in USERS {
            fund(&mut ctx, u, RICH);
        }
        Self { ctx, pending: BTreeSet::new(), users: USERS.to_vec() }
    }

    /// One call through the shell, then the invariants. A refusal must be log-free.
    fn send(&mut self, user: Address, input: &[u8]) -> Result<(Bytes, Vec<Log>), String> {
        let _ = JournalTr::take_logs(self.ctx.journal_mut());
        let out = run_perp_dex_call(input, GAS, user, U256::ZERO, false, &mut self.ctx).unwrap();
        let logs = JournalTr::take_logs(self.ctx.journal_mut());
        self.check(&logs);
        if out.reverted {
            assert!(logs.is_empty(), "a refused call logged");
            return Err(alloy_sol_types::Revert::abi_decode(&out.bytes).unwrap().reason);
        }
        Ok((out.bytes, logs))
    }

    fn ok(&mut self, user: Address, input: &[u8]) -> (Bytes, Vec<Log>) {
        self.send(user, input).unwrap_or_else(|e| panic!("refused: {e}"))
    }

    fn place(&mut self, user: Address, ask: Ask) -> (Id, Vec<String>) {
        let (ret, logs) = self.ok(user, &ask.input());
        (ret[..32].try_into().unwrap(), trace(&logs))
    }

    fn refuse(&mut self, user: Address, ask: Ask) -> String {
        match self.send(user, &ask.input()) {
            Ok(_) => panic!("{ask:?} was accepted"),
            Err(e) => e,
        }
    }

    fn cancel(&mut self, user: Address, id: Id) -> Vec<String> {
        let input = cancelOrderCall { orderId: id.into(), marketId: MARKET_ID }.abi_encode();
        trace(&self.ok(user, &input).1)
    }

    /// Moves the stored mark and runs the price-driven sweeps on it.
    fn mark(&mut self, mark: u64) -> Vec<String> {
        storage::save_mark_price(&mut self.ctx, MARKET_ID, mark).unwrap();
        storage::save_deferred_work(&mut self.ctx, MARKET_ID, true).unwrap();
        self.drain()
    }

    fn drain(&mut self) -> Vec<String> {
        let input = drainDeferredWorkCall { marketId: MARKET_ID }.abi_encode();
        trace(&self.ok(DAVE, &input).1)
    }

    /// A reduce-only conditional of `user`.
    fn algo(&mut self, user: Address, kind: AlgoOrderType, side: u8, trigger: u64, qty: u64) -> Id {
        self.try_algo(user, kind, side, trigger, qty).unwrap()
    }

    fn try_algo(
        &mut self,
        user: Address,
        kind: AlgoOrderType,
        side: u8,
        trigger: u64,
        qty: u64,
    ) -> Result<Id, String> {
        let input = placeAlgoOrderCall {
            algoType: 0,
            marketId: MARKET_ID,
            side,
            orderType: kind as u8,
            triggerPrice: trigger,
            price: 0,
            quantity: qty,
            tif: 0,
            workingType: 0,
            clientAlgoId: FixedBytes::default(),
            flags: 1,
        }
        .abi_encode();
        self.send(user, &input).map(|(ret, _)| ret[..32].try_into().unwrap())
    }

    fn amount(&mut self, user: Address) -> i64 {
        pos(&mut self.ctx, user).amount
    }

    fn order(&mut self, id: Id) -> Option<Order> {
        storage::load_order(&mut self.ctx, &id).unwrap()
    }

    fn live(&mut self, user: Address) -> Vec<Id> {
        storage::load_user_algo_orders(&mut self.ctx, user, MARKET_ID).unwrap()
    }

    /// `user`'s live conditional orders as `(side, trigger, quantity)`, sorted.
    fn legs(&mut self, user: Address) -> Vec<(u8, u64, u64)> {
        let mut out: Vec<_> = self
            .live(user)
            .into_iter()
            .map(|id| {
                let o = self.order(id).unwrap();
                (o.side as u8, o.trigger_price, o.quantity)
            })
            .collect();
        out.sort_unstable();
        out
    }

    fn view(&mut self, id: Id) -> (u64, u64, Id, Id) {
        let input = getOrderTpslCall { orderId: id.into() }.abi_encode();
        let out = run_perp_dex_call(&input, GAS, DAVE, U256::ZERO, true, &mut self.ctx).unwrap();
        assert!(!out.reverted, "the view reverted");
        let r = getOrderTpslCall::abi_decode_returns(&out.bytes).unwrap();
        (r.tpTriggerPrice, r.slTriggerPrice, r.tpAlgoId.0, r.slAlgoId.0)
    }

    /// The state invariants of the market, and the pairing of the two entry events in `logs`.
    fn check(&mut self, logs: &[Log]) {
        for log in logs {
            match decode(log) {
                IPerpDexEvents::OrderTpslAttached(e) => {
                    assert!(self.pending.insert(e.orderId.0), "attached twice");
                }
                IPerpDexEvents::OrderTpslResolved(e) => {
                    assert!(self.pending.remove(&e.orderId.0), "resolved without an attach");
                }
                _ => {}
            }
        }
        let ctx = &mut self.ctx;
        let mut indexed: BTreeMap<Id, (bool, u64)> = BTreeMap::new();
        for up in [true, false] {
            let prices = if up {
                storage::load_algo_up_prices(ctx, MARKET_ID).unwrap()
            } else {
                storage::load_algo_down_prices(ctx, MARKET_ID).unwrap()
            };
            for price in prices {
                let level = storage::load_algo_level(ctx, MARKET_ID, up, price).unwrap();
                assert!(!level.is_empty(), "an empty trigger level at {price} is still listed");
                for id in level {
                    assert!(indexed.insert(id, (up, price)).is_none(), "indexed twice");
                }
            }
        }
        let mut entries_with_tpsl = BTreeSet::new();
        for &user in &self.users {
            let live = storage::load_user_algo_orders(ctx, user, MARKET_ID).unwrap();
            for id in &live {
                let o = storage::load_order(ctx, id).unwrap().expect("a listed id has a record");
                assert_eq!(Address::from(o.owner), user);
                assert!(!o.is_trailing());
                assert_eq!(indexed.remove(id), Some((o.trigger_up, o.trigger_price)));
            }
            let mut book = 0;
            let mut reserved = 0;
            for list in [
                storage::load_buy_orders(ctx, user, MARKET_ID).unwrap(),
                storage::load_sell_orders(ctx, user, MARKET_ID).unwrap(),
            ] {
                for e in list {
                    let o = storage::load_order(ctx, &e.order_id).unwrap().expect("a book order");
                    assert_eq!(e.attached_legs, o.attached.legs(), "the entry mirror");
                    assert_eq!(o.trigger_price, 0);
                    assert!(o.attached.opened <= o.filled, "opened more than it filled");
                    book += 1;
                    reserved += e.attached_legs.count_ones() as usize;
                    if o.is_entry_with_tpsl() {
                        entries_with_tpsl.insert(e.order_id);
                    }
                }
            }
            assert_eq!(reserved, storage::reserved_tpsl_legs(ctx, user, MARKET_ID).unwrap());
            assert!(live.len() + reserved <= 32, "{user}: {} live + {reserved}", live.len());
            assert!(book + live.len() + reserved <= 200);
        }
        assert!(indexed.is_empty(), "indexed, but on no owner's list: {indexed:?}");
        assert_eq!(entries_with_tpsl, self.pending, "open entries and unpaired attach events");
    }
}

fn the_market() -> Market {
    Market {
        market_id: MARKET_ID,
        base_decimals: 0,
        price_decimals: 2,
        tick_size: TK,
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
        // Up to 10x, so a test can make an account that is easy to break.
        tiers: MarginTiers::from_tiers(&[MarginTier {
            lower_bound_notional: 0,
            max_leverage: 10,
            maint_margin_rate_ppm: 50_000,
        }])
        .unwrap(),
        basis_mode: 0,
        deferred_work: 0,
        cumulative_funding_index: 0,
        maker_fee_ppm: 0,
        taker_fee_ppm: 0,
        min_notional: 0,
        mark_ts: 0,
    }
}

fn decode(log: &Log) -> IPerpDexEvents {
    IPerpDexEvents::decode_raw_log(log.data.topics(), &log.data.data).unwrap()
}

/// `a`..`d` for the four users, `x` for anybody else.
fn who(user: Address) -> char {
    USERS.iter().position(|u| *u == user).map_or('x', |i| (b'a' + i as u8) as char)
}

/// The log stream as one short line per order event: `"<user> <what> …"`. Balances, positions,
/// trades and market rows are left out, except where [`trace_all`] is used.
fn trace(logs: &[Log]) -> Vec<String> {
    trace_all(logs).into_iter().filter(|l| !l.starts_with('-')).collect()
}

fn trace_all(logs: &[Log]) -> Vec<String> {
    use IPerpDexEvents as E;
    logs.iter()
        .map(|l| match decode(l) {
            E::OrderPlaced(e) => format!("{} placed {}", who(e.user), e.quantity),
            E::OrderTpslAttached(e) => {
                format!("{} attached {}/{}", who(e.user), e.tpTriggerPrice, e.slTriggerPrice)
            }
            E::OrderRested(e) => format!("{} rested {}", who(e.user), e.quantity),
            E::OrderCancelled(e) => format!("{} cancelled ({})", who(e.user), e.reason),
            E::OrderExpired(e) => format!("{} expired ({})", who(e.user), e.reason),
            E::OrderTpslResolved(e) => {
                format!("{} resolved {} ({})", who(e.user), e.quantity, e.outcome)
            }
            E::AlgoOrderPlaced(e) => {
                let kind = AlgoOrderType::from_u8(e.orderType).unwrap();
                format!("{} {kind:?} {} @ {}", who(e.user), e.quantity, e.triggerPrice)
            }
            E::AlgoOrderTriggered(e) => format!("{} triggered {}", who(e.user), e.triggerPrice),
            E::AlgoOrderCancelled(e) => format!("{} leg cancelled ({})", who(e.user), e.reason),
            E::AlgoOrderReduced(e) => format!("{} leg reduced to {}", who(e.user), e.quantity),
            E::Trade(e) => format!("- trade {}", e.quantity),
            E::AccountBalanceChanged(e) => format!("- account {}", who(e.user)),
            E::PositionChanged(e) => format!("- position {}", who(e.user)),
            _ => "- other".to_string(),
        })
        .collect()
}

const ARMED: u8 = TpslOutcome::Armed as u8;
const NOT_FILLED: u8 = TpslOutcome::NotFilled as u8;
const NOTHING_OPEN: u8 = TpslOutcome::NothingOpen as u8;
const CLEARED: u8 = TpslOutcome::Cleared as u8;

// ── Placement ─────────────────────────────────────────────────────────────────

const TP: u64 = 10_500;
const SL: u64 = 9_500;

/// Rules 1–4, each with its text, and which one answers when several are broken. The book has a bid
/// at 9_900 and an ask at 10_100.
#[test]
fn the_trigger_refusals_and_their_order() {
    let mut w = World::new();
    w.place(BOB, limit(BUY, 9_900, 5));
    w.place(BOB, limit(SELL, 10_100, 5));
    let ro = 1;
    let max = the_market().max_price;
    let over = max + TK;
    for (ask, text) in [
        // 1, before the reduce-only test.
        (
            limit(BUY, 9_900, 1).tpsl(0, 0).flags(ro),
            "a take-profit or stop-loss trigger is required",
        ),
        // 2, before the tick.
        (limit(BUY, 9_900, 1).tpsl(TP + 1, 0).flags(ro), "a reduce-only order cannot carry TP/SL"),
        // 3: tick, then maxPrice, the take-profit's both before the stop-loss's.
        (
            limit(BUY, 9_900, 1).tpsl(over + 1, SL + 1),
            "tpTriggerPrice must be a multiple of tickSize",
        ),
        (limit(BUY, 9_900, 1).tpsl(over, SL + 1), "tpTriggerPrice exceeds maxPrice"),
        (limit(BUY, 9_900, 1).tpsl(TK, over + 1), "slTriggerPrice must be a multiple of tickSize"),
        (limit(BUY, 9_900, 1).tpsl(TK, over), "slTriggerPrice exceeds maxPrice"),
        // 4, BUY. Equality is on the wrong side everywhere.
        (
            limit(BUY, 9_900, 1).tpsl(9_900, 9_900),
            "take-profit trigger must be above the order price",
        ),
        (
            limit(BUY, 9_900, 1).tpsl(TP, 9_900),
            "stop-loss trigger must be below the order price",
        ),
        (
            limit(BUY, 10_090, 1).tpsl(TP, MARK),
            "stop-loss trigger must be below the mark price",
        ),
        (market(BUY, 1).tpsl(MARK, 0), "take-profit trigger must be above the mark price"),
        (market(BUY, 1).tpsl(0, MARK), "stop-loss trigger must be below the mark price"),
        // 4, SELL.
        (
            limit(SELL, 10_100, 1).tpsl(10_100, 0),
            "take-profit trigger must be below the order price",
        ),
        (
            limit(SELL, 10_100, 1).tpsl(0, 10_100),
            "stop-loss trigger must be above the order price",
        ),
        (
            limit(SELL, 9_910, 1).tpsl(0, MARK),
            "stop-loss trigger must be above the mark price",
        ),
        (market(SELL, 1).tpsl(MARK, 0), "take-profit trigger must be below the mark price"),
        (market(SELL, 1).tpsl(0, MARK), "stop-loss trigger must be above the mark price"),
    ] {
        assert_eq!(w.refuse(ALICE, ask), format!("placeOrderWithTpsl: {text}"), "{ask:?}");
    }
    // The order's own checks answer first, the position-dependent ones after.
    assert_eq!(
        w.refuse(ALICE, limit(BUY, 9_901, 1).tpsl(0, 0)),
        "placeOrder: price not multiple of tick_size"
    );
    storage::set_in_liquidation_for_test(&mut w.ctx, ALICE, true).unwrap();
    assert!(w.refuse(ALICE, limit(BUY, 9_900, 1).tpsl(0, 0)).starts_with("placeOrder: -2023"));
}

/// The trigger checks answer before the stale CROSS market: ALICE holds a resting order on another
/// market, crossed and never priced, which refuses every entry of hers that has good triggers.
#[test]
fn the_trigger_refusals_come_before_the_stale_cross_market() {
    const OTHER: u64 = MARKET_ID + 1;
    let mut w = World::new();
    let other = Market { market_id: OTHER, ..the_market() };
    crate::tests::save_live_market(&mut w.ctx, &other).unwrap();
    w.ok(ALICE, &setMarginTypeCall { marketId: OTHER, marginType: 0 }.abi_encode());
    let rest = placeOrderCall {
        marketId: OTHER,
        side: BUY,
        price: 9_900,
        quantity: 1,
        orderType: 0,
        tif: 0,
        clientOrderId: FixedBytes::default(),
        flags: 0,
    };
    w.ok(ALICE, &rest.abi_encode());
    storage::save_market(&mut w.ctx, &Market { mark_ts: 0, ..other }).unwrap();
    for (ask, text) in [
        (
            limit(BUY, 9_900, 1).tpsl(0, 0),
            "placeOrderWithTpsl: a take-profit or stop-loss trigger is required",
        ),
        (
            limit(BUY, 9_900, 1).tpsl(TP, 9_900),
            "placeOrderWithTpsl: stop-loss trigger must be below the order price",
        ),
        (
            limit(BUY, 9_900, 1).tpsl(TP, SL),
            "placeOrder: a cross market's price is stale; only reduce-only orders are accepted",
        ),
    ] {
        assert_eq!(w.refuse(ALICE, ask), text, "{ask:?}");
    }
}

/// A take-profit between the order price and the mark: refused exactly when the order could fill in
/// its own placement, i.e. it reaches the best opposite quote and is not PostOnly. The book trades
/// below the mark here (ask 9_800, mark 10_000).
#[test]
fn a_take_profit_the_mark_has_passed_is_refused_only_for_an_order_that_can_fill_now() {
    let mut w = World::new();
    w.place(BOB, limit(SELL, 9_800, 5));
    let at = |price| limit(BUY, price, 1).tpsl(9_900, 0);
    let refused = "placeOrderWithTpsl: take-profit trigger must be above the mark price";
    for tif in [GTC, IOC, FOK] {
        assert_eq!(w.refuse(ALICE, at(9_800).tif(tif)), refused, "tif {tif}");
    }
    assert_eq!(
        w.refuse(ALICE, at(9_800).tif(POST)),
        "placeOrder: PostOnly order would match",
        "never judged against the mark"
    );
    let (id, _) = w.place(ALICE, at(9_790));
    assert_eq!(w.order(id).unwrap().attached.tp, 9_900, "a resting order keeps it");

    // The mirror: bid 10_200 above the mark, a SELL with its take-profit at 10_100.
    let mut w = World::new();
    w.place(BOB, limit(BUY, 10_200, 5));
    let at = |price| limit(SELL, price, 1).tpsl(10_100, 0);
    assert_eq!(
        w.refuse(ALICE, at(10_200)),
        "placeOrderWithTpsl: take-profit trigger must be below the mark price"
    );
    w.place(ALICE, at(10_210));

    // An empty opposite side is no quote, and a mark of 0 no reference.
    let mut w = World::new();
    w.place(ALICE, limit(BUY, 9_800, 1).tpsl(9_900, 0));
    storage::save_mark_price(&mut w.ctx, MARKET_ID, 0).unwrap();
    w.place(BOB, limit(SELL, 9_900, 1));
    w.place(ALICE, limit(BUY, 9_900, 1).tpsl(9_910, 9_890));
}

/// What a placement stores and logs, and what the view says about it.
#[test]
fn a_resting_entry_holds_its_triggers_and_nothing_else_exists() {
    let mut w = World::new();
    let (ret, logs) = w.ok(ALICE, &limit(BUY, 9_900, 7).tpsl(TP, SL).input());
    let id: Id = ret[..32].try_into().unwrap();
    assert_eq!(trace(&logs), ["a placed 7", "a attached 10500/9500", "a rested 7"]);
    let (tp_id, sl_id) = attached_leg_ids(&id);
    let IPerpDexEvents::OrderTpslAttached(e) = decode(&logs[1]) else { panic!("{logs:?}") };
    assert_eq!((e.user, e.marketId, e.orderId.0), (ALICE, MARKET_ID, id));
    assert_eq!((e.tpAlgoId.0, e.slAlgoId.0), (tp_id, sl_id));
    let o = w.order(id).unwrap();
    assert_eq!(o.attached, AttachedTpsl { tp: TP, sl: SL, opened: 0 });
    assert_eq!((o.trigger_price, o.position_generation), (0, 0));
    assert_eq!(w.view(id), (TP, SL, tp_id, sl_id));
    assert!(w.live(ALICE).is_empty() && w.order(tp_id).is_none(), "only data on the entry");

    // One trigger: the other's id is 0, in the event and in the view.
    let (ret, logs) = w.ok(ALICE, &limit(BUY, 9_900, 7).tpsl(0, SL).input());
    let id: Id = ret[..32].try_into().unwrap();
    let IPerpDexEvents::OrderTpslAttached(e) = decode(&logs[1]) else { panic!("{logs:?}") };
    let sl_id = attached_leg_ids(&id).1;
    assert_eq!((e.tpAlgoId.0, e.slAlgoId.0), ([0; 32], sl_id));
    assert_eq!(w.view(id), (0, SL, [0; 32], sl_id));

    // Zeros for an order without TP/SL, an unknown id and an ended entry.
    let zeros = (0, 0, [0; 32], [0; 32]);
    let (plain, _) = w.place(ALICE, limit(BUY, 9_900, 7));
    assert_eq!(w.view(plain), zeros);
    assert_eq!(w.view([9; 32]), zeros);
    w.cancel(ALICE, id);
    assert_eq!(w.view(id), zeros);
}

/// Rule 5: every trigger takes its place in the 32 when the entry is accepted, whatever the order's
/// kind, and `placeAlgoOrder` and both caps count it.
#[test]
fn the_conditional_cap_counts_the_reserved_legs() {
    let full = "placeOrderWithTpsl: too many open conditional orders in this market";
    let mut w = World::new();
    w.place(BOB, limit(SELL, 10_100, 100));
    let two = limit(BUY, 9_000, 1).tpsl(TP, 8_000);
    let ids: Vec<Id> = (0..15).map(|_| w.place(ALICE, two).0).collect();
    w.algo(ALICE, AlgoOrderType::StopMarket, SELL, 8_000, 1);
    // 31 held: no room for two, room for one.
    for ask in [two, market(BUY, 1).tpsl(TP, SL), limit(BUY, 10_100, 1).tpsl(TP, SL).tif(IOC)] {
        assert_eq!(w.refuse(ALICE, ask), full, "{ask:?}");
    }
    w.place(ALICE, limit(BUY, 9_000, 1).tpsl(0, 8_000));
    assert_eq!(w.refuse(ALICE, limit(BUY, 9_000, 1).tpsl(0, 8_000)), full);
    let more = |w: &mut World| w.try_algo(ALICE, AlgoOrderType::StopMarket, SELL, 8_000, 1);
    assert_eq!(
        more(&mut w).unwrap_err(),
        "placeAlgoOrder: too many open conditional orders in this market"
    );
    // A plain order and a plain close are not touched by it.
    w.place(ALICE, limit(BUY, 9_000, 1));
    w.place(ALICE, market(BUY, 1));
    // An entry that ends unfilled gives its places back.
    w.cancel(ALICE, ids[0]);
    more(&mut w).unwrap();
    w.place(ALICE, limit(BUY, 9_000, 1).tpsl(0, 8_000));
}

/// The combined cap of 200: the entry, its two legs, and the legs other entries reserve.
#[test]
fn the_open_order_cap_counts_the_reserved_legs() {
    let full = "placeOrder: max open orders reached";
    let mut w = World::new();
    w.place(BOB, limit(SELL, 10_100, 100));
    let two = limit(BUY, 9_000, 1).tpsl(TP, 8_000);
    for _ in 0..195 {
        w.place(ALICE, limit(BUY, 9_000, 1));
    }
    w.place(ALICE, two); // 196 + 2
    assert_eq!(w.refuse(ALICE, two), full, "198 + 3");
    w.place(ALICE, limit(BUY, 9_000, 1)); // 199
    assert_eq!(w.refuse(ALICE, limit(BUY, 9_000, 1).tpsl(TP, 0)), full, "199 + 2");
    // A market entry with one trigger fits exactly (it cannot rest), and becomes the 200th order.
    let (_, log) = w.place(ALICE, market(BUY, 1).tpsl(TP, 0));
    assert_eq!(log.last().unwrap(), "a TakeProfitMarket 1 @ 10500");
    for ask in [limit(BUY, 9_000, 1), market(BUY, 1).tpsl(TP, 0)] {
        assert_eq!(w.refuse(ALICE, ask), full, "{ask:?}");
    }
    assert_eq!(
        w.try_algo(ALICE, AlgoOrderType::StopMarket, SELL, 8_000, 1).unwrap_err(),
        "placeAlgoOrder: max open orders reached"
    );
    w.place(ALICE, market(BUY, 1)); // can always trade
}

// ── The ends of an entry ──────────────────────────────────────────────────────

/// A taker that fills in full: its rows come after its own `PositionChanged`, and each leg is the
/// conditional `placeAlgoOrder` would have stored and logged, plus its binding.
#[test]
fn a_taker_entry_arms_in_its_own_call() {
    for side in [BUY, SELL] {
        let mut w = World::new();
        let (tp, sl) = if side == BUY { (TP, SL) } else { (SL, TP) };
        w.place(BOB, limit(opposite(side), MARK, 4));
        w.place(CAROL, limit(opposite(side), MARK, 9));
        let (ret, logs) = w.ok(ALICE, &market(side, 10).tpsl(tp, sl).flags(EXPIRE_TAKER).input());
        let id: Id = ret[..32].try_into().unwrap();
        let attached = format!("a attached {tp}/{sl}");
        let take = format!("a TakeProfitMarket 10 @ {tp}");
        let stop = format!("a StopMarket 10 @ {sl}");
        let (last, rest) = {
            let mut t = trace_all(&logs);
            let last = t.split_off(t.len() - 5);
            (last, t)
        };
        assert_eq!(rest[..2], ["a placed 10".to_string(), attached]);
        assert_eq!(last[..2], ["- account a", "- position a"]);
        assert_eq!(last[2..], ["a resolved 10 (0)".to_string(), take, stop]);

        // Against two conditionals placed by hand on the same position.
        let closing = opposite(side);
        let by_hand = [
            w.algo(ALICE, AlgoOrderType::TakeProfitMarket, closing, tp, 10),
            w.algo(ALICE, AlgoOrderType::StopMarket, closing, sl, 10),
        ];
        let (tp_id, sl_id) = attached_leg_ids(&id);
        assert_eq!(w.live(ALICE), [tp_id, sl_id, by_hand[0], by_hand[1]]);
        for (leg, hand) in [tp_id, sl_id].into_iter().zip(by_hand) {
            let leg = w.order(leg).unwrap();
            assert!(leg.is_attached_leg() && leg.is_position_bound());
            assert_eq!(leg.attached, AttachedTpsl { tp, sl, opened: 0 });
            assert_eq!(leg.stp, StpMode::ExpireTaker, "the entry's mode");
            let plain = Order { attached: Default::default(), stp: StpMode::ExpireMaker, ..leg };
            assert_eq!(plain, w.order(hand).unwrap());
        }
        // The view shows a leg as the conditional it is, and has nothing to say about its pair.
        let input = getAlgoOrderCall { algoId: tp_id.into() }.abi_encode();
        let ret = getAlgoOrderCall::abi_decode_returns(&w.ok(ALICE, &input).0).unwrap();
        assert_eq!((ret.triggerPrice, ret.quantity, ret.reduceOnly), (tp, 10, true));
        assert_eq!(w.view(tp_id), (0, 0, [0; 32], [0; 32]));
    }
}

/// The three ways a taker ends with a remainder, with and without a fill.
#[test]
fn an_expired_remainder_arms_what_filled() {
    for (ask, reason) in [
        (limit(BUY, 10_100, 10).tif(IOC), 0),
        (market(BUY, 10), 0),
        // The own ask behind BOB's stops a GTC (`EXPIRE_TAKER`).
        (limit(BUY, 10_100, 10).flags(EXPIRE_TAKER), 9),
    ] {
        for fills in [0, 6] {
            let mut w = World::new();
            if fills != 0 {
                w.place(BOB, limit(SELL, 10_100, fills));
            }
            if reason == 9 {
                w.place(ALICE, limit(SELL, 10_100, 1));
            }
            let (_, log) = w.place(ALICE, ask.tpsl(TP, SL));
            let mut want = vec![
                "a placed 10".to_string(),
                "a attached 10500/9500".into(),
                format!("a expired ({reason})"),
            ];
            if fills == 0 {
                want.push(format!("a resolved 0 ({NOT_FILLED})"));
            } else {
                want.push(format!("a resolved {fills} ({ARMED})"));
                want.push(format!("a TakeProfitMarket {fills} @ 10500"));
                want.push(format!("a StopMarket {fills} @ 9500"));
            }
            assert_eq!(log, want, "{ask:?}, {fills} filled");
        }
    }
}

/// A refused order logs neither event and reserves nothing.
#[test]
fn a_refused_entry_leaves_nothing() {
    let mut w = World::new();
    w.place(BOB, limit(SELL, 10_100, 5));
    w.refuse(ALICE, limit(BUY, 10_100, 10).tpsl(TP, SL).tif(FOK));
    w.refuse(ALICE, limit(BUY, 10_100, 10).tpsl(TP, SL).tif(POST));
    assert_eq!(storage::reserved_tpsl_legs(&mut w.ctx, ALICE, MARKET_ID).unwrap(), 0);
    assert!(!storage::has_open_orders(&mut w.ctx, ALICE, MARKET_ID).unwrap());
}

/// A resting entry filled in parts by others: nothing exists until it ends, then the legs are for
/// all of it. The maker's rows close the match, after every reduce-only eviction and cancelled leg.
#[test]
fn a_maker_entry_arms_when_it_is_filled_in_full() {
    let mut w = World::new();
    let (id, _) = w.place(ALICE, limit(BUY, 9_900, 10).tpsl(TP, SL));
    let (_, log) = w.place(BOB, market(SELL, 4));
    assert_eq!(log, ["b placed 4"], "still data on the entry");
    let o = w.order(id).unwrap();
    assert_eq!((o.filled, o.attached.opened, o.position_generation), (4, 4, 0));
    assert!(w.live(ALICE).is_empty());
    assert_eq!(w.view(id).0, TP);

    let (_, log) = w.place(BOB, market(SELL, 6));
    assert_eq!(
        log,
        [
            "b placed 6",
            "a resolved 10 (0)",
            "a TakeProfitMarket 10 @ 10500",
            "a StopMarket 10 @ 9500"
        ]
    );
    assert_eq!(w.legs(ALICE), [(SELL, 9_500, 10), (SELL, 10_500, 10)]);
}

/// Every single-order removal of a resting entry, with nothing and with a part filled: the user's
/// cancel, a modify, the margin cover, a refused maker fill (insolvent and frozen), self-trade
/// prevention, the band expiry. All of them arm.
#[test]
fn every_single_removal_arms_what_filled() {
    type Remove = fn(&mut World, Id) -> Vec<String>;
    let user: Remove = |w, id| w.cancel(ALICE, id);
    let modify: Remove = |w, id| {
        let replacement = PlaceItem {
            marketId: MARKET_ID,
            side: BUY,
            price: 9_800,
            quantity: 1,
            orderType: 0,
            tif: 0,
            clientOrderId: FixedBytes::default(),
            flags: 0,
        };
        let input = modifyOrdersCall {
            mode: 0,
            cancelOrderIds: vec![id.into()],
            newOrders: vec![replacement],
        };
        let log = trace(&w.ok(ALICE, &input.abi_encode()).1);
        assert_eq!(log[log.len() - 2..], ["a placed 1", "a rested 1"], "carries no TP/SL");
        log
    };
    // ALICE's own taker order at the end of her money: the resting bid goes to pay for it.
    let cover: Remove = |w, _| {
        w.place(BOB, limit(SELL, MARK, 200));
        let needs = i128::from(200 * MARK * 10_000);
        let held = available(&mut w.ctx, ALICE);
        let mut acc = storage::load_account(&mut w.ctx, ALICE).unwrap();
        acc.perp_wallet_balance -= held - needs + 1;
        storage::save_account(&mut w.ctx, ALICE, acc, AccountUpdateReason::Adjustment).unwrap();
        w.place(ALICE, limit(BUY, MARK, 200).tif(IOC)).1
    };
    // At $85 her 10x bid at $99 would open under maintenance.
    let insolvent: Remove = |w, _| {
        storage::save_mark_price(&mut w.ctx, MARKET_ID, 8_500).unwrap();
        w.place(BOB, market(SELL, 1)).1
    };
    let frozen: Remove = |w, _| {
        storage::set_in_liquidation_for_test(&mut w.ctx, ALICE, true).unwrap();
        w.place(BOB, market(SELL, 1)).1
    };
    // The band's upper edge falls to $96, under the bid.
    let band: Remove = |w, _| w.mark(8_000);
    let stp: Remove = |w, _| w.place(ALICE, limit(SELL, 9_900, 1).tif(IOC)).1;
    for (name, reason, leverage, remove) in [
        ("user", CancelReason::User, 1, user),
        ("modify", CancelReason::User, 1, modify),
        ("margin cover", CancelReason::TakerMarginCover, 1, cover),
        ("insolvent maker", CancelReason::MakerInsolvent, 10, insolvent),
        ("frozen maker", CancelReason::Liquidation, 1, frozen),
        ("band expiry", CancelReason::PriceBandExpiry, 1, band),
        ("self-trade prevention", CancelReason::SelfTradePrevention, 1, stp),
    ] {
        for filled in [0, 3] {
            let mut w = World::new();
            w.ok(ALICE, &setLeverageCall { marketId: MARKET_ID, leverage }.abi_encode());
            // The stop-loss lies under every mark used here.
            let (id, _) = w.place(ALICE, limit(BUY, 9_900, 10).tpsl(TP, 7_000));
            if filled != 0 {
                w.place(BOB, market(SELL, filled));
            }
            let mut log = remove(&mut w, id);
            // Only ALICE's entry and legs, not the order that met it.
            log.retain(|l| {
                l.starts_with("a ")
                    && !["placed", "expired", "rested"].iter().any(|what| l.contains(what))
            });
            let mut want = vec![format!("a cancelled ({})", reason as u8)];
            if filled == 0 {
                want.push(format!("a resolved 0 ({NOT_FILLED})"));
            } else {
                want.push(format!("a resolved {filled} ({ARMED})"));
                want.push(format!("a TakeProfitMarket {filled} @ 10500"));
                want.push(format!("a StopMarket {filled} @ 7000"));
            }
            assert_eq!(log, want, "{name}, {filled} filled");
            assert!(w.order(id).is_none(), "{name}");
        }
    }
}

/// The paths that clear the account's conditional orders as well create nothing, whatever the entry
/// had filled: the user's cancel-all, and the market-wide cancel of a halted market.
#[test]
fn a_clear_all_drops_the_triggers() {
    for (market_wide, reason) in [(false, CancelReason::User), (true, CancelReason::MarketCancel)] {
        let mut w = World::new();
        w.place(ALICE, limit(BUY, 9_900, 10).tpsl(TP, SL));
        w.place(ALICE, limit(SELL, 10_900, 5).tpsl(SL, 11_000));
        w.place(ALICE, limit(BUY, 9_800, 5));
        w.place(BOB, market(SELL, 3));
        w.algo(ALICE, AlgoOrderType::StopMarket, SELL, 9_000, 1);
        let log = if market_wide {
            let halt = setMarketStatusCall { marketId: MARKET_ID, status: 2 }.abi_encode();
            w.ok(ADMIN, &halt);
            let clear = cancelMarketOrdersCall { marketId: MARKET_ID }.abi_encode();
            trace(&w.ok(ADMIN, &clear).1)
        } else {
            let all = cancelAllOrdersCall { marketId: MARKET_ID }.abi_encode();
            let (ret, logs) = w.ok(ALICE, &all);
            let counts = cancelAllOrdersCall::abi_decode_returns(&ret).unwrap();
            assert_eq!((counts.cancelledOrders, counts.cancelledAlgoOrders), (3, 1));
            trace(&logs)
        };
        let gone = format!("a cancelled ({})", reason as u8);
        let cleared = format!("a resolved 0 ({CLEARED})");
        let leg = format!("a leg cancelled ({})", reason as u8);
        // The plain order in the middle of both walks: cancel-all's bid 9_900, bid 9_800, ask
        // 10_900; the market-wide cancel's ask, then the bids from the far end.
        let want = [&gone, &cleared, &gone, &gone, &cleared, &leg].map(String::as_str);
        assert_eq!(log, want, "market-wide: {market_wide}");
        assert!(!storage::has_open_orders(&mut w.ctx, ALICE, MARKET_ID).unwrap());
    }
}

/// A liquidation clears the entry and the legs an earlier entry left.
#[test]
fn a_liquidation_drops_the_triggers_and_the_legs() {
    let mut w = World::new();
    w.ok(ALICE, &setLeverageCall { marketId: MARKET_ID, leverage: 10 }.abi_encode());
    w.place(BOB, limit(SELL, MARK, 10));
    w.place(ALICE, market(BUY, 10).tpsl(TP, 1_000));
    w.place(ALICE, limit(BUY, 9_000, 10).tpsl(TP, 1_000));
    w.place(CAROL, limit(BUY, 9_000, 10));
    let log = w.mark(9_000);
    assert_eq!(
        log,
        [
            "a cancelled (3)",
            "a resolved 0 (3)",
            "a leg cancelled (3)",
            "a leg cancelled (3)",
            "a placed 10"
        ]
    );
    assert_eq!(w.amount(ALICE), 0);
}

/// An ADL winner's entry and legs go with its other orders. The bankrupt long meets no bid, so its
/// residual is closed against BOB's short.
#[test]
fn an_adl_drops_the_winners_triggers_and_legs() {
    let mut w = World::new();
    w.ok(ALICE, &setLeverageCall { marketId: MARKET_ID, leverage: 10 }.abi_encode());
    w.place(ALICE, limit(BUY, MARK, 10));
    w.place(BOB, market(SELL, 10).tpsl(1_000, 11_500));
    w.place(BOB, limit(SELL, 11_000, 3).tpsl(1_000, 11_500));
    assert_eq!(w.legs(BOB), [(BUY, 1_000, 10), (BUY, 11_500, 10)]);
    let log = w.mark(8_500);
    let bobs: Vec<_> = log.iter().filter(|l| l.starts_with("b ")).collect();
    assert_eq!(
        bobs,
        ["b cancelled (8)", "b resolved 0 (3)", "b leg cancelled (8)", "b leg cancelled (8)"]
    );
    assert_eq!((w.amount(ALICE), w.amount(BOB)), (0, 0));
}

// ── The quantity ──────────────────────────────────────────────────────────────

/// An entry that first closes an opposite position protects only what it opened: a taker's flip, a
/// maker's flip, and one that only reduces.
#[test]
fn closing_quantity_is_not_protected() {
    for (qty, opened) in [(15, 5), (10, 0), (6, 0)] {
        let outcome = if opened > 0 { ARMED } else { NOTHING_OPEN };
        let want = format!("a resolved {opened} ({outcome})");
        for maker in [false, true] {
            let mut w = World::new();
            w.place(BOB, limit(BUY, MARK, 10));
            w.place(ALICE, market(SELL, 10));
            let log = if maker {
                w.place(ALICE, limit(BUY, 9_900, qty).tpsl(TP, SL));
                w.place(CAROL, market(SELL, qty)).1
            } else {
                w.place(BOB, limit(SELL, MARK, qty));
                w.place(ALICE, market(BUY, qty).tpsl(TP, SL)).1
            };
            assert!(log.contains(&want), "{qty}, maker {maker}: {log:?}");
            assert_eq!(w.live(ALICE).len(), if opened > 0 { 2 } else { 0 });
        }
    }
}

/// Two entries of one maker in one match: the first closes the short, the second finishes closing
/// it and opens. Each gets what it opened itself.
#[test]
fn two_entries_of_one_maker_in_one_match() {
    let mut w = World::new();
    w.place(BOB, limit(BUY, MARK, 5));
    w.place(ALICE, market(SELL, 5));
    let first = w.place(ALICE, limit(BUY, 9_900, 3).tpsl(TP, 0)).0;
    let second = w.place(ALICE, limit(BUY, 9_890, 9).tpsl(TP, 0)).0;
    let (_, log) = w.place(CAROL, market(SELL, 10));
    assert_eq!(log, ["c placed 10".to_string(), format!("a resolved 0 ({NOTHING_OPEN})")]);
    assert!(w.order(first).is_none());
    let o = w.order(second).unwrap();
    assert_eq!((o.filled, o.attached.opened, o.position_generation), (7, 5, 1));
    let (_, log) = w.place(CAROL, market(SELL, 2));
    assert_eq!(log[1..], ["a resolved 7 (0)", "a TakeProfitMarket 7 @ 10500"]);
}

/// What an entry opened in a position that has ended does not count when it ends in the next one
/// (defect #62), and the count starts again when the entry itself fills in the new life.
#[test]
fn an_ended_life_does_not_count() {
    let open = |w: &mut World| {
        let (id, _) = w.place(ALICE, limit(BUY, 9_900, 20).tpsl(TP, 0));
        w.place(BOB, market(SELL, 8));
        w.place(BOB, limit(BUY, 9_950, 8)); // in front of the entry
        w.place(BOB, limit(SELL, 10_100, 100));
        w.place(ALICE, market(SELL, 8)); // flat: generation 1
        w.place(ALICE, market(BUY, 4)); // an unrelated long
        id
    };
    let mut w = World::new();
    let id = open(&mut w);
    let o = w.order(id).unwrap();
    assert_eq!((o.attached.opened, o.position_generation), (8, 0));
    let log = w.cancel(ALICE, id);
    assert_eq!(log, ["a cancelled (0)".to_string(), format!("a resolved 0 ({NOTHING_OPEN})")]);

    let mut w = World::new();
    let id = open(&mut w);
    w.place(CAROL, market(SELL, 5));
    let o = w.order(id).unwrap();
    assert_eq!((o.filled, o.attached.opened, o.position_generation), (13, 5, 1));
    assert_eq!(w.cancel(ALICE, id)[1], "a resolved 5 (0)");
}

/// The legs are never for more than is open: part of what the entry opened was closed by hand.
#[test]
fn the_quantity_is_bounded_by_the_position() {
    let mut w = World::new();
    let (id, _) = w.place(ALICE, limit(BUY, 9_900, 20).tpsl(TP, 0));
    w.place(BOB, market(SELL, 8));
    w.place(BOB, limit(BUY, 9_950, 5)); // in front of the entry
    w.place(ALICE, market(SELL, 5));
    assert_eq!(w.cancel(ALICE, id)[1], "a resolved 3 (0)");
}

/// A FOK fills its owner's own resting order. The taker's quantity is read off the stored and the
/// saved position, whatever the amount did in between; the own ask gains nothing.
#[test]
fn a_fok_against_its_owners_own_ask() {
    // The own ask is filled whole; or it is a larger one, with TP/SL, that rests on.
    for own in [10, 25] {
        let mut w = World::new();
        w.place(BOB, limit(SELL, 10_010, 5));
        w.place(ALICE, limit(BUY, 10_010, 5));
        assert_eq!(w.amount(ALICE), 5);
        w.place(BOB, limit(SELL, 10_020, 10));
        let mut ask = limit(SELL, 10_030, own);
        if own > 10 {
            ask = ask.tpsl(9_000, 11_000);
        }
        let (own_id, _) = w.place(ALICE, ask);
        let (_, log) = w.place(ALICE, limit(BUY, 10_030, 20).tpsl(TP, SL).tif(FOK));
        assert_eq!(w.amount(ALICE), 15);
        assert_eq!(pos(&mut w.ctx, ALICE).generation, 0, "no life ended on the way");
        // 5 before, 15 after: this order opened 10 (§4's rule; see also the taker_opened table).
        assert_eq!(log[2], "a resolved 10 (0)", "own ask {own}");
        if own > 10 {
            let o = w.order(own_id).unwrap();
            assert_eq!((o.filled, o.attached.opened), (10, 0));
        }
    }
}

/// [`crate::trading::taker_opened`] on every shape of a match.
#[test]
fn what_a_taker_opened() {
    use crate::trading::taker_opened;
    for (stored, saved, opened) in [
        (0, 0, 0),
        (0, 7, 7),
        (0, -7, 7),
        (5, 12, 7),
        (-5, -12, 7),
        (12, 5, 0),
        (5, 5, 0),
        (5, 0, 0),
        (5, -3, 3),
        (-5, 3, 3),
        (i64::MIN, i64::MAX, i64::MAX as u64),
        (0, i64::MIN, 1 << 63),
    ] {
        assert_eq!(taker_opened(stored, saved), opened, "{stored} -> {saved}");
    }
}

// ── One cancels the other ─────────────────────────────────────────────────────

/// ALICE long `entry` with TP/SL and `other` contracts more, bought without.
fn long_with_legs(entry: u64, other: u64) -> World {
    let mut w = World::new();
    w.place(BOB, limit(SELL, MARK, entry + other));
    if other != 0 {
        w.place(ALICE, market(BUY, other));
    }
    w.place(ALICE, market(BUY, entry).tpsl(TP, SL));
    assert_eq!(w.legs(ALICE), [(SELL, SL, entry), (SELL, TP, entry)]);
    w
}

/// Either leg closing its whole quantity cancels the other: 14 while other quantity is open, 11
/// from the match itself when the position is gone.
#[test]
fn a_leg_that_closes_everything_cancels_its_sibling() {
    for (mark, trigger) in [(TP, TP), (SL, SL)] {
        for (other, reason) in [(5, CancelReason::OcoSiblingFilled), (0, CancelReason::PositionClosed)]
        {
            let mut w = long_with_legs(10, other);
            w.place(BOB, limit(BUY, mark, 100));
            let log = w.mark(mark);
            let triggered = format!("a triggered {trigger}");
            let cancelled = format!("a leg cancelled ({})", reason as u8);
            assert_eq!(log, [triggered, "a placed 10".into(), cancelled]);
            assert_eq!(w.amount(ALICE), other as i64);
            assert!(w.live(ALICE).is_empty());
        }
    }
}

/// A thin book: the fired leg is spent, and the other now protects what is left.
#[test]
fn a_leg_that_closes_a_part_cuts_its_sibling() {
    let mut w = long_with_legs(10, 0);
    w.place(BOB, limit(BUY, SL, 4));
    let log = w.mark(SL);
    assert_eq!(
        log,
        ["a triggered 9500", "a placed 10", "a expired (0)", "a leg reduced to 6"]
    );
    assert_eq!((w.amount(ALICE), w.legs(ALICE)), (6, vec![(SELL, TP, 6)]));
    // The take-profit finds the position smaller than itself after a manual close, and ends it.
    w.place(BOB, limit(BUY, 9_400, 100));
    w.place(ALICE, market(SELL, 5));
    w.place(BOB, limit(BUY, TP, 100));
    assert_eq!(w.mark(TP), ["a triggered 10500", "a placed 1"]);
    assert_eq!(w.amount(ALICE), 0);
}

/// Nothing filled: the sibling is untouched, whether the child expired or was refused.
#[test]
fn a_leg_that_closes_nothing_leaves_its_sibling() {
    let mut w = long_with_legs(10, 0);
    assert_eq!(w.mark(SL), ["a triggered 9500", "a placed 10", "a expired (0)"], "no bid");
    assert_eq!(w.legs(ALICE), [(SELL, TP, 10)]);

    // Refused: a step size moved since makes the quantity 0 at the child's admission.
    let mut w = long_with_legs(10, 0);
    w.place(BOB, limit(BUY, SL, 100));
    let mut m = storage::load_market(&mut w.ctx, MARKET_ID).unwrap().unwrap();
    m.step_size = 100;
    storage::save_market(&mut w.ctx, &m).unwrap();
    let log = w.mark(SL);
    assert_eq!(log, ["a triggered 9500", "a leg cancelled (10)"]);
    assert_eq!(w.legs(ALICE), [(SELL, TP, 10)]);
}

/// The touch cap re-arms the fired leg for the rest, and the sibling follows it every time.
#[test]
fn a_touch_capped_leg_and_its_sibling_stay_equal() {
    let mut w = long_with_legs(100, 0);
    for _ in 0..100 {
        w.place(BOB, limit(BUY, SL, 1));
    }
    let log = w.mark(SL);
    assert_eq!(
        log,
        ["a triggered 9500", "a placed 100", "a expired (0)", "a leg reduced to 36"]
    );
    assert_eq!(w.legs(ALICE), [(SELL, SL, 36), (SELL, TP, 36)]);
    assert_eq!(w.drain(), ["a triggered 9500", "a placed 36", "a leg cancelled (11)"]);
    assert!(w.live(ALICE).is_empty());
}

/// So do the tranches of a leg larger than a `maxQuantity` lowered since.
#[test]
fn a_tranche_and_its_sibling_stay_equal() {
    let mut w = long_with_legs(100, 7);
    w.place(BOB, limit(BUY, SL, 200));
    let mut m = storage::load_market(&mut w.ctx, MARKET_ID).unwrap().unwrap();
    m.max_quantity = 60;
    storage::save_market(&mut w.ctx, &m).unwrap();
    assert_eq!(w.mark(SL), ["a triggered 9500", "a placed 60", "a leg reduced to 40"]);
    assert_eq!(w.legs(ALICE), [(SELL, SL, 40), (SELL, TP, 40)]);
    assert_eq!(w.drain(), ["a triggered 9500", "a placed 40", "a leg cancelled (14)"]);
    assert_eq!((w.amount(ALICE), w.live(ALICE).len()), (7, 0));
}

/// Cancelling one leg by hand leaves the other, which then fires alone.
#[test]
fn a_cancelled_leg_leaves_the_other_alone() {
    let mut w = long_with_legs(10, 3);
    let [tp_id, _] = w.live(ALICE)[..] else { panic!("two legs") };
    let input = cancelAlgoOrderCall { algoId: tp_id.into(), marketId: MARKET_ID }.abi_encode();
    assert_eq!(trace(&w.ok(ALICE, &input).1), ["a leg cancelled (0)"]);
    assert_eq!(w.legs(ALICE), [(SELL, SL, 10)]);
    w.place(BOB, limit(BUY, SL, 100));
    assert_eq!(w.mark(SL), ["a triggered 9500", "a placed 10"]);
}

/// Two entries' pairs are independent: one pair's fire touches the other pair only by ending the
/// position.
#[test]
fn pairs_do_not_mix() {
    let mut w = World::new();
    w.place(BOB, limit(SELL, MARK, 30));
    w.place(ALICE, market(BUY, 10).tpsl(TP, SL));
    w.place(ALICE, market(BUY, 20).tpsl(TP, 9_000));
    w.place(BOB, limit(BUY, SL, 100));
    assert_eq!(w.mark(SL), ["a triggered 9500", "a placed 10", "a leg cancelled (14)"]);
    assert_eq!(w.legs(ALICE), [(SELL, 9_000, 20), (SELL, TP, 20)]);
}

// ── The position ends ─────────────────────────────────────────────────────────

/// A close, a flip, by the owner's own order or by a maker fill: the legs go in that match, before
/// anything the same match creates. Plain conditionals stay.
#[test]
fn the_legs_end_with_the_position() {
    for flip in [0, 5] {
        for maker in [false, true] {
            let mut w = long_with_legs(10, 0);
            w.algo(ALICE, AlgoOrderType::StopMarket, SELL, 9_000, 10);
            let log = if maker {
                w.place(ALICE, limit(SELL, 10_100, 10 + flip).tpsl(9_000, 11_000));
                w.place(CAROL, market(BUY, 10 + flip)).1
            } else {
                w.place(BOB, limit(BUY, 9_900, 100));
                w.place(ALICE, market(SELL, 10 + flip).tpsl(9_000, 11_000)).1
            };
            let gone = log.iter().position(|l| l == "a leg cancelled (11)").unwrap();
            assert_eq!(log[gone + 1], "a leg cancelled (11)");
            if flip == 0 {
                assert_eq!(log[gone + 2], format!("a resolved 0 ({NOTHING_OPEN})"));
                assert_eq!(w.legs(ALICE), [(SELL, 9_000, 10)], "the plain stop");
            } else {
                assert_eq!(log[gone + 2], "a resolved 5 (0)");
                assert_eq!(
                    w.legs(ALICE),
                    [(BUY, 9_000, 5), (BUY, 11_000, 5), (SELL, 9_000, 10)]
                );
            }
        }
    }
}

/// The pass examines at most 128 conditional orders per match: the taker first, then the makers in
/// the order the match met them, stopping at the first list that does not fit. What it missed is
/// dead: spent with 11 at its trigger, or cancelled when the account's next position ends.
#[test]
fn the_position_end_pass_has_a_budget() {
    let mut w = World::new();
    // Five makers long 1 each, the taker CAROL short 5, each with one pair and plain conditionals
    // up to `held`. The taker's 12 and three times 32 leave room for 20: the fourth maker's list
    // does not fit, and the fifth's, which would, is not reached.
    let makers: Vec<Address> = (0..5).map(|i| user_addr(100 + i)).collect();
    w.users.extend(&makers);
    let hold = |w: &mut World, user: Address, side: u8, held: usize| {
        for _ in 2..held {
            // Out of reach of every mark used here.
            let trigger = if side == SELL { 5_000 } else { 15_000 };
            w.algo(user, AlgoOrderType::StopMarket, side, trigger, 1);
        }
    };
    w.place(BOB, limit(BUY, MARK, 5));
    w.place(CAROL, market(SELL, 5).tpsl(SL, TP));
    hold(&mut w, CAROL, BUY, 12);
    w.place(BOB, limit(SELL, MARK, 5));
    for (&m, held) in makers.iter().zip([32, 32, 32, 32, 2]) {
        fund(&mut w.ctx, m, RICH);
        w.place(m, market(BUY, 1).tpsl(TP, SL));
        hold(&mut w, m, SELL, held);
        w.place(m, limit(SELL, 10_100, 1));
    }
    let (_, log) = w.place(CAROL, limit(BUY, 10_100, 5).tif(IOC));
    assert_eq!(log[1..3], ["c leg cancelled (11)", "c leg cancelled (11)"], "the taker first");
    assert_eq!(log[3..], ["x leg cancelled (11)"; 6], "then three makers");
    assert_eq!(w.live(CAROL).len(), 10);
    for (&m, left) in makers.iter().zip([30, 30, 30, 32, 2]) {
        assert_eq!((w.amount(m), w.live(m).len()), (0, left));
    }

    // The fifth maker's take-profit fires on a new, unrelated position: spent, nothing closed. So
    // does the fourth's, on none.
    let late = makers[4];
    w.place(BOB, limit(SELL, 10_100, 10));
    w.place(late, market(BUY, 3));
    w.place(BOB, limit(BUY, TP, 100));
    let log = w.mark(TP);
    assert_eq!(log, ["x triggered 10500", "x leg cancelled (11)"].repeat(2));
    assert_eq!((w.amount(late), w.live(late).len()), (3, 1));
    // Its stop-loss goes when this position ends, though it was bound to the one before.
    let (_, log) = w.place(late, market(SELL, 3));
    assert_eq!(log, ["x placed 3", "x leg cancelled (11)"]);
}

/// A fired stop fills the closing orders of other accounts, whose own legs wait in the very level
/// the sweep is walking: they are cancelled by that match and passed over by the sweep.
#[test]
fn a_fire_can_cancel_legs_later_in_its_own_level() {
    let mut w = World::new();
    // ALICE long with a stop at 9_500; BOB short with a take-profit there, and a closing bid.
    w.place(ALICE, limit(BUY, MARK, 10).tpsl(0, SL));
    w.place(BOB, market(SELL, 10).tpsl(SL, 0));
    assert_eq!(w.legs(ALICE), [(SELL, SL, 10)]);
    assert_eq!(w.legs(BOB), [(BUY, SL, 10)]);
    w.place(BOB, limit(BUY, SL, 10));
    let log = w.mark(SL);
    assert_eq!(log, ["a triggered 9500", "a placed 10", "b leg cancelled (11)"]);
    assert_eq!((w.amount(ALICE), w.amount(BOB)), (0, 0));
}

// ── Where else an entry lives ─────────────────────────────────────────────────

/// Creation is accepted on a halted market and for a trigger the mark has passed; the next sweep
/// fires what is due.
#[test]
fn legs_are_created_whatever_the_market_says() {
    let mut w = World::new();
    let (id, _) = w.place(ALICE, limit(BUY, 9_900, 10).tpsl(TP, SL));
    w.place(BOB, market(SELL, 4));
    let status = |s| setMarketStatusCall { marketId: MARKET_ID, status: s }.abi_encode();
    w.ok(ADMIN, &status(2));
    storage::save_mark_price(&mut w.ctx, MARKET_ID, 9_000).unwrap();
    assert_eq!(w.cancel(ALICE, id)[1], "a resolved 4 (0)");
    w.ok(ADMIN, &status(0));
    w.place(BOB, limit(BUY, 9_000, 100));
    let log = w.mark(9_000);
    assert_eq!(log, ["a triggered 9500", "a placed 4", "a leg cancelled (11)"]);
}

/// The entry in the working set of a batch: the taker's own later items cancel and fill it, and the
/// legs see the position the batch has made so far.
#[test]
fn an_entry_that_ends_inside_its_owners_batch() {
    use crate::interface::IPerpDex::batchPlaceOrdersCall;
    let mut w = World::new();
    let (id, _) = w.place(ALICE, limit(BUY, 9_900, 10).tpsl(TP, SL));
    w.place(BOB, market(SELL, 4));
    w.place(BOB, limit(SELL, 10_100, 6));
    let item = |side, price, qty| PlaceItem {
        marketId: MARKET_ID,
        side,
        price,
        quantity: qty,
        orderType: 0,
        tif: IOC,
        clientOrderId: FixedBytes::default(),
        flags: 0,
    };
    // Buys 6 more, then meets its own bid with a sell: STP cancels the entry with 10 open.
    let orders = vec![item(BUY, 10_100, 6), item(SELL, 9_900, 1)];
    let (_, logs) = w.ok(ALICE, &batchPlaceOrdersCall { orders }.abi_encode());
    let log = trace(&logs);
    assert!(log.contains(&"a resolved 4 (0)".to_string()), "{log:?}");
    assert!(w.order(id).is_none());
    assert_eq!((w.amount(ALICE), w.legs(ALICE)), (10, vec![(SELL, SL, 4), (SELL, TP, 4)]));
}

/// Through `asSubAccount` the order and its legs are the sub's.
#[test]
fn a_sub_account_places_through_its_master() {
    let mut w = World::new();
    let create = createSubAccountCall { name: "desk".into() }.abi_encode();
    let sub = createSubAccountCall::abi_decode_returns(&w.ok(ALICE, &create).0).unwrap();
    w.users.push(sub);
    let give = internalTransferCall { to: sub, fromWallet: 1, toWallet: 1, amount: RICH / 2 };
    w.ok(ALICE, &give.abi_encode());
    w.place(BOB, limit(SELL, MARK, 10));
    let data = market(BUY, 10).tpsl(TP, SL).input().into();
    let call = asSubAccountCall { subAccount: sub, data }.abi_encode();
    let (_, logs) = w.ok(ALICE, &call);
    assert_eq!(
        trace(&logs)[2..],
        ["x resolved 10 (0)", "x TakeProfitMarket 10 @ 10500", "x StopMarket 10 @ 9500"]
    );
    assert_eq!(w.legs(sub).len(), 2);
    assert!(w.live(ALICE).is_empty());
}

// ── Random sequences ──────────────────────────────────────────────────────────

/// Hundreds of mixed calls per seed on one crowded book, [`World::check`] after each; at the end
/// everything is cancelled and nothing is left behind. The counters say the interesting ends were
/// reached.
#[test]
fn random_sequences_keep_every_invariant() {
    let mut seen: BTreeMap<String, u32> = BTreeMap::new();
    for seed in 0..12u64 {
        let mut state = 0x9E37_79B9_7F4A_7C15u64.wrapping_mul(seed + 1);
        let mut below = |n: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % n
        };
        let mut w = World::new();
        let mut ids: Vec<(Address, Id)> = Vec::new();
        let mut now = MARK;
        for _ in 0..400 {
            let user = USERS[below(4) as usize];
            let log = match below(20) {
                0..=11 => {
                    let side = below(2) as u8;
                    let tick_off = |n: u64| n * TK;
                    let price = now - 200 + tick_off(below(40));
                    let mut ask = limit(side, price, 1 + below(30)).tif(below(4) as u8);
                    if below(4) == 0 {
                        ask = market(side, 1 + below(30));
                    }
                    ask.flags = (below(3) as u8) << 2;
                    if below(3) != 0 {
                        let far = |up: bool, n: u64| {
                            if up { now + 200 + tick_off(n) } else { now - 210 - tick_off(n) }
                        };
                        let up = side == BUY;
                        let tp = if below(4) == 0 { 0 } else { far(up, below(20)) };
                        let sl = if below(4) == 0 { 0 } else { far(!up, below(20)) };
                        ask = ask.tpsl(tp, sl);
                    }
                    match w.send(user, &ask.input()) {
                        Ok((ret, logs)) => {
                            ids.push((user, ret[..32].try_into().unwrap()));
                            trace(&logs)
                        }
                        Err(_) => continue,
                    }
                }
                12..=14 if !ids.is_empty() => {
                    let (owner, id) = ids.swap_remove(below(ids.len() as u64) as usize);
                    let input =
                        cancelOrderCall { orderId: id.into(), marketId: MARKET_ID }.abi_encode();
                    match w.send(owner, &input) {
                        Ok((_, logs)) => trace(&logs),
                        Err(_) => continue,
                    }
                }
                15 if below(6) == 0 => {
                    let all = cancelAllOrdersCall { marketId: MARKET_ID }.abi_encode();
                    trace(&w.ok(user, &all).1)
                }
                _ => {
                    now = MARK - 500 + below(100) * TK;
                    w.mark(now)
                }
            };
            for line in log {
                // Without the user and the numbers in front of the code.
                let words: Vec<&str> = line.split(' ').skip(1).collect();
                let key = words.iter().filter(|x| x.parse::<u64>().is_err());
                *seen.entry(key.copied().collect::<Vec<_>>().join(" ")).or_default() += 1;
            }
        }
        for u in USERS {
            let all = cancelAllOrdersCall { marketId: MARKET_ID }.abi_encode();
            w.ok(u, &all);
        }
        assert!(w.pending.is_empty());
        let total: i64 = USERS.iter().map(|u| w.amount(*u)).sum();
        assert_eq!(total, 0);
    }
    for (what, at_least) in [
        ("resolved (0)", 200),
        ("resolved (1)", 50),
        ("resolved (2)", 20),
        ("resolved (3)", 10),
        ("leg reduced to", 10),
        ("leg cancelled (11)", 100),
        ("leg cancelled (14)", 10),
        ("cancelled (9)", 50),
    ] {
        let n = seen.get(what).copied().unwrap_or(0);
        assert!(n >= at_least, "{what}: only {n} — {seen:?}");
    }
}
