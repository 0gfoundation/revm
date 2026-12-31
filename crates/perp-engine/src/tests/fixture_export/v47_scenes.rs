//! (n) **v47 scenes** — the round's new calls and rules (`docs/perpdex-v47-modify-order-spec.md`,
//! `docs/perpdex-v47-attached-tpsl-spec.md`, `docs/perpdex-v47-batch-price-spec.md`),
//! deterministic fixtures for perpdex-perf's replay harness, one module per topic:
//!
//! * [`modify_order`] — `modifyOrder(+Signed)`;
//! * [`position_end`] — the conditionals that end with their position (reason 11);
//! * [`position_end_budget`] — the same where one match has more of them than it may look at;
//! * [`attached_tpsl`] — `placeOrderWithTpsl(+Signed)`: what becomes of an entry's TP/SL;
//! * [`attached_quantity`] — how much of a position the legs it leaves behind are for;
//! * [`attached_legs`] — the legs it left behind: one cancels the other;
//! * [`batch_push`] — `updateIndexPrices`: six markets in one call;
//! * [`batch_faults`] — the same with an engine fault in each stage.
//!
//! What they share is here: calldata builders, the setup of a scene, and [`Scene`], which names
//! every order and turns the logs of a call into short lines ([`Scene::trace`]), so that a scene
//! can state the whole order stream of a call, in order, and each row's order. Their checkpoints
//! carry the v47 reads ([`Recorder::record_v47_reads`]). All markets have 0 base and 2 price
//! decimals, a tick of a cent (one scene has 5) and a step of one contract, and start at $100.
use alloy_sol_types::SolEventInterface;

use super::*;
use crate::account::signing::{put, write_signed_header};
use crate::interface::IPerpDex::{
    cancelAlgoOrderCall, cancelAllOrdersCall, cancelMarketOrdersCall, getOrderTpslCall,
    modifyOrderCall, modifyOrderSignedCall, placeOrderWithTpslCall, placeOrderWithTpslSignedCall,
    setMarketStatusCall, updateIndexPricesCall,
};

pub(in crate::tests) mod attached_legs;
pub(in crate::tests) mod attached_quantity;
pub(in crate::tests) mod attached_tpsl;
pub(in crate::tests) mod batch_faults;
pub(in crate::tests) mod batch_push;
pub(in crate::tests) mod modify_order;
pub(in crate::tests) mod position_end;
pub(in crate::tests) mod position_end_budget;

const CHAIN_ID: u64 = 1;
const ADMIN: Address = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
const ORACLE: Address = address!("0000000000000000000000000000000000000c1e");
const USD: u64 = 1_000_000;
const BUY: u8 = 0;
const SELL: u8 = 1;
const GTC: u8 = 0;
const IOC: u8 = 1;
const POST_ONLY: u8 = 3;
const RO: u8 = 0b01;
/// STP mode EXPIRE_TAKER.
const EXPIRE_TAKER: u8 = 0b0100;
/// `placeAlgoOrder`'s flag bit 1.
const CLOSE_POSITION: u8 = 0b10;
const ISOLATED: u8 = 1;
/// `AlgoOrderType`: the limit stop, the market pair, the trailing stop.
const STOP: u8 = 0;
const STOP_MARKET: u8 = 1;
const TAKE_PROFIT_MARKET: u8 = 3;
const TRAILING: u8 = 4;
/// The first block's time, a multiple of every interval here.
const T0: u64 = 3_600;
const RECV: u64 = 60;

/// Every market prices in cents (`priceDecimals` 2) and trades whole contracts.
const fn px(dollars: u64) -> u64 {
    dollars * 100
}

/// A price that is not a whole number of dollars.
const fn cents(dollars: u64, cents: u64) -> u64 {
    px(dollars) + cents
}

// ── Calldata ───────────────────────────────────────────────────────────────────────────────────

fn limit(m: u64, side: u8, price: u64, qty: u64, tif: u8, flags: u8) -> Vec<u8> {
    placeOrderCall {
        marketId: m,
        side,
        price,
        quantity: qty,
        orderType: 0,
        tif,
        clientOrderId: FixedBytes::default(),
        flags,
    }
    .abi_encode()
}

fn market(m: u64, side: u8, qty: u64, flags: u8) -> Vec<u8> {
    placeOrderCall {
        marketId: m,
        side,
        price: 0,
        quantity: qty,
        orderType: 1,
        tif: IOC,
        clientOrderId: FixedBytes::default(),
        flags,
    }
    .abi_encode()
}

/// A GTC limit order that carries TP/SL (0 = none).
fn tpsl_order(
    m: u64,
    side: u8,
    price: u64,
    qty: u64,
    tp: u64,
    sl: u64,
) -> placeOrderWithTpslCall {
    placeOrderWithTpslCall {
        marketId: m,
        side,
        price,
        quantity: qty,
        orderType: 0,
        tif: GTC,
        clientOrderId: FixedBytes::default(),
        flags: 0,
        tpTriggerPrice: tp,
        slTriggerPrice: sl,
    }
}

/// [`tpsl_order`], encoded.
fn entry(m: u64, side: u8, price: u64, qty: u64, tp: u64, sl: u64) -> Vec<u8> {
    tpsl_order(m, side, price, qty, tp, sl).abi_encode()
}

/// A GTC conditional order. `price` is the limit of a [`STOP`] and the callback rate of a
/// [`TRAILING`], whose `trigger` is its activation price (0 = now).
fn algo(m: u64, kind: u8, side: u8, trigger: u64, price: u64, qty: u64, flags: u8) -> Vec<u8> {
    placeAlgoOrderCall {
        algoType: 0,
        marketId: m,
        side,
        orderType: kind,
        triggerPrice: trigger,
        price,
        quantity: qty,
        tif: 0,
        workingType: 0,
        clientAlgoId: FixedBytes::default(),
        flags,
    }
    .abi_encode()
}

fn cancel(m: u64, id: Id) -> Vec<u8> {
    cancelOrderCall { orderId: id.into(), marketId: m }.abi_encode()
}

/// `modifyOrder` of `id` to `price` and `total`, its TP/SL kept.
fn to(id: Id, price: u64, total: u64) -> modifyOrderCall {
    modifyOrderCall {
        orderId: id.into(),
        price,
        totalQuantity: total,
        tpslMode: 0,
        tpTriggerPrice: 0,
        slTriggerPrice: 0,
    }
}

fn cancel_all(m: u64) -> Vec<u8> {
    cancelAllOrdersCall { marketId: m }.abi_encode()
}

/// `updateIndexPrices` of `items`, `(market, index)`.
fn batch(ts: u64, items: &[(u64, u64)]) -> Vec<u8> {
    let (ids, prices) = items.iter().copied().unzip();
    updateIndexPricesCall { marketIds: ids, indexPrices: prices, timestamp: ts }.abi_encode()
}

fn rows<E: SolEvent>(logs: &[Log]) -> Vec<E> {
    logs.iter()
        .filter(|l| l.data.topics()[0] == E::SIGNATURE_HASH)
        .map(|l| E::decode_raw_log(l.data.topics(), &l.data.data).unwrap())
        .collect()
}

/// The ids the take-profit and the stop-loss of entry `id` have or will have:
/// `h = keccak256(id ‖ 0x01)` with the top bit of its first byte cleared and set.
fn leg_ids(id: Id) -> (Id, Id) {
    let mut tp = primitives::keccak256([id.as_slice(), &[1]].concat()).0;
    let mut sl = tp;
    tp[0] &= 0x7f;
    sl[0] |= 0x80;
    (tp, sl)
}

// ── A scene ────────────────────────────────────────────────────────────────────────────────────

/// The chain being recorded, the names the asserts call its orders by, and what the last call did.
struct Scene {
    r: Recorder,
    /// The EOA that sends the getter calls a scene records ([`Scene::queue`]).
    reader: Address,
    names: BTreeMap<Id, String>,
    /// KEY calls so far ([`Scene::key`]).
    keyed: u64,
    /// The logs of the last call.
    logs: Vec<Log>,
}

impl Scene {
    /// Block 1 with everybody's money in: the roles, `markets` ([`Scene::add_market`]) and, for
    /// each of `actors`, its dollars from the vault to its perp wallet. The oracle has pushed
    /// nothing yet.
    fn new(markets: &[u64], reader: Address, actors: &[(Address, &str, u64)]) -> Scene {
        let mut r = Recorder::new(T0, CHAIN_ID);
        r.record_v47_reads();
        r.actor(ADMIN, "admin_fee_recipient");
        r.actor(ORACLE, "oracle");
        for &(u, label, dollars) in actors {
            r.actor(u, label);
            r.mint(u, dollars * USD);
        }
        r.markets = markets.to_vec();
        r.ok(ADMIN, &initAdminCall { admin: ADMIN }.abi_encode());
        r.init_vault(ADMIN);
        r.ok(ADMIN, &setOracleAddressCall { oracle: ORACLE }.abi_encode());
        let mut s =
            Scene { r, reader, names: BTreeMap::new(), keyed: 0, logs: Vec::new() };
        for &m in markets {
            s.add_market(m);
        }
        for &(u, _, dollars) in actors.iter().filter(|a| a.2 > 0) {
            s.r.deposit(u, dollars * USD);
            s.r.ok(u, &transferToPerpCall { amount: dollars * USD }.abi_encode());
        }
        s
    }

    /// `addMarket` ($100, 15 s windows, no funding, no clearance fee, the widest band, no minimum
    /// notional, no fees) with one 5x tier (10% maintenance).
    fn add_market(&mut self, m: u64) {
        let add = addMarketCall {
            marketId: m,
            baseDecimals: 0,
            priceDecimals: 2,
            tickSize: 1,
            stepSize: 1,
            minQuantity: 1,
            maxQuantity: 1_000_000,
            maxPrice: 100_000_000,
            priceUpdateInterval: 15,
            fundingInterval: 0,
            interestRate: 0,
            liquidationFeeRateBps: 0,
            initialMarkPrice: px(100),
            priceBandBps: crate::math::MAX_PRICE_BAND_BPS,
        };
        self.r.ok(ADMIN, &add.abi_encode());
        let tiers = setMarginTiersCall {
            marketId: m,
            lowerBounds: vec![0],
            maxLeverages: vec![5],
            maintMarginRatesPpm: vec![0],
            notionalCap: 0,
        };
        self.r.ok(ADMIN, &tiers.abi_encode());
        let min = setMarketMinNotionalCall { marketId: m, minNotional: 0 };
        self.r.ok(ADMIN, &min.abi_encode());
    }

    /// `updateMarket` with [`Scene::add_market`]'s values but for the largest order and the band.
    fn update_market(&mut self, m: u64, max_quantity: u64, band_bps: u32) {
        self.change_market(m, |u| {
            u.maxQuantity = max_quantity;
            u.priceBandBps = band_bps;
        });
    }

    /// `updateMarket` with [`Scene::add_market`]'s values but for what `change` sets.
    fn change_market(&mut self, m: u64, change: impl FnOnce(&mut updateMarketCall)) {
        let mut update = updateMarketCall {
            marketId: m,
            tickSize: 1,
            stepSize: 1,
            minQuantity: 1,
            maxQuantity: 1_000_000,
            maxPrice: 100_000_000,
            priceUpdateInterval: 15,
            fundingInterval: 0,
            interestRate: 0,
            liquidationFeeRateBps: 0,
            priceBandBps: crate::math::MAX_PRICE_BAND_BPS,
        };
        change(&mut update);
        self.r.ok(ADMIN, &update.abi_encode());
    }

    /// Starts the block `T0 + dt`.
    fn block(&mut self, dt: u64) {
        self.r.next_block(T0 + dt);
    }

    /// Makes the next call a KEY call: a fault sweep sweeps it whatever its stride (amendment T3).
    /// A no-op without `fault-inject`.
    fn key(&mut self) -> &mut Scene {
        self.keyed += 1;
        #[cfg(feature = "fault-inject")]
        crate::tests::fault_sweep::sweep_next_call();
        self
    }

    /// A call that must succeed; what it did, as [`Scene::trace`].
    #[track_caller]
    fn ok(&mut self, from: Address, input: &[u8]) -> Vec<String> {
        self.logs = self.r.ok(from, input);
        self.trace()
    }

    #[track_caller]
    fn refused(&mut self, from: Address, input: &[u8], expect: &str) {
        self.r.refused(from, input, expect);
    }

    /// [`Scene::ok`] of a call that returns the id of a new order or conditional, which the asserts
    /// then call `name` (and the legs of its TP/SL `name.tp` / `name.sl`). Returns both.
    #[track_caller]
    fn place(&mut self, name: &str, from: Address, input: &[u8]) -> (Id, Vec<String>) {
        self.logs = self.r.ok(from, input);
        let id: Id = self.r.last_ret[..32].try_into().unwrap();
        self.name(name, id);
        (id, self.trace())
    }

    fn name(&mut self, name: &str, id: Id) {
        assert!(self.names.values().all(|n| n != name), "{name} is taken");
        let (tp, sl) = leg_ids(id);
        let (tp_name, sl_name) = (format!("{name}.tp"), format!("{name}.sl"));
        for (id, name) in [(id, name.into()), (tp, tp_name), (sl, sl_name)] {
            let known = self.names.insert(id, name);
            assert!(known.is_none(), "an id with two names: {known:?}");
        }
    }

    /// The order the asserts call `name`.
    fn id(&self, name: &str) -> Id {
        *self.names.iter().find(|(_, n)| *n == name).expect("a name of this scene").0
    }

    /// The oracle pushes `index` on `m` at the open block's own time.
    #[track_caller]
    fn push(&mut self, m: u64, index: u64) -> Vec<String> {
        let u = updateIndexPriceCall { marketId: m, indexPrice: index, timestamp: self.r.h.now };
        self.ok(ORACLE, &u.abi_encode())
    }

    /// The oracle pushes `items`, `(market, index)` in ascending id, in one call at `ts`.
    #[track_caller]
    fn push_all(&mut self, ts: u64, items: &[(u64, u64)]) -> Vec<String> {
        self.ok(ORACLE, &batch(ts, items))
    }

    /// The orders at one price, first in the queue first: `getBookLevel`, sent by the reader as a
    /// call, so that the fixture shows the level right there and not only at its checkpoints.
    #[track_caller]
    fn queue(&mut self, m: u64, side: u8, price: u64) -> Vec<String> {
        self.r.ok(self.reader, &getBookLevelCall { marketId: m, side, price }.abi_encode());
        let ids = getBookLevelCall::abi_decode_returns(&self.r.last_ret).unwrap();
        ids.iter().map(|id| self.names[&id.0].clone()).collect()
    }

    /// `(quantity, filled, price)` of a live order.
    fn order(&mut self, id: Id) -> (u64, u64, u64) {
        let o = self.r.view(&getOrderCall { orderId: id.into(), marketId: 0 });
        (o.quantity, o.filled, o.price)
    }

    /// The two triggers `getOrderTpsl` reports, checked against the ids it reports for their legs.
    fn tpsl(&mut self, id: Id) -> (u64, u64) {
        let t = self.r.view(&getOrderTpslCall { orderId: id.into() });
        let (tp, sl) = leg_ids(id);
        let leg = |trigger: u64, id: Id| if trigger == 0 { Id::default() } else { id };
        assert_eq!(t.tpAlgoId.0, leg(t.tpTriggerPrice, tp));
        assert_eq!(t.slAlgoId.0, leg(t.slTriggerPrice, sl));
        (t.tpTriggerPrice, t.slTriggerPrice)
    }

    /// `u`'s conditional orders on `m`, in its list's order.
    fn algos(&mut self, u: Address, m: u64) -> Vec<String> {
        let ids = self.r.view(&getOpenAlgoOrdersCall { user: u, marketId: m });
        ids.iter().map(|id| self.names[&id.0].clone()).collect()
    }

    fn amount(&mut self, u: Address, m: u64) -> i64 {
        self.r.view(&getPositionCall { user: u, marketId: m }).amount
    }

    /// `u`'s stored perp wallet, in quote units.
    fn wallet(&mut self, u: Address) -> i128 {
        self.r.view(&getAccountMarginCall { user: u, marketIds: vec![] }).totalCrossWalletBalance
    }

    /// `u`'s available balance, in quote units.
    fn available(&mut self, u: Address) -> i128 {
        self.r.view(&getAccountCall { user: u }).availableBalance
    }

    fn who(&self, u: Address) -> String {
        let label = self.r.actors.iter().find(|(a, _)| *a == u).map(|(_, l)| l.as_str());
        label.unwrap_or("?").split('_').next().unwrap().to_string()
    }

    /// What the last call did to orders, conditionals, positions and marks: one line per row, in
    /// log order, orders by the names of the scene (`?` = none, a liquidation's own) and accounts
    /// by the first word of their label, with the market where the scene has several. Balances and
    /// settings are left out.
    fn trace(&self) -> Vec<String> {
        use I::IPerpDexEvents as E;
        let id = |id: FixedBytes<32>| self.names.get(&id.0).map_or("?", String::as_str);
        let usd = |cents: u64| format!("{}.{:02}", cents / 100, cents % 100);
        let on = |m: u64| match self.r.markets.len() {
            1 => String::new(),
            _ => format!(" on m{m}"),
        };
        self.logs
            .iter()
            .filter_map(|l| {
                Some(match E::decode_raw_log(l.data.topics(), &l.data.data).unwrap() {
                    E::OrderPlaced(e) => {
                        format!("{} placed {} @ {}", id(e.orderId), e.quantity, usd(e.price))
                    }
                    E::OrderModified(e) => format!(
                        "{} modified {}/{} @ {}",
                        id(e.orderId),
                        e.filledQuantity,
                        e.quantity,
                        usd(e.price),
                    ),
                    E::OrderRested(e) => {
                        format!("{} rested {} @ {}", id(e.orderId), e.quantity, usd(e.price))
                    }
                    E::OrderCancelled(e) => format!("{} cancelled ({})", id(e.orderId), e.reason),
                    E::OrderExpired(e) => format!(
                        "{} expired {}+{} ({})",
                        id(e.orderId),
                        e.filledQuantity,
                        e.expiredQuantity,
                        e.reason,
                    ),
                    E::Trade(e) => format!(
                        "{} x {} {} @ {}",
                        id(e.takerOrderId),
                        id(e.makerOrderId),
                        e.quantity,
                        usd(e.price),
                    ),
                    E::OrderTpslAttached(e) => format!(
                        "{} tpsl {}/{}",
                        id(e.orderId),
                        usd(e.tpTriggerPrice),
                        usd(e.slTriggerPrice),
                    ),
                    E::OrderTpslResolved(e) => {
                        format!("{} resolved {} ({})", id(e.orderId), e.quantity, e.outcome)
                    }
                    E::AlgoOrderPlaced(e) => {
                        format!("{} armed {} @ {}", id(e.algoId), e.quantity, usd(e.triggerPrice))
                    }
                    E::AlgoOrderActivated(e) => {
                        format!("{} activated, stop {}", id(e.algoId), usd(e.stopPrice))
                    }
                    E::AlgoOrderTriggered(e) => {
                        format!("{} fired @ {}", id(e.algoId), usd(e.triggerPrice))
                    }
                    E::AlgoOrderReduced(e) => format!("{} cut to {}", id(e.algoId), e.quantity),
                    E::AlgoOrderCancelled(e) => format!("{} ended ({})", id(e.algoId), e.reason),
                    E::PositionChanged(e) => {
                        format!("{} holds {}{}", self.who(e.user), e.amount, on(e.marketId))
                    }
                    E::Liquidation(e) => {
                        format!("{} liquidated {}{}", self.who(e.user), e.amount, on(e.marketId))
                    }
                    E::Adl(e) => format!(
                        "{} adl {} {} @ {}{}",
                        self.who(e.liquidatedUser),
                        self.who(e.adlUser),
                        e.qty,
                        usd(e.price),
                        on(e.marketId),
                    ),
                    E::CrossLiquidationStarted(e) => format!("{} episode", self.who(e.user)),
                    E::CrossLiquidationEnded(e) => format!("{} episode over", self.who(e.user)),
                    E::MarkPriceUpdated(e) => format!("mark {} {}", e.marketId, usd(e.markPrice)),
                    E::FundingRateComputed(e) => {
                        format!("funding {} {}", e.marketId, e.fundingRate)
                    }
                    E::SweepItemSkipped(e) => format!(
                        "{} skipped{} kind {} quarantined {}: {}",
                        self.who(e.user),
                        on(e.marketId),
                        e.kind,
                        e.quarantined,
                        e.reason,
                    ),
                    E::SweepBacklog(e) => format!(
                        "backlog {} more {} legs {}",
                        e.marketId, e.moreRemaining, e.deferredLegs,
                    ),
                    E::IndexPriceStepSkipped(e) => {
                        format!("skipped {} stage {}: {}", e.marketId, e.stage, e.reason)
                    }
                    _ => return None,
                })
            })
            .collect()
    }

    /// Ends the scene: the last checkpoint, `end`, after exactly `key_calls` KEY calls.
    fn finish(mut self, key_calls: u64) -> Recorder {
        assert_eq!(self.keyed, key_calls, "the key calls the sweeps count on");
        self.r.checkpoint("end");
        self.r
    }
}
