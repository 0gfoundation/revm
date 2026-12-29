//! **A price level lists exactly its live orders** (v47), written from the specification
//! (`docs/perpdex-v47-level-prune-spec.md`, v0.2), section 7 items 1 to 6. The rule held here
//! (section 2): an order that leaves the book takes its own id out of its level in the same step, so
//! `LevelBlob::ids` is the level's live orders, each once, in time priority, and `count` is their
//! number.
//!
//! Every call goes through the full shell on an [`InMemoryHost`], one transaction each (except in the
//! checkpoint tests).
//!
//! # What every call is held to ([`Book::call`])
//!
//! * [`Model`] rebuilds the arrival order of every level from the EVENTS ALONE: an order joins the
//!   back at `OrderRested` and leaves at `OrderCancelled`, at `OrderModified` or with the `Trade`
//!   that fills it. It never reads a level;
//! * every level there has ever been lists exactly the model's orders in the model's order, and its
//!   count is their number; the price indexes list exactly the levels that have orders; every live
//!   order has its record;
//! * a fill, and a cancel by the match walk, meets the first order of the best level;
//! * a refused call logs nothing, changes no level and has declared every write it made.
//!
//! Now and then, and at the end of every block, the views, the owners' own lists and the stored bytes
//! are compared as well ([`Book::views`], [`Book::block`]).
//!
//! The model notes by which path each order left, from which place in its level, and how many left
//! together ([`Taken`]). The random runs print that table and assert that every path did it often.
//!
//! # Map (the numbers are those of section 7)
//!
//! 2, 4 one order at each place, every set of orders of a level, several levels, fills afterwards ·
//! 1 seeded random runs · 5 rollback: checkpoints, the store's ops alone, a fault at every write and
//! at every read · 6 levels that break the rule.
//!
//! Item 3, the differential against e1263a97, runs this file in both trees and is not part of it.

use std::collections::{BTreeMap, BTreeSet};

use alloy_sol_types::{SolCall, SolError, SolEvent};
use ed25519_dalek::{Signer, SigningKey};
use perp_core::codec::{decode, unpack_level, LevelBlob};
use perp_core::keys::{
    ask_level_key, ask_prices_key, bid_level_key, bid_prices_key, is_replay_guard_key, order_key,
};
use perp_core::typed_store::{Resident, TypedPerpStore};
use primitives::{address, keccak256, Address, Bytes, FixedBytes, B256, U256};

use crate::host::{InMemoryHost, PerpHost};
use crate::interface::IPerpDex::*;
use crate::types::{AccountUpdateReason, MarginTiers, Market, Order, OrderStatus, Side};
use crate::{run_perp_dex_call, storage, PerpError};

// ═════════════════════════════════════════════════════════════════════════════════════════════
// Constants
// ═════════════════════════════════════════════════════════════════════════════════════════════

const ALICE: Address = address!("1111111111111111111111111111111111111111");
const BOB: Address = address!("2222222222222222222222222222222222222222");
const CAROL: Address = address!("3333333333333333333333333333333333333333");
/// The other side of the trades that set a scene; also the relayer of the signed calls.
const HOUSE: Address = address!("4444444444444444444444444444444444444444");
/// Is liquidated, or short of margin.
const VICTIM: Address = address!("5555555555555555555555555555555555555555");
/// Places and cancels.
const CHURN: Address = address!("6666666666666666666666666666666666666666");
const ADMIN: Address = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
const USERS: [Address; 6] = [ALICE, BOB, CAROL, HOUSE, VICTIM, CHURN];

const M: u64 = 1;
/// A second market with the same prices: only the random runs use it.
const M2: u64 = 2;
/// $100.00 at `price_decimals` 2. The default 10 % band is 9_000 ..= 11_000.
const MARK: u64 = 10_000;
const TICK: u64 = 10;
/// One contract at price `p` is worth `p · UNIT` quote units.
const UNIT: i64 = 10_000;
/// $1e9.
const RICH: i64 = 1_000_000_000_000_000;
const GAS: u64 = 30_000_000;
const INTERVAL: u64 = 15;
const T0: u64 = 1_500;
const CHAIN: u64 = 7;

const BUY: u8 = 0;
const SELL: u8 = 1;
const LIMIT: u8 = 0;
const MARKET: u8 = 1;
const GTC: u8 = 0;
const IOC: u8 = 1;
const FOK: u8 = 2;
const PO: u8 = 3;
/// `flags`.
const RO: u8 = 0b0001;
const CLOSE_POSITION: u8 = 0b0010;
const EXPIRE_TAKER: u8 = 0b0100;
const EXPIRE_BOTH: u8 = 0b1000;
/// `AlgoOrderType`.
const STOP: u8 = 0;
const STOP_MARKET: u8 = 1;
const TAKE_PROFIT: u8 = 2;
const TAKE_PROFIT_MARKET: u8 = 3;
const TRAILING: u8 = 4;

/// `CancelReason`.
const R_USER: u8 = 0;
const R_COVER: u8 = 1;
const R_INSOLVENT: u8 = 2;
const R_LIQUIDATION: u8 = 3;
const R_BAND: u8 = 4;
const R_SHRANK: u8 = 5;
const R_WOULD_OPEN: u8 = 6;
const R_OVERTAKEN: u8 = 7;
const R_ADL: u8 = 8;
const R_STP: u8 = 9;
const R_MARKET: u8 = 13;

// ═════════════════════════════════════════════════════════════════════════════════════════════
// Ids, levels, calldata
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// An order id; `Debug` shows the first four bytes.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Id([u8; 32]);

impl std::fmt::Debug for Id {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "#{:02x}{:02x}{:02x}{:02x}", self.0[0], self.0[1], self.0[2], self.0[3])
    }
}

impl From<Id> for FixedBytes<32> {
    fn from(id: Id) -> Self {
        FixedBytes(id.0)
    }
}

/// A price level.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    m: u64,
    side: u8,
    price: u64,
}

impl Key {
    fn at(self, price: u64) -> Key {
        Key { price, ..self }
    }
    fn stored(self) -> B256 {
        if self.side == BUY {
            bid_level_key(self.m, self.price)
        } else {
            ask_level_key(self.m, self.price)
        }
    }
}

/// The side of the level under test; everything else is mirrored from it.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Dir(u8);

const DIRS: [Dir; 2] = [Dir(BUY), Dir(SELL)];

impl Dir {
    fn close(self) -> u8 {
        1 - self.0
    }
    /// The price `k` away from the mark, up for a BUY and down for a SELL: a negative `k` rests.
    fn p(self, k: i64) -> u64 {
        (MARK as i64 + (1 - 2 * i64::from(self.0)) * k) as u64
    }
    /// The level under test: 1 % on its passive side of the mark.
    fn key(self) -> Key {
        Key { m: M, side: self.0, price: self.p(-100) }
    }
    /// The price on the other side of the book that meets a fill at the mark.
    fn mark(self) -> Key {
        Key { m: M, side: self.0, price: MARK }
    }
    /// An index price that leaves this side's levels near the mark outside the band.
    fn far_index(self) -> u64 {
        if self.0 == BUY {
            8_900
        } else {
            11_300
        }
    }
}

fn key_of(user: Address) -> SigningKey {
    SigningKey::from_bytes(&keccak256(user.as_slice()).0)
}

fn item(at: Key, qty: u64, tif: u8, flags: u8) -> PlaceItem {
    PlaceItem {
        marketId: at.m,
        side: at.side,
        price: at.price,
        quantity: qty,
        orderType: LIMIT,
        tif,
        clientOrderId: FixedBytes([0xc1; 16]),
        flags,
    }
}

fn place(at: Key, qty: u64, tif: u8, flags: u8) -> Vec<u8> {
    let i = item(at, qty, tif, flags);
    placeOrderCall {
        marketId: i.marketId,
        side: i.side,
        price: i.price,
        quantity: i.quantity,
        orderType: i.orderType,
        tif,
        clientOrderId: i.clientOrderId,
        flags,
    }
    .abi_encode()
}

fn batch_place(orders: Vec<PlaceItem>) -> Vec<u8> {
    batchPlaceOrdersCall { orders }.abi_encode()
}

fn market_order(m: u64, side: u8, qty: u64, flags: u8) -> Vec<u8> {
    placeOrderCall {
        marketId: m,
        side,
        price: 0,
        quantity: qty,
        orderType: MARKET,
        tif: IOC,
        clientOrderId: FixedBytes([0xc1; 16]),
        flags,
    }
    .abi_encode()
}

/// An order with TP/SL (0: none).
fn entry(at: Key, qty: u64, tif: u8, tp: u64, sl: u64) -> Vec<u8> {
    placeOrderWithTpslCall {
        marketId: at.m,
        side: at.side,
        price: at.price,
        quantity: qty,
        orderType: LIMIT,
        tif,
        clientOrderId: FixedBytes([0xc1; 16]),
        flags: 0,
        tpTriggerPrice: tp,
        slTriggerPrice: sl,
    }
    .abi_encode()
}

/// A conditional order: `at` is its side and, for the limit pair, where it rests once triggered.
fn algo(at: Key, order_type: u8, trigger: u64, qty: u64, flags: u8) -> Vec<u8> {
    placeAlgoOrderCall {
        algoType: 0,
        marketId: at.m,
        side: at.side,
        orderType: order_type,
        triggerPrice: trigger,
        price: at.price,
        quantity: qty,
        tif: GTC,
        workingType: 0,
        clientAlgoId: FixedBytes([0xa1; 16]),
        flags,
    }
    .abi_encode()
}

fn cancel(id: Id) -> Vec<u8> {
    cancelOrderCall { orderId: id.into(), marketId: 0 }.abi_encode()
}

fn ids_of(ids: &[Id]) -> Vec<FixedBytes<32>> {
    ids.iter().map(|&i| i.into()).collect()
}

fn batch_cancel(ids: &[Id]) -> Vec<u8> {
    batchCancelOrdersCall { orderIds: ids_of(ids) }.abi_encode()
}

fn cancel_all(m: u64) -> Vec<u8> {
    cancelAllOrdersCall { marketId: m }.abi_encode()
}

/// `mode` 1: a refused item does not stop the others.
fn modify_orders(mode: u8, cancels: &[Id], orders: Vec<PlaceItem>) -> Vec<u8> {
    modifyOrdersCall { mode, cancelOrderIds: ids_of(cancels), newOrders: orders }.abi_encode()
}

/// Price and total; TP/SL stay.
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

fn status(m: u64, s: u8) -> Vec<u8> {
    setMarketStatusCall { marketId: m, status: s }.abi_encode()
}

fn drain_market(m: u64) -> Vec<u8> {
    cancelMarketOrdersCall { marketId: m }.abi_encode()
}

fn drain_deferred(m: u64) -> Vec<u8> {
    drainDeferredWorkCall { marketId: m }.abi_encode()
}

fn liquidate(user: Address) -> Vec<u8> {
    liquidateCall { user, marketId: M }.abi_encode()
}

fn margin_type(m: u64, cross: bool) -> Vec<u8> {
    setMarginTypeCall { marketId: m, marginType: u8::from(!cross) }.abi_encode()
}

/// The signed selectors, by the ABI texts. A `recvWindow` above 60 acts as 60, so `salt` makes equal
/// payloads of one second differ.
struct Signed {
    account: Address,
    now: u64,
    recv: u64,
}

impl Signed {
    fn sign(&self, tag: &str, body: &[&[u8]]) -> Bytes {
        let mut m = tag.as_bytes().to_vec();
        m.extend_from_slice(&CHAIN.to_be_bytes());
        m.extend_from_slice(self.account.as_slice());
        for part in body {
            m.extend_from_slice(part);
        }
        Bytes::copy_from_slice(&key_of(self.account).sign(&m).to_bytes())
    }

    fn cancel(&self, id: Id) -> Vec<u8> {
        let (ts, recv) = (self.now.to_be_bytes(), self.recv.to_be_bytes());
        let body: [&[u8]; 5] = [&id.0, &M.to_be_bytes(), &ts, &recv, &[1]];
        cancelOrderSignedCall {
            account: self.account,
            orderId: id.into(),
            marketId: M,
            timestamp: self.now,
            recvWindow: self.recv,
            keyId: 1,
            signature: self.sign("perpdex_v1_cancel", &body),
        }
        .abi_encode()
    }

    fn batch_cancel(&self, ids: &[Id]) -> Vec<u8> {
        let (ts, recv) = (self.now.to_be_bytes(), self.recv.to_be_bytes());
        let list: Vec<u8> = ids.iter().flat_map(|i| i.0).collect();
        let n = (ids.len() as u32).to_be_bytes();
        batchCancelOrdersSignedCall {
            account: self.account,
            keyId: 1,
            timestamp: self.now,
            recvWindow: self.recv,
            orderIds: ids_of(ids),
            signature: self.sign("perpdex_v1_batch_cancel", &[&[1], &ts, &recv, &n, &list]),
        }
        .abi_encode()
    }

    fn cancel_all(&self, m: u64) -> Vec<u8> {
        let (ts, recv) = (self.now.to_be_bytes(), self.recv.to_be_bytes());
        cancelAllOrdersSignedCall {
            account: self.account,
            marketId: m,
            timestamp: self.now,
            recvWindow: self.recv,
            keyId: 1,
            signature: self.sign("perpdex_v1_mass_cancel", &[&m.to_be_bytes(), &ts, &recv, &[1]]),
        }
        .abi_encode()
    }

    fn modify_orders(&self, mode: u8, cancels: &[Id], orders: Vec<PlaceItem>) -> Vec<u8> {
        let (ts, recv) = (self.now.to_be_bytes(), self.recv.to_be_bytes());
        let list: Vec<u8> = cancels.iter().flat_map(|i| i.0).collect();
        let mut items = Vec::new();
        for i in &orders {
            items.extend_from_slice(&i.marketId.to_be_bytes());
            items.push(i.side);
            items.extend_from_slice(&i.price.to_be_bytes());
            items.extend_from_slice(&i.quantity.to_be_bytes());
            items.extend_from_slice(&[i.orderType, i.tif]);
            items.extend_from_slice(&i.clientOrderId.0);
            items.push(i.flags);
        }
        let (nc, np) = ((cancels.len() as u32).to_be_bytes(), (orders.len() as u32).to_be_bytes());
        let body: [&[u8]; 8] = [&[1], &ts, &recv, &[mode], &nc, &list, &np, &items];
        modifyOrdersSignedCall {
            account: self.account,
            keyId: 1,
            timestamp: self.now,
            recvWindow: self.recv,
            mode,
            cancelOrderIds: ids_of(cancels),
            newOrders: orders,
            signature: self.sign("perpdex_v1_modify", &body),
        }
        .abi_encode()
    }

    fn modify(&self, id: Id, price: u64, total: u64) -> Vec<u8> {
        let (ts, recv) = (self.now.to_be_bytes(), self.recv.to_be_bytes());
        let (p, q) = (price.to_be_bytes(), total.to_be_bytes());
        modifyOrderSignedCall {
            account: self.account,
            orderId: id.into(),
            price,
            totalQuantity: total,
            tpslMode: 0,
            tpTriggerPrice: 0,
            slTriggerPrice: 0,
            timestamp: self.now,
            recvWindow: self.recv,
            keyId: 1,
            signature: self.sign(
                "perpdex_v1_single_modify",
                &[&id.0, &p, &q, &[0], &[0; 16], &ts, &recv, &[1]],
            ),
        }
        .abi_encode()
    }
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// Events
// ═════════════════════════════════════════════════════════════════════════════════════════════

#[derive(Clone, Copy, Debug, PartialEq)]
enum Ev {
    Modified { id: Id },
    Rested { user: Address, id: Id, at: Key, qty: u64, flags: u8 },
    Cancelled { user: Address, id: Id, m: u64, reason: u8 },
    Trade { m: u64, maker: Id, price: u64, qty: u64 },
    Position { user: Address, m: u64, amount: i64 },
    Triggered,
    Skipped,
    Other,
}

fn read(log: &primitives::Log) -> Ev {
    let (t, d) = (log.data.topics(), &log.data.data);
    macro_rules! read {
        ($($event:ident as $e:ident => $out:expr,)*) => {
            $(if t[0] == $event::SIGNATURE_HASH {
                let $e = $event::decode_raw_log(t, d).unwrap();
                return $out;
            })*
        };
    }
    read!(
        OrderModified as e => Ev::Modified { id: Id(e.orderId.0) },
        OrderRested as e => Ev::Rested {
            user: e.user, id: Id(e.orderId.0),
            at: Key { m: e.marketId, side: e.side, price: e.price }, qty: e.quantity, flags: e.flags,
        },
        OrderCancelled as e => Ev::Cancelled {
            user: e.user, id: Id(e.orderId.0), m: e.marketId, reason: e.reason,
        },
        Trade as e => Ev::Trade {
            m: e.marketId, maker: Id(e.makerOrderId.0), price: e.price, qty: e.quantity,
        },
        PositionChanged as e => Ev::Position { user: e.user, m: e.marketId, amount: e.amount },
        AlgoOrderTriggered as _e => Ev::Triggered,
        SweepItemSkipped as _e => Ev::Skipped,
    );
    Ev::Other
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// The engine
// ═════════════════════════════════════════════════════════════════════════════════════════════

type Store = BTreeMap<B256, Vec<u8>>;

/// Every stored byte but the replay guard's, as the next block will read it.
fn dump(h: &InMemoryHost) -> Store {
    let mut h = h.clone();
    h.end_block();
    let kept = h.committed.into_iter().filter(|(k, _)| !is_replay_guard_key(k));
    kept.map(|(k, (bytes, _))| (k, bytes)).collect()
}

fn reason(bytes: &[u8]) -> String {
    alloy_sol_types::Revert::abi_decode(bytes).unwrap().reason
}

/// The answer of one call.
#[derive(Clone, Debug)]
struct Out {
    reverted: bool,
    bytes: Bytes,
    logs: Vec<primitives::Log>,
    /// Writes to the store, a rolled-back one included; those of the replay guard; those the call
    /// has declared to the shell as its own rollback's.
    writes: u64,
    sticky: u64,
    declared: u64,
}

impl Out {
    fn evs(&self) -> Vec<Ev> {
        self.logs.iter().map(read).collect()
    }
}

/// The engine and its state.
#[derive(Clone)]
struct World {
    h: InMemoryHost,
}

std::thread_local! {
    /// [`World::new`], which registers six keys, once for a thread.
    static START: World = World::with(|_| {});
}

impl World {
    fn new() -> World {
        crate::margin::margin_type::test_gate::isolated_by_default();
        START.with(World::clone)
    }

    /// Two markets at a $100 mark: tick 10, step 1, the default band. [`USERS`] hold $1e9 each,
    /// isolated at 1x, with an API key in slot 1.
    fn with(edit: impl Fn(&mut Market)) -> World {
        crate::margin::margin_type::test_gate::isolated_by_default();
        let mut h = InMemoryHost::new(T0).with_chain_id(CHAIN);
        storage::save_admin(&mut h, ADMIN).unwrap();
        storage::save_oracle(&mut h, ADMIN).unwrap();
        for market_id in [M, M2] {
            let mut market = Market {
                market_id,
                base_decimals: 0,
                price_decimals: 2,
                tick_size: TICK,
                step_size: 1,
                min_quantity: 1,
                max_quantity: 1_000_000,
                max_price: 1_000_000,
                price_update_interval: INTERVAL,
                status: 0,
                funding_interval: 0,
                interest_rate: 0,
                liquidation_fee_rate_bps: 0,
                price_band_bps: 0,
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
            edit(&mut market);
            crate::tests::save_live_market(&mut h, &market).unwrap();
        }
        let mut w = World { h };
        for u in USERS {
            w.set_wallet(u, RICH);
            let register = registerApiKeyCall {
                keyId: 1,
                pubkey: key_of(u).verifying_key().to_bytes().into(),
                expiry: 0,
            };
            assert!(!w.call(u, &register.abi_encode()).unwrap().reverted);
        }
        w
    }

    /// One call, inside the transaction that is open.
    fn inner(&mut self, caller: Address, input: &[u8]) -> Result<Out, PerpError> {
        let from = self.h.logs.len();
        let (writes, sticky) = (self.h.perp_write_count(), self.h.perp_sticky_write_count());
        let out = run_perp_dex_call(input, GAS, caller, U256::ZERO, false, &mut self.h)?;
        Ok(Out {
            reverted: out.reverted,
            bytes: out.bytes,
            logs: self.h.logs[from..].to_vec(),
            writes: self.h.perp_write_count() - writes,
            sticky: self.h.perp_sticky_write_count() - sticky,
            declared: storage::declared_rollback(&mut self.h),
        })
    }

    /// One call as one transaction.
    fn call(&mut self, caller: Address, input: &[u8]) -> Result<Out, PerpError> {
        self.h.logs.clear();
        self.h.commit_tx();
        self.inner(caller, input)
    }

    /// The end of a block: every stored blob it wrote.
    fn end_block(&mut self) -> Store {
        self.h.logs.clear();
        self.h.end_block().into_iter().map(|(k, e)| (k, e.bytes)).collect()
    }

    fn set_wallet(&mut self, u: Address, wallet: i64) {
        let mut a = storage::load_account(&mut self.h, u).unwrap();
        a.perp_wallet_balance = i128::from(wallet);
        storage::save_account(&mut self.h, u, a, AccountUpdateReason::Adjustment).unwrap();
        self.h.logs.clear();
        self.h.commit_tx();
    }

    /// The level as it lies in the live store. `None`: this block has not touched it, or it is empty.
    fn resident(&self, at: Key) -> Option<&LevelBlob> {
        match at.side {
            BUY => self.h.live.bid_level(at.m, at.price),
            _ => self.h.live.ask_level(at.m, at.price),
        }
    }

    /// The level's count and its FIFO, read past the engine: it fills no cache.
    fn level(&self, at: Key) -> (u64, Vec<Id>) {
        let live = &self.h.live;
        let touched = match at.side {
            BUY => live.bid_level_resident(at.m, at.price),
            _ => live.ask_level_resident(at.m, at.price),
        };
        let of = |l: &LevelBlob| (l.count, l.ids.iter().copied().map(Id).collect());
        if touched {
            return self.resident(at).map(of).unwrap_or_default();
        }
        let stored = self.h.committed.get(&at.stored());
        stored.map(|(b, _)| of(&unpack_level(b).unwrap())).unwrap_or_default()
    }

    fn fifo(&self, at: Key) -> Vec<Id> {
        self.level(at).1
    }

    /// The price index of one side, read past the engine.
    fn prices(&self, m: u64, side: u8) -> Vec<u64> {
        let live = &self.h.live;
        let (hit, key) = if side == BUY {
            (live.bid_prices(m), bid_prices_key(m))
        } else {
            (live.ask_prices(m), ask_prices_key(m))
        };
        match hit {
            Resident::Hit(prices) => prices.clone(),
            Resident::Deleted => Vec::new(),
            Resident::Miss => {
                self.h.committed.get(&key).map(|(b, _)| decode(b).unwrap()).unwrap_or_default()
            }
        }
    }

    /// The stored record of an order, read past the engine.
    fn record(&self, id: Id) -> Option<Order> {
        match self.h.live.order(&id.0) {
            Resident::Hit(o) => Some(o.clone()),
            Resident::Deleted => None,
            Resident::Miss => self.h.committed.get(&order_key(&id.0)).map(|(b, _)| decode(b).unwrap()),
        }
    }
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// The model: the arrival order of every level, from the events
// ═════════════════════════════════════════════════════════════════════════════════════════════

#[derive(Clone, Copy, Debug, PartialEq)]
struct Live {
    user: Address,
    at: Key,
    left: u64,
    ro: bool,
}

/// How often a path took ids out of a level, and from where. An id that leaves alone is the level's
/// only, first, last or a middle one. `together`: steps with several ids of one level, among them those
/// with other ids in between, and those that took all the level had.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Taken {
    only: u64,
    first: u64,
    middle: u64,
    last: u64,
    together: u64,
    scattered: u64,
    whole: u64,
    /// All ids, however they left.
    ids: u64,
}

impl Taken {
    /// `places` in a level of `of` orders, ascending.
    fn note(&mut self, places: &[usize], of: usize) {
        let one = |b: bool| u64::from(b);
        self.ids += places.len() as u64;
        if let [at] = places {
            self.only += one(of == 1);
            self.first += one(*at == 0 && of > 1);
            self.last += one(*at + 1 == of && of > 1);
            self.middle += one(*at > 0 && *at + 1 < of);
        } else {
            self.together += 1;
            self.scattered += one(places.windows(2).any(|w| w[0] + 1 != w[1]));
            self.whole += one(places.len() == of);
        }
    }

    fn add(&mut self, o: &Taken) {
        self.only += o.only;
        self.first += o.first;
        self.middle += o.middle;
        self.last += o.last;
        self.together += o.together;
        self.scattered += o.scattered;
        self.whole += o.whole;
        self.ids += o.ids;
    }
}

#[derive(Clone, Debug, Default)]
struct Model {
    live: BTreeMap<Id, Live>,
    /// The orders of every level there has ever been, in arrival order.
    fifo: BTreeMap<Key, Vec<Id>>,
    amount: BTreeMap<(Address, u64), i64>,
    taken: BTreeMap<String, Taken>,
}

/// The path a cancelled order left by.
fn path(what: &str, reason: u8) -> String {
    match reason {
        R_USER => what,
        R_COVER => "margin cover",
        R_INSOLVENT => "insolvent maker",
        R_LIQUIDATION if matches!(what, "liquidate" | "liquidation, called") => "liquidation, called",
        R_LIQUIDATION => "liquidation, swept",
        R_BAND => "band expiry",
        R_SHRANK => "reduce-only shrank",
        R_WOULD_OPEN => "reduce-only would open",
        R_OVERTAKEN => "reduce-only overtaken",
        R_ADL => "adl",
        R_STP => "self-trade prevention",
        R_MARKET => "cancelMarketOrders",
        r => panic!("reason {r}"),
    }
    .into()
}

impl Model {
    fn at(&self, at: Key) -> &[Id] {
        self.fifo.get(&at).map_or(&[], |q| q)
    }

    /// The price of the best level that has orders.
    fn best(&self, m: u64, side: u8) -> Option<u64> {
        let mut prices = self.prices(m, side).into_iter();
        if side == BUY {
            prices.next_back()
        } else {
            prices.next()
        }
    }

    /// The prices with orders, ascending.
    fn prices(&self, m: u64, side: u8) -> Vec<u64> {
        let with = self.fifo.iter().filter(|(k, q)| k.m == m && k.side == side && !q.is_empty());
        with.map(|(k, _)| k.price).collect()
    }

    /// `ids`, all of one level, leave it.
    fn leave(&mut self, path: String, ids: &[Id]) {
        let at = self.live[&ids[0]].at;
        let q = self.fifo.get_mut(&at).unwrap();
        let of = q.len();
        let mut places = Vec::new();
        for id in ids {
            assert_eq!(self.live.remove(id).expect("a live order leaves").at, at);
            places.push(q.iter().position(|i| i == id).expect("it was at its level"));
        }
        q.retain(|i| !ids.contains(i));
        places.sort_unstable();
        self.taken.entry(path).or_default().note(&places, of);
    }

    /// A match meets `id` next: the first order of the best level.
    fn met(&self, id: Id) {
        let at = self.live.get(&id).unwrap_or_else(|| panic!("a match met {id:?}, not live")).at;
        assert_eq!(self.best(at.m, at.side), Some(at.price), "price priority");
        assert_eq!(self.at(at)[0], id, "time priority at {at:?}");
    }

    fn follow(&mut self, what: &str, evs: &[Ev]) {
        for e in evs {
            if let Ev::Position { user, m, amount } = *e {
                self.amount.insert((user, m), amount);
            }
        }
        let book = |e: &&Ev| !matches!(e, Ev::Position { .. } | Ev::Triggered | Ev::Other);
        let evs: Vec<Ev> = evs.iter().filter(book).copied().collect();
        let mut n = 0;
        while n < evs.len() {
            let e = evs[n];
            n += 1;
            match e {
                Ev::Rested { user, id, at, qty, flags } => {
                    let o = Live { user, at, left: qty, ro: flags & RO != 0 };
                    assert!(self.live.insert(id, o).is_none(), "{id:?} rests twice");
                    self.fifo.entry(at).or_default().push(id);
                }
                Ev::Modified { id } => self.leave(what.into(), &[id]),
                Ev::Cancelled { user, id, m, reason } => {
                    let o = *self.live.get(&id).unwrap_or_else(|| panic!("{id:?} ends twice"));
                    assert_eq!((o.user, o.at.m), (user, m));
                    if matches!(reason, R_STP | R_INSOLVENT) {
                        self.met(id);
                    }
                    // The orders of one account at one price that these paths take, leave together.
                    let all = what.starts_with("cancelAllOrders")
                        || matches!(reason, R_COVER | R_LIQUIDATION | R_ADL)
                        || matches!(reason, R_SHRANK | R_WOULD_OPEN | R_OVERTAKEN);
                    let mut ids = vec![id];
                    while let Some(&Ev::Cancelled { id, reason: r, .. }) = evs.get(n) {
                        let next = self.live.get(&id).unwrap_or_else(|| panic!("{id:?} ends twice"));
                        if !all || r != reason || (next.user, next.at) != (user, o.at) {
                            break;
                        }
                        ids.push(id);
                        n += 1;
                    }
                    self.leave(path(what, reason), &ids);
                }
                Ev::Trade { m, maker, price, qty } => {
                    self.met(maker);
                    let o = self.live.get_mut(&maker).unwrap();
                    assert_eq!((o.at.m, o.at.price), (m, price));
                    o.left = o.left.checked_sub(qty).expect("no order fills more than it has");
                    if o.left == 0 {
                        self.leave("fill".into(), &[maker]);
                    }
                }
                Ev::Skipped => panic!("{what}: an item was skipped"),
                Ev::Position { .. } | Ev::Triggered | Ev::Other => unreachable!(),
            }
        }
    }
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// The engine against the model
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// One successful call.
#[derive(Clone, Debug)]
struct Call {
    ret: Bytes,
    evs: Vec<Ev>,
}

impl Call {
    fn id(&self) -> Id {
        Id(self.ret[..32].try_into().unwrap())
    }
    fn cancels(&self) -> Vec<(Id, u8)> {
        let row = |e: &Ev| match *e {
            Ev::Cancelled { id, reason, .. } => Some((id, reason)),
            _ => None,
        };
        self.evs.iter().filter_map(row).collect()
    }
    fn rested(&self) -> Vec<(Id, Key)> {
        let row = |e: &Ev| match *e {
            Ev::Rested { id, at, .. } => Some((id, at)),
            _ => None,
        };
        self.evs.iter().filter_map(row).collect()
    }
    /// `(maker order, quantity)`.
    fn makers(&self) -> Vec<(Id, u64)> {
        let row = |e: &Ev| match *e {
            Ev::Trade { maker, qty, .. } => Some((maker, qty)),
            _ => None,
        };
        self.evs.iter().filter_map(row).collect()
    }
}

#[derive(Clone)]
struct Book {
    w: World,
    m: Model,
    salt: u64,
    calls: u64,
}

impl Book {
    fn new() -> Book {
        Book::at(World::new())
    }

    fn at(w: World) -> Book {
        Book { w, m: Model::default(), salt: 0, calls: 0 }
    }

    fn signer(&mut self, account: Address) -> Signed {
        self.salt += 1;
        Signed { account, now: self.w.h.now, recv: 60 + self.salt }
    }

    /// One call, held to every check of the module docs. `what` names the path of the orders it
    /// removes for their owner. `Err` with the text of a refusal.
    fn call(&mut self, what: &str, caller: Address, input: &[u8]) -> Result<Call, String> {
        self.calls += 1;
        let out = self.w.call(caller, input).unwrap();
        if out.reverted {
            let text = reason(&out.bytes);
            assert!(out.logs.is_empty(), "[{text}] logged");
            assert_eq!(out.writes - out.sticky, out.declared, "[{text}] writes against declared");
            self.check(&text);
            return Err(text);
        }
        let evs = out.evs();
        self.m.follow(what, &evs);
        self.check(what);
        if self.calls % 32 == 0 {
            self.views();
        }
        Ok(Call { ret: out.bytes, evs })
    }

    /// Every level, both price indexes and every record against the model.
    fn check(&self, what: &str) {
        for (&at, ids) in &self.m.fifo {
            let (count, listed) = self.w.level(at);
            assert_eq!(&listed, ids, "{what}: the FIFO of {at:?}");
            assert_eq!(count, ids.len() as u64, "{what}: the count of {at:?}");
        }
        for (m, side) in [(M, BUY), (M, SELL), (M2, BUY), (M2, SELL)] {
            assert_eq!(self.w.prices(m, side), self.m.prices(m, side), "{what}: prices {m} {side}");
        }
        for (id, o) in &self.m.live {
            let r = self.w.record(*id).unwrap_or_else(|| panic!("{what}: {id:?} has no record"));
            assert!(matches!(r.status, OrderStatus::Open | OrderStatus::PartiallyFilled));
            let at = Key { m: r.market_id, side: r.side as u8, price: r.price };
            assert_eq!((Address::from(r.owner), at, r.quantity - r.filled), (o.user, o.at, o.left));
        }
    }

    /// `getBookPrices`, `getBookLevel` and the owners' lists against the model, on a copy.
    fn views(&self) {
        let mut w = self.w.clone();
        for (&at, ids) in &self.m.fifo {
            let input = getBookLevelCall { marketId: at.m, side: at.side, price: at.price };
            let out = w.call(HOUSE, &input.abi_encode()).unwrap();
            let listed = getBookLevelCall::abi_decode_returns(&out.bytes).unwrap();
            assert_eq!(listed, ids_of(ids), "getBookLevel of {at:?}");
        }
        for m in [M, M2] {
            for u in USERS {
                for side in [BUY, SELL] {
                    let own = match side {
                        BUY => storage::load_buy_orders_ref(&mut w.h, u, m),
                        _ => storage::load_sell_orders_ref(&mut w.h, u, m),
                    };
                    let own: BTreeSet<Id> =
                        own.unwrap().iter().map(|e| Id(e.order_id)).collect();
                    let live = self.m.live.iter();
                    let live = live.filter(|(_, o)| o.user == u && (o.at.m, o.at.side) == (m, side));
                    assert_eq!(own, live.map(|(id, _)| *id).collect(), "the list of {u}");
                }
            }
        }
    }

    /// Ends the block. The stored levels are the model's, byte for byte, and there is no other.
    fn block(&mut self) {
        self.views();
        self.w.end_block();
        let levels = self.w.h.committed.iter();
        let levels = levels.filter(|(k, _)| [b"bidl", b"askl"].iter().any(|p| k.0.starts_with(*p)));
        let stored: Store = levels.map(|(k, (b, _))| (*k, b.clone())).collect();
        let mut want = Store::new();
        for (at, ids) in self.m.fifo.iter().filter(|(_, ids)| !ids.is_empty()) {
            let mut bytes = (ids.len() as u64).to_be_bytes().to_vec();
            ids.iter().for_each(|i| bytes.extend_from_slice(&i.0));
            want.insert(at.stored(), bytes);
        }
        assert!(stored == want, "the stored levels");
        self.check("a new block");
    }

    // ── Shortcuts ──────────────────────────────────────────────────────────

    fn ok(&mut self, what: &str, caller: Address, input: &[u8]) -> Call {
        self.call(what, caller, input).unwrap_or_else(|text| panic!("{what}: {text}"))
    }

    /// An order that rests untouched and disturbs nothing.
    fn rests(&mut self, u: Address, at: Key, input: &[u8]) -> Id {
        let c = self.ok("place", u, input);
        assert_eq!(c.rested(), [(c.id(), at)], "{:?}", c.evs);
        assert!(c.makers().is_empty() && c.cancels().is_empty(), "{:?}", c.evs);
        c.id()
    }

    fn rest(&mut self, u: Address, at: Key, qty: u64) -> Id {
        self.rests(u, at, &place(at, qty, GTC, 0))
    }

    /// Gives `u` a position of `qty` on `side`, at the mark, against HOUSE.
    fn open(&mut self, u: Address, side: u8, qty: u64) {
        let at = Key { m: M, side: 1 - side, price: MARK };
        self.rest(HOUSE, at, qty);
        let c = self.ok("take", u, &place(Key { side, ..at }, qty, IOC, 0));
        assert_eq!(c.makers().iter().map(|m| m.1).sum::<u64>(), qty);
    }

    /// The clock moves one interval on, and there is no last trade: the next mark is the index.
    fn tick(&mut self) {
        self.w.h.now += INTERVAL;
        for m in [M, M2] {
            storage::save_last_traded_price(&mut self.w.h, m, 0).unwrap();
        }
        self.w.h.commit_tx();
    }

    /// The oracle publishes `index` for `markets`, in one call or one by one.
    fn push(&mut self, markets: &[u64], index: u64, batch: bool) -> Vec<Call> {
        self.tick();
        let timestamp = self.w.h.now;
        let calls = if batch {
            let input = updateIndexPricesCall {
                marketIds: markets.to_vec(),
                indexPrices: vec![index; markets.len()],
                timestamp,
            };
            vec![self.ok("push", ADMIN, &input.abi_encode())]
        } else {
            let one = |&m: &u64| push_input(m, index, timestamp);
            markets.iter().map(|m| self.ok("push", ADMIN, &one(m))).collect()
        };
        for &m in markets {
            assert_eq!(storage::load_mark_price(&mut self.w.h, m).unwrap(), index, "mark != index");
        }
        calls
    }

    fn taken(&self, path: &str) -> Taken {
        self.m.taken.get(path).copied().unwrap_or_default()
    }
}

fn push_input(m: u64, index: u64, timestamp: u64) -> Vec<u8> {
    updateIndexPriceCall { marketId: m, indexPrice: index, timestamp }.abi_encode()
}

/// Leaves `u` with next to nothing: the next push liquidates it.
fn ruin(w: &mut World, u: Address) {
    let mut p = storage::load_position(&mut w.h, u, M).unwrap();
    assert_ne!(p.amount, 0);
    if p.margin_type == 0 {
        w.set_wallet(u, 1);
    } else {
        p.margin = 1;
        storage::save_position(&mut w.h, u, M, &p, AccountUpdateReason::Adjustment).unwrap();
        w.h.logs.clear();
        w.h.commit_tx();
    }
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// 2, 4 One order at each place of its level, by every path
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// Where the order under test stands in its level.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Place {
    Only,
    First,
    Middle,
    Last,
}

const PLACES: [Place; 4] = [Place::Only, Place::First, Place::Middle, Place::Last];

/// A level where a call takes out one order.
#[derive(Clone)]
struct Scene {
    name: &'static str,
    /// The path in [`Model::taken`].
    path: &'static str,
    t: Book,
    at: Key,
    /// The call, the user it is made by, and whether it is accepted.
    caller: Address,
    input: Vec<u8>,
    accepted: bool,
    /// The level afterwards, but for an order that the call rests there.
    left: Vec<Id>,
}

/// The orders of others around the one under test, `more` of them behind it, and what stays when it
/// goes. An order that is there already is the first.
struct Around {
    own: Id,
    left: Vec<Id>,
}

fn around(t: &mut Book, at: Key, p: Place, more: usize, own: impl FnOnce(&mut Book) -> Id) -> Around {
    let mut left = Vec::new();
    let others = |t: &mut Book, n: usize, left: &mut Vec<Id>| {
        for i in 0..n {
            left.push(t.rest([BOB, CAROL][i % 2], at, 3 + i as u64 % 3));
        }
    };
    others(t, if matches!(p, Place::Middle | Place::Last) { 2 } else { 0 }, &mut left);
    let own = own(t);
    let behind = if matches!(p, Place::First | Place::Middle) { 2 + more } else { 0 };
    others(t, behind, &mut left);
    Around { own, left }
}

/// Every way an order leaves a level but by the match walk, by a call of a user.
fn scenes(d: Dir, p: Place, more: usize) -> Vec<Scene> {
    let at = d.key();
    let away = at.at(d.p(-300));
    let mut v: Vec<Scene> = Vec::new();
    let mut add = |name, path, t: &Book, caller, input, accepted, left: &[Id]| {
        v.push(Scene { name, path, t: t.clone(), at, caller, input, accepted, left: left.to_vec() });
    };

    // Its owner's calls.
    let mut t = Book::new();
    let l = around(&mut t, at, p, more, |t| t.rest(ALICE, at, 10));
    let far = t.rest(ALICE, away, 2);
    let id = l.own;
    let s = t.signer(ALICE);
    let new = || vec![item(at.at(d.p(-200)), 4, GTC, 0)];
    let user: Vec<(&'static str, Address, Vec<u8>)> = vec![
        ("cancelOrder", ALICE, cancel(id)),
        ("cancelOrderSigned", HOUSE, s.cancel(id)),
        ("batchCancelOrders", ALICE, batch_cancel(&[far, id])),
        ("batchCancelOrdersSigned", HOUSE, s.batch_cancel(&[id, far])),
        ("cancelAllOrders", ALICE, cancel_all(M)),
        ("cancelAllOrdersSigned", HOUSE, s.cancel_all(M)),
        ("modifyOrders", ALICE, modify_orders(0, &[id], new())),
        ("modifyOrdersSigned", HOUSE, s.modify_orders(0, &[id], new())),
        ("modifyOrder", ALICE, modify(id, d.p(-150), 10)),
        ("modifyOrderSigned", HOUSE, s.modify(id, d.p(-150), 10)),
    ];
    for (name, caller, input) in user {
        add(name, name, &t, caller, input, true, &l.left);
    }
    // It keeps its price and goes to the back of the level it was taken out of.
    let input = modify(id, at.price, 12);
    add("modifyOrder, same price", "modifyOrder", &t, ALICE, input, true, &l.left);
    // Refused after the take-out: a new best outside the band. It is where it was.
    let input = modify(id, d.p(1_010), 10);
    add("modifyOrder, refused", "modifyOrder", &t, ALICE, input, false, &t.w.fifo(at));

    // To a total that has filled: a cancel. The fill came first, so its order is the first.
    if matches!(p, Place::Only | Place::First) {
        let mut t = Book::new();
        let id = t.rest(ALICE, at, 10);
        t.ok("take", HOUSE, &place(Key { side: d.close(), ..at }, 4, IOC, 0));
        let l = around(&mut t, at, p, more, |_| id);
        let input = modify(id, at.price, 4);
        add("modifyOrder, ends", "modifyOrder", &t, ALICE, input, true, &l.left);
    }

    // The order of a sub-account of ALICE.
    let mut t = Book::new();
    let c = t.ok("sub", ALICE, &createSubAccountCall { name: "one".into() }.abi_encode());
    let sub = createSubAccountCall::abi_decode_returns(&c.ret).unwrap();
    t.w.set_wallet(sub, RICH);
    let by_sub = |data: Vec<u8>| asSubAccountCall { subAccount: sub, data: data.into() }.abi_encode();
    let l = around(&mut t, at, p, more, |t| {
        t.ok("place", ALICE, &by_sub(place(at, 10, GTC, 0)));
        *t.w.fifo(at).last().unwrap()
    });
    let calls = [("asSubAccount, cancelOrder", cancel(l.own)), ("asSubAccount, cancel all", cancel_all(M))];
    for (name, data) in calls {
        add(name, "asSubAccount", &t, ALICE, by_sub(data), true, &l.left);
    }

    // Reduce-only: ALICE holds 10 that her order closes.
    let mut t = Book::new();
    t.open(ALICE, d.close(), 10);
    let l = around(&mut t, at, p, more, |t| t.rests(ALICE, at, &place(at, 10, GTC, RO)));
    let over = "reduce-only overtaken";
    let moved = t.rest(ALICE, away, 5);
    // The order that overtakes it arrives at its own level, or in front of it.
    for (name, input) in [
        ("overtaken at its level", place(at, 5, GTC, 0)),
        ("overtaken at its level, post-only", place(at, 5, PO, 0)),
        ("overtaken at its level, TP/SL", entry(at, 5, GTC, d.p(500), d.p(-500))),
        ("overtaken at its level by a modifyOrder", modify(moved, at.price, 5)),
        ("overtaken at its level in a batch", batch_place(vec![item(at, 5, GTC, 0)])),
        ("overtaken at its level, modifyOrders", modify_orders(1, &[], vec![item(at, 5, GTC, 0)])),
        ("overtaken from the front", place(at.at(d.p(-50)), 5, GTC, 0)),
    ] {
        add(name, over, &t, ALICE, input, true, &l.left);
    }
    // Her position shrinks, ends or flips.
    t.rest(HOUSE, Key { side: d.close(), ..d.mark() }, 30);
    for (name, path, qty) in [
        ("reduce-only shrank", "reduce-only shrank", 4),
        ("reduce-only would open", "reduce-only would open", 10),
        ("reduce-only would open, flip", "reduce-only would open", 15),
    ] {
        add(name, path, &t, ALICE, place(d.mark(), qty, IOC, 0), true, &l.left);
    }

    // The taker's own order gives up its margin: $1,500 hold it ($990 or $1,010) or a fill of
    // $1,000, not both.
    let mut t = Book::new();
    let l = around(&mut t, at, p, more, |t| t.rest(VICTIM, at, 10));
    t.w.set_wallet(VICTIM, 1_500_000_000);
    t.rest(HOUSE, Key { side: d.close(), ..d.mark() }, 10);
    let input = place(d.mark(), 10, IOC, 0);
    add("margin cover", "margin cover", &t, VICTIM, input, true, &l.left);

    // A liquidation that anybody calls.
    let mut t = Book::new();
    t.open(VICTIM, d.close(), 10);
    let l = around(&mut t, at, p, more, |t| t.rest(VICTIM, at, 4));
    t.rest(HOUSE, Key { side: d.close(), ..at }.at(d.p(-20)), 10);
    ruin(&mut t.w, VICTIM);
    add("liquidate", "liquidation, called", &t, HOUSE, liquidate(VICTIM), true, &l.left);
    v
}

/// The calls of the protocol: the oracle's and the admin's.
fn system_scenes(d: Dir, p: Place, more: usize) -> Vec<Scene> {
    let at = d.key();
    let mut v: Vec<Scene> = Vec::new();
    let mut add = |name, path, mut t: Book, index: u64, left: Vec<Id>| {
        t.tick();
        let input = push_input(M, index, t.w.h.now);
        v.push(Scene { name, path, t, at, caller: ADMIN, input, accepted: true, left });
    };

    // A liquidation, isolated and cross. VICTIM's order adds to nothing it holds.
    for cross in [false, true] {
        let mut t = Book::new();
        if cross {
            t.ok("type", VICTIM, &margin_type(M, true));
        }
        t.open(VICTIM, d.close(), 10);
        let l = around(&mut t, at, p, more, |t| t.rest(VICTIM, at, 4));
        // What closes it stands on the other side.
        t.rest(HOUSE, Key { side: d.close(), ..at }.at(d.p(-20)), 10);
        ruin(&mut t.w, VICTIM);
        let name = if cross { "cross liquidation" } else { "liquidation" };
        add(name, "liquidation, swept", t, MARK, l.left);
    }

    // An auto-deleveraging: nothing closes VICTIM, so ALICE, on the other side, is closed with it
    // and loses her orders.
    let mut t = Book::new();
    t.rest(ALICE, d.mark(), 10);
    t.ok("take", VICTIM, &place(Key { side: d.close(), ..d.mark() }, 10, IOC, 0));
    let l = around(&mut t, at, p, more, |t| t.rest(ALICE, at, 4));
    ruin(&mut t.w, VICTIM);
    add("adl", "adl", t, MARK, l.left);

    // The band leaves the level behind: 64 orders expire in one push. Both take from the front only.
    if matches!(p, Place::Only | Place::First) {
        let n = if p == Place::Only { 64 } else { 67 + more };
        let mut t = Book::new();
        let ids: Vec<Id> = (0..n).map(|i| t.rest([ALICE, BOB, CAROL][i % 3], at, 2)).collect();
        add("band expiry", "band expiry", t, d.far_index(), ids[64..].to_vec());

        // `cancelMarketOrders`: 256 orders in one call.
        let n = if p == Place::Only { 256 } else { 259 + more };
        let mut t = Book::new();
        let ids: Vec<Id> = (0..n).map(|i| t.rest([ALICE, BOB, CAROL][i % 3], at, 2)).collect();
        t.ok("status", ADMIN, &status(M, 2));
        let (name, input, left) = ("cancelMarketOrders", drain_market(M), ids[256..].to_vec());
        v.push(Scene { name, path: name, t, at, caller: ADMIN, input, accepted: true, left });
    }
    v
}

fn all_scenes(d: Dir, p: Place) -> impl Iterator<Item = Scene> {
    scenes(d, p, 0).into_iter().chain(system_scenes(d, p, 0))
}

/// The makers that `HOUSE` fills when it takes all of the level `at`, 64 orders at a time.
fn take_all(t: &mut Book, at: Key) -> Vec<Id> {
    let mut makers: Vec<Id> = Vec::new();
    while !t.w.fifo(at).is_empty() {
        let c = t.ok("take", HOUSE, &place(Key { side: 1 - at.side, ..at }, 10_000, IOC, 0));
        makers.extend(c.makers().iter().map(|m| m.0));
    }
    makers
}

/// Every path takes the only, the first, a middle and the last order of a level: it is gone, the
/// others keep their order, and they fill in that order. The level is resident, or read from the
/// store by the call.
#[test]
fn every_path_takes_its_order_out_wherever_it_stands() {
    let mut paths = BTreeSet::new();
    for (d, p) in DIRS.into_iter().flat_map(|d| PLACES.map(|p| (d, p))) {
        for (s, cold) in all_scenes(d, p).flat_map(|s| [(s.clone(), false), (s, true)]) {
            let name = format!("{}, {d:?}, {p:?}, cold {cold}", s.name);
            let Scene { mut t, at, path, left, .. } = s;
            if cold {
                t.block();
            }
            let had = t.taken(path);
            let got = t.call(path, s.caller, &s.input);
            assert_eq!(got.is_ok(), s.accepted, "{name}: {got:?}");
            let mut want = left.clone();
            if let Ok(c) = &got {
                want.extend(c.rested().iter().filter(|r| r.1 == at).map(|r| r.0));
                let now = t.taken(path);
                assert!(now.ids > had.ids, "{name}: no order left by `{path}`");
                paths.insert(path);
            }
            assert_eq!(t.w.level(at), (want.len() as u64, want.clone()), "{name}");
            if s.name == "cancelMarketOrders" {
                t.ok("status", ADMIN, &status(M, 0));
            }
            t.block();
            if !matches!(s.name, "band expiry") {
                let makers = take_all(&mut t, at);
                assert!(makers.ends_with(&want), "{name}: {makers:?}, not {want:?}");
            }
        }
    }
    eprintln!("{} paths: {paths:?}", paths.len());
    assert_eq!(paths.len(), 20);
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// 4 Several orders of a level in one call
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// The calls that take all orders of one account.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Way {
    CancelAll,
    CancelAllSigned,
    /// The ids oldest first, newest first, or by id.
    Batch(u8),
    ModifyOrders,
    MarginCover,
    Liquidate,
    Adl,
    ReduceOnly,
    Drain,
}

const WAYS: [Way; 11] = [
    Way::CancelAll,
    Way::CancelAllSigned,
    Way::Batch(0),
    Way::Batch(1),
    Way::Batch(2),
    Way::ModifyOrders,
    Way::MarginCover,
    Way::Liquidate,
    Way::Adl,
    Way::ReduceOnly,
    Way::Drain,
];

impl Way {
    fn owner(self) -> Address {
        if matches!(self, Way::MarginCover | Way::Liquidate) {
            VICTIM
        } else {
            ALICE
        }
    }

    /// What has to stand before the level is built.
    fn prepare(self, t: &mut Book, d: Dir) {
        match self {
            Way::Liquidate => t.open(VICTIM, d.close(), 10),
            Way::ReduceOnly => t.open(ALICE, d.close(), 10),
            Way::Adl => {
                t.rest(ALICE, d.mark(), 10);
                t.ok("take", VICTIM, &place(Key { side: d.close(), ..d.mark() }, 10, IOC, 0));
            }
            _ => {}
        }
    }

    /// The call that takes `ids` out, and its path.
    fn call(self, t: &mut Book, d: Dir, ids: &[Id]) -> (&'static str, Address, Vec<u8>) {
        let owner = self.owner();
        match self {
            Way::CancelAll => ("cancelAllOrders", owner, cancel_all(M)),
            Way::CancelAllSigned => {
                ("cancelAllOrdersSigned", HOUSE, t.signer(owner).cancel_all(M))
            }
            Way::Batch(how) => {
                let mut ids = ids.to_vec();
                match how {
                    0 => {}
                    1 => ids.reverse(),
                    _ => ids.sort_unstable(),
                }
                ("batchCancelOrders", owner, batch_cancel(&ids))
            }
            Way::ModifyOrders => ("modifyOrders", owner, modify_orders(1, ids, vec![])),
            Way::MarginCover => {
                // Enough for the fill, and for no order beside it.
                t.w.set_wallet(VICTIM, 1_000_000_000);
                t.rest(HOUSE, Key { side: d.close(), ..d.mark() }, 10);
                ("take", owner, place(d.mark(), 10, IOC, 0))
            }
            Way::Liquidate => {
                t.rest(HOUSE, Key { side: d.close(), ..d.key() }.at(d.p(-20)), 10);
                ruin(&mut t.w, VICTIM);
                ("liquidate", HOUSE, liquidate(VICTIM))
            }
            Way::Adl => {
                ruin(&mut t.w, VICTIM);
                t.tick();
                ("push", ADMIN, push_input(M, MARK, t.w.h.now))
            }
            Way::ReduceOnly => {
                t.rest(HOUSE, Key { side: d.close(), ..d.mark() }, 10);
                ("take", owner, place(d.mark(), 10, IOC, 0))
            }
            Way::Drain => {
                t.ok("status", ADMIN, &status(M, 2));
                ("cancelMarketOrders", ADMIN, drain_market(M))
            }
        }
    }
}

/// Whether the list of a level lies in its buffer in two parts.
fn wraps(w: &World, at: Key) -> bool {
    w.resident(at).is_some_and(|l| !l.ids.as_slices().1.is_empty())
}

/// `n` orders at a level, those of `mask` by `owner`, the others by BOB and CAROL. `turned`: other
/// orders were there before and have left at the front, so the list starts in the middle of its buffer
/// and goes round its end.
fn mixed(t: &mut Book, at: Key, n: usize, mask: u32, owner: Address, ro: bool, turned: bool) -> Vec<Id> {
    let mut before: Vec<Id> = (0..if turned { 5 } else { 0 }).map(|_| t.rest(CHURN, at, 1)).collect();
    let mut ids = Vec::new();
    for i in 0..n {
        ids.push(if mask >> i & 1 == 1 {
            t.rests(owner, at, &place(at, 1, GTC, if ro { RO } else { 0 }))
        } else {
            t.rest([BOB, CAROL][i % 2], at, 1)
        });
        if i == n / 2 {
            for id in before.drain(..) {
                t.ok("cancelOrder", CHURN, &cancel(id));
            }
        }
    }
    ids
}

/// Every set of orders of a level of 1, 2 or 4, contiguous or not, up to all of them, leaves by every
/// call that can take several; at a second level the mirrored set leaves with it. The others keep
/// their order, a rollback puts the exact list back, and what is left fills in turn.
#[test]
fn every_set_of_orders_of_a_level_leaves_alone() {
    let (mut turned_round, mut cases) = (0, 0);
    let sizes = [1usize, 2, 4];
    for (d, n, way) in DIRS
        .into_iter()
        .flat_map(|d| sizes.map(|n| (d, n)))
        .flat_map(|(d, n)| WAYS.map(|w| (d, n, w)))
    {
        for (mask, turned) in (1..1u32 << n).flat_map(|m| [(m, false), (m, true)]) {
            // Undone first, or not: a rollback may leave the list in another part of its buffer.
            for undo in [false, true] {
                let name = format!("{way:?}, {d:?}, {mask:0n$b}, turned {turned}, undo {undo}");
                let mut t = Book::new();
                way.prepare(&mut t, d);
                let (at, second) = (d.key(), d.key().at(d.p(-200)));
                let ro = way == Way::ReduceOnly;
                let ids = mixed(&mut t, at, n, mask, way.owner(), ro, turned);
                let mirrored = (0..n).fold(0, |m, i| m | (mask >> i & 1) << (n - 1 - i));
                let behind = mixed(&mut t, second, n, mirrored, way.owner(), ro, turned);
                turned_round += u64::from(wraps(&t.w, at));
                let own = |i: &&Id| t.m.live[*i].user == way.owner();
                let leaving: Vec<Id> = ids.iter().chain(&behind).filter(own).copied().collect();
                let stays = |ids: &[Id]| -> Vec<Id> {
                    ids.iter().copied().filter(|i| !leaving.contains(i)).collect()
                };
                // `cancelMarketOrders` takes them all.
                let (left, left_behind) = match way {
                    Way::Drain => (Vec::new(), Vec::new()),
                    _ => (stays(&ids), stays(&behind)),
                };
                let (path, caller, input) = way.call(&mut t, d, &leaving);
                if undo {
                    let w = &mut t.w;
                    let (levels, bytes) = ([w.level(at), w.level(second)], dump(&w.h));
                    let cp = w.h.checkpoint();
                    let out = w.inner(caller, &input).unwrap();
                    assert!(!out.reverted, "{name}: {}", reason(&out.bytes));
                    assert_eq!([w.fifo(at), w.fifo(second)], [left.clone(), left_behind.clone()]);
                    w.h.checkpoint_revert(cp);
                    assert_eq!([w.level(at), w.level(second)], levels, "{name}: rolled back");
                    assert!(dump(&w.h) == bytes, "{name}: the store after a rollback");
                }
                // The replay guard keeps the signature of the call that was undone.
                let input = match way {
                    Way::CancelAllSigned => t.signer(ALICE).cancel_all(M),
                    _ => input,
                };
                let c = t.ok(path, caller, &input);
                assert_eq!(t.w.level(at), (left.len() as u64, left.clone()), "{name}");
                assert_eq!(t.w.level(second), (left_behind.len() as u64, left_behind.clone()));
                let gone: BTreeSet<Id> = c.cancels().iter().map(|c| c.0).collect();
                assert!(leaving.iter().all(|i| gone.contains(i)), "{name}");
                if way != Way::Drain {
                    assert_eq!(take_all(&mut t, at), left, "{name}");
                    assert_eq!(take_all(&mut t, second), left_behind, "{name}");
                }
                t.block();
                cases += 1;
            }
        }
    }
    eprintln!("{cases} cases, {turned_round} with a list that goes round its buffer");
    assert!(turned_round > 200);
}

/// The margin cover stops when the wallet covers the fill: of the taker's orders the nearest and, at
/// one price, the earliest stay. The last ones of one level leave together, a part of the next level's.
#[test]
fn the_margin_cover_takes_the_last_orders_first() {
    for (d, stay) in DIRS.into_iter().flat_map(|d| (0..=8).map(move |k| (d, k))) {
        let mut t = Book::new();
        let (at, second) = (d.key(), d.key().at(d.p(-200)));
        // Four of VICTIM's at each level, others in between.
        let near = mixed(&mut t, at, 7, 0b1011010, VICTIM, false, false);
        let far = mixed(&mut t, second, 7, 0b1011010, VICTIM, false, true);
        let mine: Vec<Id> =
            near.iter().chain(&far).filter(|i| t.m.live[i].user == VICTIM).copied().collect();
        assert_eq!(mine.len(), 8);
        let held: i64 = mine[..stay].iter().map(|i| t.m.live[i].at.price as i64 * UNIT).sum();
        t.w.set_wallet(VICTIM, 1_000_000_000 + held);
        t.rest(HOUSE, Key { side: d.close(), ..d.mark() }, 10);
        let c = t.ok("take", VICTIM, &place(d.mark(), 10, IOC, 0));
        let mut gone = mine[stay..].to_vec();
        gone.reverse();
        assert_eq!(c.cancels(), gone.iter().map(|i| (*i, R_COVER)).collect::<Vec<_>>(), "{stay} stay");
        for (at, ids) in [(at, near), (second, far)] {
            let left: Vec<Id> = ids.into_iter().filter(|i| !gone.contains(i)).collect();
            assert_eq!(take_all(&mut t, at), left, "{d:?}, {stay} stay");
        }
    }
}

/// A level of 400 orders in random turn, 150 of them one account's: they leave together, and one by
/// one from anywhere, and come back with a rollback.
#[test]
fn a_deep_level_keeps_its_order() {
    for (d, seed) in DIRS.into_iter().flat_map(|d| (0..3u64).map(move |s| (d, s))) {
        let mut r = Rng(seed);
        let mut t = Book::new();
        let at = d.key();
        let mut owners: Vec<Address> =
            (0..400).map(|i| [ALICE, BOB, CAROL][usize::from(i >= 150) + usize::from(i >= 280)]).collect();
        for i in (1..owners.len()).rev() {
            owners.swap(i, r.below(i as u64 + 1) as usize);
        }
        let ids: Vec<Id> = owners.iter().map(|&u| t.rest(u, at, 1)).collect();
        if seed == 1 {
            t.block();
        }
        let before = (t.w.level(at), dump(&t.w.h));
        let cp = t.w.h.checkpoint();
        let mut listed = ids.clone();
        for _ in 0..60 {
            let id = r.pick(&listed);
            let u = owners[ids.iter().position(|i| *i == id).unwrap()];
            assert!(!t.w.inner(u, &cancel(id)).unwrap().reverted);
            listed.retain(|i| *i != id);
            assert_eq!(t.w.level(at), (listed.len() as u64, listed.clone()));
        }
        t.w.h.checkpoint_revert(cp);
        assert!((t.w.level(at), dump(&t.w.h)) == before, "rolled back");
        t.ok("cancelAllOrders", ALICE, &cancel_all(M));
        let left: Vec<Id> =
            (0..400).filter(|&i| owners[i] != ALICE).map(|i| ids[i]).collect();
        assert_eq!(t.w.fifo(at), left);
        let taken = t.taken("cancelAllOrders");
        assert_eq!((taken.together, taken.scattered, taken.ids), (1, 1, 150));
        assert_eq!(take_all(&mut t, at), left);
    }
}

/// `cancelMarketOrders` and the expiry over a level that several calls empty: each starts at the
/// first live order, in the order of the queue.
#[test]
fn a_walk_that_ends_in_a_level_goes_on_where_it_stopped() {
    for (d, cold) in DIRS.into_iter().flat_map(|d| [(d, false), (d, true)]) {
        let mut t = Book::new();
        let (at, second) = (d.key(), d.key().at(d.p(-150)));
        let mut ids: Vec<Id> =
            (0..300).map(|i| t.rest([ALICE, BOB, CAROL][i % 3], at, 1)).collect();
        ids.extend((0..20).map(|i| t.rest([ALICE, BOB][i % 2], second, 1)));
        if cold {
            t.block();
        }

        let mut expired = t.clone();
        let c = expired.push(&[M], d.far_index(), false);
        let mut gone: Vec<Id> = c[0].cancels().iter().map(|c| c.0).collect();
        while gone.len() < 320 {
            assert_eq!(expired.w.fifo(at), ids[gone.len().min(300)..300]);
            let c = expired.ok("push", HOUSE, &drain_deferred(M));
            assert!(!c.cancels().is_empty() && c.cancels().iter().all(|r| r.1 == R_BAND));
            gone.extend(c.cancels().iter().map(|c| c.0));
        }
        assert_eq!(gone, ids, "in the order of the queue");

        t.ok("status", ADMIN, &status(M, 2));
        // The far end of the side first.
        let c = t.ok("cancelMarketOrders", ADMIN, &drain_market(M));
        assert_eq!(c.cancels().len(), 256);
        let c = t.ok("cancelMarketOrders", ADMIN, &drain_market(M));
        assert_eq!(c.cancels().len(), 64);
        assert!(t.m.live.is_empty());
    }
}

/// A match that ends inside a level keeps the rest of it, the order it stopped at in front: its
/// quantity is used up, it meets an order of its own account and stops, or it is a conditional order
/// or a liquidation that has met as many orders or accounts as one call may. A maker whose fill is
/// refused leaves on the way.
#[test]
fn a_match_that_stops_in_a_level_keeps_the_rest() {
    let user = |i: usize| Address::from_word(keccak256((i as u64).to_be_bytes()));
    for (d, cold) in DIRS.into_iter().flat_map(|d| [(d, false), (d, true)]) {
        let at = d.key();
        // The taker's side, and the best price of the level's side that it has to reach.
        let taker = Key { side: d.close(), ..at };
        let level = |t: &mut Book, n: usize| -> Vec<Id> {
            let ids = (0..n)
                .map(|i| {
                    t.w.set_wallet(user(i), RICH);
                    t.rest(user(i), at, 2)
                })
                .collect();
            if cold {
                t.block();
            }
            ids
        };

        // Its quantity ends with an order, and in the middle of one.
        for (qty, met, left) in [(6, 3, 3), (7, 4, 3), (1, 1, 0), (20, 10, 10)] {
            let mut t = Book::new();
            let ids = level(&mut t, 10);
            let c = t.ok("take", HOUSE, &place(taker, qty, IOC, 0));
            assert_eq!(c.makers().len(), met);
            assert_eq!(t.w.fifo(at), ids[left..], "{d:?}, {qty}");
        }

        // The third maker cannot pay for its fill: it is cancelled and the match goes on.
        let mut t = Book::new();
        let ids = level(&mut t, 10);
        t.w.set_wallet(user(2), 0);
        let c = t.ok("take", HOUSE, &place(taker, 7, IOC, 0));
        assert_eq!((c.makers().len(), c.cancels()), (4, vec![(ids[2], R_INSOLVENT)]));
        assert_eq!(t.w.fifo(at), ids[4..], "{d:?}");

        // The fifth order is its own.
        for (flags, gone) in [(0, 10), (EXPIRE_TAKER, 4), (EXPIRE_BOTH, 5)] {
            let mut t = Book::new();
            let mut ids = level(&mut t, 4);
            ids.push(t.rest(HOUSE, at, 2));
            ids.extend((4..9).map(|i| {
                t.w.set_wallet(user(i), RICH);
                t.rest(user(i), at, 2)
            }));
            t.ok("take", HOUSE, &place(taker, 18, IOC, flags));
            assert_eq!(t.w.fifo(at), ids[gone..], "{d:?}, {flags}");
        }

        // A stop of ALICE closes 200 against orders of 2: 64 of them fill, and the next 64 in a drain.
        let mut t = Book::new();
        t.open(ALICE, d.0, 200);
        let stop = algo(taker.at(0), STOP_MARKET, d.p(-50), 0, CLOSE_POSITION);
        t.ok("conditional", ALICE, &stop);
        let ids = level(&mut t, 70);
        let c = t.push(&[M], d.p(-50), false).remove(0);
        assert_eq!(c.makers().len(), 64);
        assert_eq!(t.w.fifo(at), ids[64..], "{d:?}");
        t.ok("push", HOUSE, &drain_deferred(M));
        assert!(t.w.fifo(at).is_empty());

        // A liquidation meets as many accounts as it may in one pass.
        let mut t = Book::new();
        t.open(VICTIM, d.0, 300);
        let ids = level(&mut t, 140);
        ruin(&mut t.w, VICTIM);
        let c = t.ok("liquidate", HOUSE, &liquidate(VICTIM));
        let met = c.makers().len();
        assert!(met > 0 && met < 140, "{met}");
        assert_eq!(t.w.fifo(at), ids[met..], "{d:?}");
    }
}

/// Section 1: place + cancel, again and again, at a level with one live order, and self-trade
/// prevention over 65 prices. No level grows.
#[test]
fn a_level_does_not_grow_by_what_is_cancelled() {
    for d in DIRS {
        let mut t = Book::new();
        let at = d.key();
        let one = t.rest(BOB, at, 1);
        for _ in 0..300 {
            let id = t.rest(CHURN, at, 1);
            t.ok("cancelOrder", CHURN, &cancel(id));
            assert_eq!(t.w.fifo(at), [one]);
        }
        let prices: Vec<Key> = (1..=65).map(|k| at.at(d.p(-100 - k * 10))).collect();
        for &at in &prices {
            t.rest(BOB, at, 1);
            t.rest(CHURN, at, 1);
        }
        // CHURN meets its own orders at every price: they go, BOB's fill.
        let c = t.ok("take", CHURN, &place(Key { side: d.close(), ..prices[64] }, 40, IOC, 0));
        assert!(!c.cancels().is_empty() && c.cancels().iter().all(|r| r.1 == R_STP));
        for &at in &prices {
            assert!(t.w.fifo(at).len() <= 2);
        }
    }
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// 1 Seeded random runs
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// SplitMix64.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn one_in(&mut self, n: u64) -> bool {
        self.below(n) == 0
    }
    fn pick<T: Copy>(&mut self, v: &[T]) -> T {
        v[self.below(v.len() as u64) as usize]
    }
}

/// The accounts that trade at random. VICTIM and CHURN have parts of their own.
const TRADERS: [Address; 4] = [ALICE, BOB, CAROL, HOUSE];

struct Run {
    t: Book,
    r: Rng,
    seen: BTreeMap<String, u64>,
}

impl Run {
    /// Fees are on; ALICE and CAROL are cross; every order is small beside the wallets.
    fn new(seed: u64) -> Run {
        let mut t = Book::at(World::with(|m| {
            m.taker_fee_ppm = 400;
            m.maker_fee_ppm = 100;
        }));
        for (u, m) in [ALICE, CAROL].into_iter().flat_map(|u| [(u, M), (u, M2)]) {
            t.ok("type", u, &margin_type(m, true));
        }
        Run { t, r: Rng(seed), seen: BTreeMap::new() }
    }

    fn note(&mut self, what: impl Into<String>) {
        *self.seen.entry(what.into()).or_default() += 1;
    }

    /// A call whose refusal is as good as its success.
    fn call(&mut self, what: &str, u: Address, input: &[u8]) -> Option<Call> {
        let got = self.t.call(what, u, input);
        self.note(format!("{what}: {}", if got.is_ok() { "ok" } else { "refused" }));
        for e in got.iter().flat_map(|c| &c.evs) {
            match *e {
                Ev::Trade { .. } => self.note("trades"),
                Ev::Triggered => self.note("conditional orders triggered"),
                _ => {}
            }
        }
        got.ok()
    }

    /// One of the three levels of a side, the nearest most often; now and then in the other market.
    fn level(&mut self, side: u8) -> Key {
        let k = self.r.pick(&[1, 1, 1, 2, 2, 3]);
        let m = if self.r.one_in(8) { M2 } else { M };
        Key { m, side, price: Dir(side).p(-(k * TICK as i64)) }
    }

    fn any_level(&mut self) -> Key {
        let side = self.r.below(2) as u8;
        self.level(side)
    }

    /// The orders of `u`, by id; of anybody for `None`.
    fn live(&self, u: Option<Address>) -> Vec<Id> {
        let mine = self.t.m.live.iter().filter(|(_, o)| u.is_none_or(|u| o.user == u));
        mine.map(|(id, _)| *id).collect()
    }

    fn some_of(&mut self, u: Address, n: u64) -> Vec<Id> {
        let mut ids = self.live(Some(u));
        let mut v = Vec::new();
        for _ in 0..n {
            if ids.is_empty() {
                break;
            }
            v.push(ids.swap_remove(self.r.below(ids.len() as u64) as usize));
        }
        v
    }

    fn amount(&self, u: Address, m: u64) -> i64 {
        self.t.m.amount.get(&(u, m)).copied().unwrap_or(0)
    }

    fn stp(&mut self) -> u8 {
        self.r.pick(&[0, 0, 0, EXPIRE_TAKER, EXPIRE_BOTH])
    }

    fn step(&mut self) {
        let u = self.r.pick(&TRADERS);
        let side = self.r.below(2) as u8;
        let qty = 1 + self.r.below(9);
        let signed = self.r.one_in(3);
        match self.r.below(100) {
            0..=26 => {
                for _ in 0..1 + self.r.below(3) {
                    let (u, at) = (self.r.pick(&TRADERS), self.level(side));
                    let tif = self.r.pick(&[GTC, GTC, GTC, PO]);
                    let flags = self.stp();
                    self.call("place", u, &place(at, qty, tif, flags));
                }
            }
            27..=39 => {
                let Some(&id) = self.some_of(u, 1).first() else { return };
                if signed {
                    let input = self.t.signer(u).cancel(id);
                    self.call("cancelOrderSigned", HOUSE, &input);
                } else {
                    self.call("cancelOrder", u, &cancel(id));
                }
            }
            40..=44 => {
                let n = 1 + self.r.below(6);
                let ids = self.some_of(u, n);
                if ids.is_empty() {
                } else if signed {
                    let input = self.t.signer(u).batch_cancel(&ids);
                    self.call("batchCancelOrdersSigned", HOUSE, &input);
                } else {
                    self.call("batchCancelOrders", u, &batch_cancel(&ids));
                }
            }
            45..=48 => {
                let ids = self.some_of(u, 3);
                let mut items = Vec::new();
                for _ in 0..1 + self.r.below(3) {
                    items.push(item(self.any_level(), qty, GTC, 0));
                }
                let mode = self.r.below(2) as u8;
                if signed {
                    let input = self.t.signer(u).modify_orders(mode, &ids, items);
                    self.call("modifyOrdersSigned", HOUSE, &input);
                } else {
                    self.call("modifyOrders", u, &modify_orders(mode, &ids, items));
                }
            }
            49..=52 => {
                let mut items = Vec::new();
                for _ in 0..1 + self.r.below(6) {
                    let at = self.any_level();
                    let tif = self.r.pick(&[GTC, GTC, GTC, IOC, FOK, PO]);
                    let price = if self.r.one_in(4) { MARK } else { at.price };
                    items.push(item(at.at(price), qty, tif, self.r.pick(&[0, 0, RO])));
                }
                self.call("batchPlaceOrders", u, &batch_place(items));
            }
            53..=54 => {
                let m = if self.r.one_in(4) { M2 } else { M };
                if signed {
                    let input = self.t.signer(u).cancel_all(m);
                    self.call("cancelAllOrdersSigned", HOUSE, &input);
                } else {
                    self.call("cancelAllOrders", u, &cancel_all(m));
                }
            }
            55..=68 => self.modify(),
            69..=76 => {
                // Across the spread, sometimes through several levels.
                let at = self.level(side).at(Dir(side).p(self.r.pick(&[10, 10, 20, 30])));
                let tif = self.r.pick(&[GTC, IOC, IOC, FOK]);
                let qty = qty * self.r.pick(&[1, 1, 3, 10]);
                let flags = self.stp();
                if self.r.one_in(5) {
                    self.call("market", u, &market_order(at.m, side, qty, flags));
                } else {
                    self.call("take", u, &place(at, qty, tif, flags));
                }
            }
            77..=80 => {
                // An entry with TP/SL; its legs fire at one of the pushes of `nudge`.
                let at = self.level(side);
                let (d, tif) = (Dir(side), self.r.pick(&[GTC, PO]));
                let (tp, sl) = (self.r.pick(&[0, 50, 100, 500]), self.r.pick(&[50, 100, 500]));
                let tp = if tp == 0 { 0 } else { d.p(tp) };
                let at = if self.r.one_in(3) { at.at(d.p(10)) } else { at };
                self.call("entry", u, &entry(at, qty, tif, tp, d.p(-sl)));
            }
            81..=86 => self.reduce_only(),
            87 => self.conditional(u),
            88..=89 => self.nudge(),
            90 => self.cover(),
            91..=92 => self.liquidate(),
            93 => self.expire(),
            94 if self.r.one_in(3) => self.drain(),
            95 => {
                // One account at one level, as in the attack of section 1.
                let at = self.level(side);
                for _ in 0..1 + self.r.below(20) {
                    let c = self.call("place", CHURN, &place(at, 1, PO, 0));
                    let Some(c) = c else { break };
                    self.call("cancelOrder", CHURN, &cancel(c.id()));
                }
            }
            96..=97 => {
                let u = self.r.pick(&TRADERS);
                self.close(u);
            }
            _ => self.t.block(),
        }
    }

    /// Now and then an order of somebody else behind the last one: accounts mix in a level.
    fn mix(&mut self, at: Key) {
        if self.r.one_in(2) {
            let u = self.r.pick(&[HOUSE, BOB, CHURN]);
            let qty = 1 + self.r.below(4);
            self.call("place", u, &place(at, qty, PO, 0));
        }
    }

    fn modify(&mut self) {
        let live = self.live(None);
        if live.is_empty() {
            return;
        }
        let id = self.r.pick(&live);
        let o = self.t.m.live[&id];
        let record = self.t.w.record(id).unwrap();
        let d = Dir(o.at.side);
        let price = match self.r.below(12) {
            0..=1 => o.at.price,
            2 => d.p(20),        // through the spread
            3..=4 => d.p(1_010), // refused: a new best outside the band
            _ => self.level(o.at.side).price,
        };
        let total = match self.r.below(10) {
            0..=1 if record.filled > 0 => record.filled,
            2..=5 => record.quantity,
            _ => record.filled + 1 + self.r.below(9),
        };
        if self.r.one_in(3) {
            let input = self.t.signer(o.user).modify(id, price, total);
            self.call("modifyOrderSigned", HOUSE, &input);
        } else {
            self.call("modifyOrder", o.user, &modify(id, price, total));
        }
    }

    /// Reduce-only orders of an account that holds a position; then a normal order that overtakes
    /// them, at their own level or in front, or a trade that leaves too little for them.
    fn reduce_only(&mut self) {
        let u = self.r.pick(&TRADERS);
        if self.amount(u, M) == 0 {
            let side = self.r.below(2) as u8;
            self.call("take", u, &place(Key { m: M, side, price: Dir(side).p(30) }, 9, IOC, 0));
        }
        let held = self.amount(u, M);
        if held == 0 {
            return;
        }
        let (side, held) = (if held > 0 { SELL } else { BUY }, held.unsigned_abs());
        let near = |k: i64| Key { m: M, side, price: Dir(side).p(-10 * k) };
        for _ in 0..1 + self.r.below(5) {
            let at = near(self.r.pick(&[1, 1, 2, 3]));
            let qty = 1 + self.r.below(held.min(4));
            let tif = self.r.pick(&[GTC, PO]);
            self.call("place", u, &place(at, qty, tif, RO));
            self.mix(at);
        }
        let ro = self.t.m.live.values().filter(|o| o.user == u && o.ro && o.at.m == M);
        let ro: Vec<Key> = ro.map(|o| o.at).collect();
        if ro.is_empty() {
            return;
        }
        match self.r.below(5) {
            0..=2 => {
                let at = if self.r.one_in(3) { near(1 + self.r.below(3) as i64) } else { self.r.pick(&ro) };
                let qty = 1 + self.r.below(held);
                self.call("place", u, &place(at, qty, GTC, 0));
            }
            3 => {
                let qty = 1 + self.r.below(held);
                self.call("take", u, &place(near(-3), qty, IOC, 0));
            }
            _ => {
                let qty = held + self.r.below(3);
                self.call("market", u, &market_order(M, side, qty, 0));
            }
        }
    }

    /// A conditional order that closes: it rests in the book, or meets it, when `nudge` fires it.
    fn conditional(&mut self, u: Address) {
        let held = self.amount(u, M);
        if held == 0 {
            return;
        }
        let d = Dir(if held > 0 { SELL } else { BUY });
        let at = Key { m: M, side: d.0, price: d.p(-10 * (1 + self.r.below(3) as i64)) };
        let qty = 1 + self.r.below(held.unsigned_abs());
        let k = self.r.pick(&[50, 100]);
        // A stop fires when the mark goes the way of the order, a take-profit when it goes back.
        let input = match self.r.below(6) {
            0..=1 => algo(at, STOP, d.p(k), qty, RO),
            2 => algo(at, TAKE_PROFIT, d.p(-k), qty, RO),
            3 => algo(at.at(0), STOP_MARKET, d.p(k), 0, CLOSE_POSITION),
            4 => algo(at.at(0), TAKE_PROFIT_MARKET, d.p(-k), qty, RO),
            // At a callback rate of 0.5 %.
            _ => algo(at.at(50), TRAILING, 0, qty, RO),
        };
        self.call("conditional", u, &input);
    }

    /// The mark moves by 0.5 % or 1 % and comes back: conditional orders fire.
    fn nudge(&mut self) {
        let index = self.r.pick(&[9_900, 9_950, 10_050, 10_100]);
        self.push(index);
        self.push(MARK);
    }

    /// Ends the position of `u` against an order of another account.
    fn close(&mut self, u: Address) {
        let held = self.amount(u, M);
        if held == 0 {
            return;
        }
        let at = Key { m: M, side: if held > 0 { SELL } else { BUY }, price: MARK };
        let maker = if u == HOUSE { BOB } else { HOUSE };
        let maker_at = Key { side: 1 - at.side, ..at };
        self.call("place", maker, &place(maker_at, held.unsigned_abs(), PO, 0));
        self.call("take", u, &place(at, held.unsigned_abs(), IOC, RO));
    }

    /// VICTIM rests a few orders, some with TP/SL and partly filled, and takes a fill that its wallet
    /// covers only without some of them.
    fn cover(&mut self) {
        self.close(VICTIM);
        if self.amount(VICTIM, M) != 0 {
            return;
        }
        self.t.w.set_wallet(VICTIM, RICH);
        let side = self.r.below(2) as u8;
        let mut held = 0;
        for _ in 0..2 + self.r.below(9) {
            let at = Key { m: M, ..self.level(side) };
            let qty = 1 + self.r.below(4);
            let input = if self.r.one_in(3) {
                entry(at, qty, PO, 0, Dir(side).p(-500))
            } else {
                place(at, qty, PO, 0)
            };
            if self.call("place", VICTIM, &input).is_some() {
                held += qty as i64 * 102 * MARK as i64 * UNIT / 100;
            }
            self.mix(at);
        }
        if self.r.one_in(3) {
            let at = Key { m: M, side: 1 - side, price: Dir(side).p(-10) };
            let qty = 1 + self.r.below(12);
            self.call("take", HOUSE, &place(at, qty, IOC, 0));
        }
        let qty = 4 + self.r.below(5);
        self.call("place", HOUSE, &place(Key { m: M, side: 1 - side, price: MARK }, qty, PO, 0));
        // Enough for the fill and for some of the orders.
        let part = self.r.below(4) as i64;
        let wallet = held * part / 4 + qty as i64 * 102 * MARK as i64 * UNIT / 100;
        self.t.w.set_wallet(VICTIM, wallet);
        self.call("take", VICTIM, &place(Key { m: M, side, price: MARK }, qty, IOC, 0));
        self.t.w.set_wallet(VICTIM, RICH);
        self.call("cancelAllOrders", VICTIM, &cancel_all(M));
        self.close(VICTIM);
    }

    /// VICTIM opens a position, rests orders among the others' and is liquidated: against the book,
    /// or, when the position is larger than that, against the accounts on the other side.
    fn liquidate(&mut self) {
        self.close(VICTIM);
        let cross = self.r.one_in(2);
        if self.amount(VICTIM, M) == 0 && self.live(Some(VICTIM)).is_empty() {
            self.call("type", VICTIM, &margin_type(M, cross));
        }
        self.t.w.set_wallet(VICTIM, RICH);
        let side = self.r.below(2) as u8;
        let qty = self.r.pick(&[3, 30, 900]);
        let maker = self.r.pick(&TRADERS);
        let at = Key { m: M, side, price: MARK };
        self.call("place", maker, &place(Key { side: 1 - side, ..at }, qty, PO, 0));
        self.call("take", VICTIM, &place(at, qty, IOC, 0));
        for _ in 0..4 + self.r.below(12) {
            let at = Key { m: M, ..self.any_level() };
            let qty = 1 + self.r.below(4);
            self.call("place", VICTIM, &place(at, qty, PO, 0));
            self.mix(at);
        }
        if self.amount(VICTIM, M) != 0 {
            ruin(&mut self.t.w, VICTIM);
            if self.r.one_in(2) {
                self.call("liquidate", HOUSE, &liquidate(VICTIM));
            }
            self.push(MARK);
        }
        self.t.w.set_wallet(VICTIM, RICH);
    }

    /// The oracle moves both markets, and what it left over is drained.
    fn push(&mut self, index: u64) {
        let batch = self.r.one_in(2);
        for c in self.t.push(&[M, M2], index, batch) {
            for e in &c.evs {
                if let Ev::Triggered = e {
                    self.note("conditional orders triggered");
                }
            }
        }
        for m in [M, M2] {
            while storage::load_market(&mut self.t.w.h, m).unwrap().unwrap().deferred_work != 0 {
                self.call("push", HOUSE, &drain_deferred(m)).expect("a drain");
            }
        }
    }

    /// The mark moves so far that one side falls out of the band, and comes back.
    fn expire(&mut self) {
        let index = self.r.pick(&[8_900, 9_070, 9_080, 10_970, 11_140, 11_300]);
        self.push(index);
        self.push(MARK);
    }

    fn drain(&mut self) {
        // More than one call's budget, sometimes.
        if self.r.one_in(2) {
            for _ in 0..40 {
                let (u, side) = (self.r.pick(&TRADERS), self.r.below(2) as u8);
                let mut orders = Vec::new();
                for _ in 0..15 {
                    orders.push(item(Key { m: M, ..self.level(side) }, 1, PO, 0));
                }
                self.call("batchPlaceOrders", u, &batch_place(orders));
                for id in self.some_of(u, 3) {
                    self.call("cancelOrder", u, &cancel(id));
                }
            }
        }
        self.call("status", ADMIN, &status(M, 2)).unwrap();
        while self.t.m.live.values().any(|o| o.at.m == M) {
            let c = self.call("cancelMarketOrders", ADMIN, &drain_market(M)).expect("a drain");
            self.note(if c.cancels().len() == 256 { "drain cut short" } else { "drain done" });
        }
        self.call("status", ADMIN, &status(M, 0)).unwrap();
    }
}

type Seen = BTreeMap<String, u64>;

/// One seed: by which paths orders left their levels, and what happened.
fn random_run(seed: u64, steps: usize) -> (BTreeMap<String, Taken>, Seen) {
    let mut run = Run::new(seed);
    for i in 0..steps {
        let step = std::panic::AssertUnwindSafe(|| run.step());
        if let Err(e) = std::panic::catch_unwind(step) {
            eprintln!("seed {seed}, step {i}, call {}", run.t.calls);
            std::panic::resume_unwind(e);
        }
    }
    run.t.block();
    run.seen.insert("calls".into(), run.t.calls);
    (run.t.m.taken, run.seen)
}

/// Runs the seeds, `threads` at a time, and prints how often each path took ids out of a level.
fn random_runs(seeds: std::ops::Range<u64>, steps: usize, threads: usize) -> BTreeMap<String, Taken> {
    let jobs = std::sync::Mutex::new(seeds);
    let total = std::sync::Mutex::new((BTreeMap::<String, Taken>::new(), Seen::new()));
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| loop {
                let Some(seed) = jobs.lock().unwrap().next() else { return };
                let (taken, seen) = random_run(seed, steps);
                let mut all = total.lock().unwrap();
                taken.iter().for_each(|(k, n)| all.0.entry(k.clone()).or_default().add(n));
                seen.into_iter().for_each(|(k, n)| *all.1.entry(k).or_default() += n);
            });
        }
    });
    let (taken, seen) = total.into_inner().unwrap();
    eprintln!("{:26}{:>8}{:>8}{:>8}{:>8}{:>8}{:>10}{:>10}{:>8}", "left by", "ids", "only", "first",
        "middle", "last", "together", "scattered", "whole");
    for (p, n) in &taken {
        eprintln!("{p:26}{:>8}{:>8}{:>8}{:>8}{:>8}{:>10}{:>10}{:>8}", n.ids, n.only, n.first,
            n.middle, n.last, n.together, n.scattered, n.whole);
    }
    eprintln!("{seen:#?}");
    taken
}

/// Every path, whether it can take an order out of the middle of a level, and several together. (No
/// maker of these runs is insolvent: [`a_match_that_stops_in_a_level_keeps_the_rest`] has one.)
const PATHS: [(&str, bool, bool); 21] = [
    ("cancelOrder", true, false),
    ("cancelOrderSigned", true, false),
    ("batchCancelOrders", true, false),
    ("batchCancelOrdersSigned", true, false),
    ("cancelAllOrders", true, true),
    ("cancelAllOrdersSigned", true, true),
    ("modifyOrder", true, false),
    ("modifyOrderSigned", true, false),
    ("modifyOrders", true, false),
    ("modifyOrdersSigned", true, false),
    ("liquidation, swept", true, true),
    ("liquidation, called", true, true),
    ("adl", true, true),
    ("reduce-only shrank", true, true),
    ("reduce-only would open", true, true),
    ("reduce-only overtaken", true, true),
    ("margin cover", true, true),
    ("band expiry", false, false),
    ("cancelMarketOrders", false, false),
    ("fill", false, false),
    ("self-trade prevention", false, false),
];

/// Every path took at least `n` ids out, from the middle and several together where it can.
fn every_path_did_it(taken: &BTreeMap<String, Taken>, n: u64) {
    for (path, middle, together) in PATHS {
        let t = taken.get(path).copied().unwrap_or_default();
        assert!(t.ids >= n, "`{path}` took {} ids out", t.ids);
        assert!(!middle || t.middle >= n / 10, "`{path}`: {t:?}");
        assert!(!together || t.together >= n / 10 && t.scattered >= n / 20, "`{path}`: {t:?}");
    }
}

#[test]
fn random_runs_keep_every_level() {
    every_path_did_it(&random_runs(0..12, 1_000, 4), 60);
}

/// Many seeds.
#[test]
#[ignore = "20 s in an optimised build; run it on a change of a removal or of the match walk"]
fn random_runs_at_length() {
    every_path_did_it(&random_runs(1_000..1_200, 5_000, 5), 4_000);
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// 5 Rollback
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// Random calls of one transaction under nested checkpoints, some rolled back: a rollback puts back
/// every blob and every level, and in the end the state is that of the calls that stayed. With a copy
/// of the engine beside it, which shares every `Arc`, and without one.
#[test]
fn nested_checkpoints_put_the_levels_back() {
    let (mut undone, mut kept) = ([0u64; 2], [0u64; 2]);
    for seed in 0..48u64 {
        let mut r = Rng(seed);
        let mut w = World::new();
        let keys = [Key { m: M, side: BUY, price: 9_990 }, Key { m: M, side: SELL, price: 10_010 }];
        for i in 0..16 {
            assert!(!w.call(USERS[i % 3], &place(keys[i % 2], 2, GTC, 0)).unwrap().reverted);
        }
        // The level's `Arc` is the committed store's at the first touch, or it is resident.
        if seed % 3 != 0 {
            w.end_block();
        } else {
            w.h.logs.clear();
            w.h.commit_tx();
        }
        let start = w.clone();
        let share = seed % 2 == 0;

        struct Mark {
            cp: crate::host::MemCheckpoint,
            bytes: Store,
            levels: [(u64, Vec<Id>); 2],
            copy: Option<World>,
            calls: usize,
        }
        let mut open: Vec<Mark> = Vec::new();
        // The call, and how many ids it took out: alone, and together.
        let mut calls: Vec<(Address, Vec<u8>, [u64; 2])> = Vec::new();
        for _ in 0..400 {
            match r.below(14) {
                0..=1 if open.len() < 6 => open.push(Mark {
                    bytes: dump(&w.h),
                    levels: keys.map(|k| w.level(k)),
                    copy: share.then(|| w.clone()),
                    cp: w.h.checkpoint(),
                    calls: calls.len(),
                }),
                2 if !open.is_empty() => {
                    // The innermost, or one further out with everything in it.
                    let at = open.len() - 1 - r.below(open.len() as u64) as usize;
                    let mark = open.drain(at..).next().unwrap();
                    w.h.checkpoint_revert(mark.cp);
                    assert_eq!(keys.map(|k| w.level(k)), mark.levels, "seed {seed}");
                    assert!(dump(&w.h) == mark.bytes, "seed {seed}: the store after a rollback");
                    if let Some(copy) = mark.copy {
                        assert!(w.h.live.resident_disagreements(&copy.h.live).is_empty());
                        assert_eq!(keys.map(|k| copy.level(k)), mark.levels, "the copy");
                    }
                    for c in calls.drain(mark.calls..) {
                        undone[0] += c.2[0];
                        undone[1] += c.2[1];
                    }
                }
                3 if !open.is_empty() => {
                    w.h.checkpoint_commit();
                    open.pop();
                }
                kind => {
                    let at = r.pick(&keys);
                    let own = w.fifo(at);
                    let own = (!own.is_empty()).then(|| r.pick(&own));
                    let owner = |w: &World, id| Address::from(w.record(id).unwrap().owner);
                    let u = r.pick(&USERS);
                    let (u, input) = match (kind, own) {
                        (4..=6, Some(id)) => (owner(&w, id), cancel(id)),
                        (7..=8, Some(id)) => {
                            let d = Dir(at.side);
                            let price = r.pick(&[at.price, at.price, d.p(1_010), d.p(-50)]);
                            (owner(&w, id), modify(id, price, 3))
                        }
                        (9, _) if r.one_in(2) => (u, cancel_all(M)),
                        (10, _) if r.one_in(3) => {
                            (u, place(Key { side: 1 - at.side, ..at }, 5, IOC, 0))
                        }
                        _ => (u, place(at, 1 + r.below(3), GTC, 0)),
                    };
                    let out = w.inner(u, &input).unwrap();
                    let evs = out.evs();
                    let gone = |e: &&Ev| matches!(e, Ev::Cancelled { .. } | Ev::Modified { .. });
                    let gone = evs.iter().filter(gone).count() as u64;
                    let several = input == cancel_all(M);
                    calls.push((u, input, if several { [0, gone] } else { [gone, 0] }));
                    for key in keys {
                        let (count, ids) = w.level(key);
                        assert_eq!(count, ids.len() as u64);
                        assert!(ids.iter().all(|i| w.record(*i).is_some()));
                    }
                }
            }
        }
        for c in &calls {
            kept[0] += c.2[0];
            kept[1] += c.2[1];
        }
        let mut again = start;
        for (u, input, _) in &calls {
            again.inner(*u, input).unwrap();
        }
        assert_eq!(keys.map(|k| w.level(k)), keys.map(|k| again.level(k)), "seed {seed}");
        assert!(dump(&w.h) == dump(&again.h), "seed {seed}: the calls that stayed");
    }
    eprintln!("ids taken out alone and by cancel-all: {undone:?} undone, {kept:?} stayed");
    assert!(undone.iter().chain(&kept).all(|&n| n >= 100), "{undone:?} undone, {kept:?} stayed");
}

/// The store's two level ops alone against a plain list: random rests and removals of one or several
/// ids, given in any order, now and then one that is not listed, under savepoints and rollbacks, with
/// the `Arc` shared or not. Short levels, so they empty and begin again within one savepoint.
#[test]
fn the_store_edits_a_level_as_a_list() {
    type List = (u64, Vec<[u8; 32]>);
    let list = |s: &TypedPerpStore| -> List {
        s.bid_level(M, MARK).map_or((0, Vec::new()), |l| (l.count, l.ids.iter().copied().collect()))
    };
    let [mut ones, mut severals, mut emptied, mut back] = [0u64; 4];
    for seed in 0..400u64 {
        let (mut r, mut s) = (Rng(seed), TypedPerpStore::default());
        s.fill_bid_level(M, MARK, None);
        let most = [3, 6, 12, 40][seed as usize % 4];
        let (mut want, mut next): (List, u64) = ((0, Vec::new()), 0);
        let mut marks: Vec<(usize, List, Option<TypedPerpStore>)> = Vec::new();
        for _ in 0..600 {
            match r.below(12) {
                0 if marks.len() < 5 => {
                    let copy = r.one_in(2).then(|| s.clone());
                    marks.push((s.savepoint(), want.clone(), copy));
                }
                1 if !marks.is_empty() => {
                    let at = r.below(marks.len() as u64) as usize;
                    let (pos, was, copy) = marks.drain(at..).next().unwrap();
                    s.rollback_to(pos);
                    want = was;
                    if let Some(copy) = copy {
                        assert_eq!(list(&copy), want, "seed {seed}: the copy");
                    }
                    back += 1;
                }
                2 if r.one_in(6) => {
                    marks.clear();
                    s.release_tx();
                }
                3..=6 if want.1.len() < most => {
                    next += 1;
                    let id = keccak256(next.to_be_bytes()).0;
                    s.level_push(Side::Buy, M, MARK, id);
                    want.1.push(id);
                    want.0 += 1;
                }
                _ if !want.1.is_empty() => {
                    let n = if r.one_in(2) { 1 } else { 1 + r.below(want.1.len() as u64) };
                    let mut pool = want.1.clone();
                    let mut ids = Vec::new();
                    for _ in 0..n {
                        ids.push(pool.swap_remove(r.below(pool.len() as u64) as usize));
                    }
                    if r.one_in(2) {
                        ids.sort_unstable_by_key(|i| want.1.iter().position(|j| i == j));
                    }
                    if r.one_in(10) {
                        ids[0] = [0xee; 32];
                    }
                    let left = s.level_remove(Side::Buy, M, MARK, &ids).unwrap();
                    want.1.retain(|i| !ids.contains(i));
                    want.0 = want.0.saturating_sub(n);
                    if want.0 == 0 {
                        want.1.clear();
                    }
                    assert_eq!(left, want.0, "seed {seed}");
                    ones += u64::from(n == 1);
                    severals += u64::from(n > 1);
                    emptied += u64::from(left == 0);
                }
                _ => {}
            }
            assert_eq!(list(&s), want, "seed {seed}");
        }
    }
    eprintln!("{ones} removals of one, {severals} of several, {emptied} of the last, {back} rollbacks");
    assert!(ones.min(severals).min(emptied).min(back) > 5_000);
}

/// A level that nobody else holds is edited where it is: after one order has left, and after the
/// rollback, its list lies in the same buffer. The same for several orders.
#[test]
fn a_removal_copies_no_list() {
    for (d, ids) in DIRS.into_iter().flat_map(|d| [(d, 1), (d, 3)]) {
        let mut t = Book::new();
        let at = d.key();
        let mine = mixed(&mut t, at, 9, 0b0100_1010, ALICE, false, false);
        let mut w = t.w;
        w.h.logs.clear();
        w.h.commit_tx();
        let buffer = |w: &World| {
            let ids = &w.resident(at).unwrap().ids;
            (ids.as_slices().0.as_ptr(), ids.len())
        };
        let before = buffer(&w);
        let cp = w.h.checkpoint();
        let input = if ids == 1 { cancel(mine[6]) } else { cancel_all(M) };
        assert!(!w.inner(ALICE, &input).unwrap().reverted);
        assert_eq!(buffer(&w), (before.0, 9 - ids));
        w.h.checkpoint_revert(cp);
        assert_eq!(buffer(&w), before);
    }
}

/// Orders that leave one level together cost one write to it: three writes less than from four levels
/// (where others stay, so no price leaves the index).
#[test]
fn one_write_for_all_orders_of_a_level() {
    for (d, way) in DIRS.into_iter().flat_map(|d| {
        [Way::CancelAll, Way::MarginCover, Way::Liquidate, Way::Adl, Way::ReduceOnly].map(|w| (d, w))
    }) {
        let writes = |levels: usize| {
            let mut t = Book::new();
            way.prepare(&mut t, d);
            let mut ids = Vec::new();
            for i in 0..4 {
                let at = d.key().at(d.p(-100 - 10 * (i % levels) as i64));
                t.rest(BOB, at, 1);
                let flags = if way == Way::ReduceOnly { RO } else { 0 };
                ids.push(t.rests(way.owner(), at, &place(at, 1, GTC, flags)));
            }
            let (path, caller, input) = way.call(&mut t, d, &ids);
            let before = t.w.h.perp_write_count();
            assert_eq!(t.ok(path, caller, &input).cancels().len(), 4);
            t.w.h.perp_write_count() - before
        };
        assert_eq!(writes(1) + 3, writes(4), "{way:?}, {d:?}");
    }
}

/// With the failpoints (`--features fault-inject`).
#[cfg(feature = "fault-inject")]
mod faults {
    use super::*;
    use crate::fault::{self, FaultKind, FAULT_REASON};

    /// What the block would commit now, the replay guard's keys left out.
    fn delta(h: &InMemoryHost) -> Store {
        let d = h.clone().end_block();
        d.into_iter().filter(|(k, _)| !is_replay_guard_key(k)).map(|(k, e)| (k, e.bytes)).collect()
    }

    /// Every write of every call that takes an order out fails in turn. `Reject`: the call reverts,
    /// and the blobs, the levels and the cache are what they were. `Fatal`: the call fails, and the
    /// transaction is thrown away. Then the same call does what it does without the fault.
    #[test]
    fn a_fault_after_every_write() {
        let _lock = crate::trading::tests::lock_tripwire_counter();
        let _counted = crate::call::allow_backstop();
        let mut swept = 0;
        for (d, p) in DIRS.into_iter().flat_map(|d| PLACES.map(|p| (d, p))) {
            for (s, cold) in scenes(d, p, 0).into_iter().flat_map(|s| [(s.clone(), false), (s, true)]) {
                let mut s = s;
                if cold {
                    s.t.block();
                }
                let signed = s.name.ends_with("Signed");
                let start = &s.t.w;
                let (before, block) = (dump(&start.h), delta(&start.h));
                let level = start.level(s.at);
                let mut whole = start.clone();
                let armed = fault::arm(u64::MAX, FaultKind::Reject);
                let want = whole.call(s.caller, &s.input).unwrap();
                drop(armed);
                let (points, done) = (fault::hits(), dump(&whole.h));
                assert!(points >= want.writes, "{}: a write without a failpoint", s.name);
                for (kind, k) in [FaultKind::Reject, FaultKind::Fatal]
                    .into_iter()
                    .flat_map(|kind| (1..=points).map(move |k| (kind, k)))
                {
                    let at = format!("{}, {d:?}, {p:?}, cold {cold}, {kind:?} at write {k}", s.name);
                    let mut w = start.clone();
                    let armed = fault::arm(k, kind);
                    let got = w.call(s.caller, &s.input);
                    drop(armed);
                    assert!(fault::take_tripped(), "{at}");
                    match (kind, got) {
                        (FaultKind::Fatal, got) => {
                            assert!(matches!(got, Err(PerpError::Fatal(_))), "{at}: {got:?}");
                            w.h.discard_tx();
                        }
                        (FaultKind::Reject, got) => {
                            let out = got.unwrap();
                            if !out.reverted {
                                // The clean-up of the replay guard may fail without the call.
                                assert!(signed && k <= 4, "{at}: swallowed");
                                assert!(dump(&w.h) == done, "{at}");
                                continue;
                            }
                            if s.accepted {
                                assert!(reason(&out.bytes).contains(FAULT_REASON), "{at}");
                            }
                            assert!(w.h.logs.is_empty(), "{at}");
                        }
                    }
                    assert_eq!(w.level(s.at), level, "{at}");
                    assert!(dump(&w.h) == before, "{at}: the store");
                    assert!(delta(&w.h) == block, "{at}: what the block would commit");
                    assert!(w.h.live.resident_disagreements(&start.h.live).is_empty(), "{at}");
                    assert_eq!(start.level(s.at), level, "{at}: the copy that shared the level");
                    swept += 1;
                    if !signed {
                        let again = w.call(s.caller, &s.input).unwrap();
                        assert_eq!((again.reverted, &again.bytes), (want.reverted, &want.bytes));
                        assert_eq!(again.logs, want.logs, "{at}: again");
                        assert!(dump(&w.h) == done, "{at}: again");
                    }
                }
            }
        }
        eprintln!("{swept} faults");
        assert!(swept > 5_000, "{swept}");
    }

    /// Section 2: a removal reads the record of no other order. Whatever the call, a level with 30
    /// more orders costs it no read more; and a storage error at any of its reads is `Fatal`, never a
    /// refusal, never an id kept or dropped.
    #[test]
    fn a_removal_reads_no_other_order_and_every_read_can_fail() {
        for (d, p) in DIRS.into_iter().flat_map(|d| PLACES.map(|p| (d, p))) {
            let of = |more| scenes(d, p, more).into_iter().chain(system_scenes(d, p, more));
            let reads = |s: &mut Scene| {
                s.t.block();
                let armed = fault::arm_read(u64::MAX);
                let out = s.t.w.clone().call(s.caller, &s.input).unwrap();
                drop(armed);
                assert_eq!(out.reverted, !s.accepted, "{}", s.name);
                fault::read_hits()
            };
            let deep: Vec<u64> = of(30).map(|mut s| reads(&mut s)).collect();
            for (i, mut s) in of(0).enumerate() {
                let n = reads(&mut s);
                assert_eq!(n, deep[i], "{}, {d:?}, {p:?}: reads", s.name);
                let before = dump(&s.t.w.h);
                for k in 1..=n {
                    let mut w = s.t.w.clone();
                    let armed = fault::arm_read(k);
                    let got = w.call(s.caller, &s.input);
                    drop(armed);
                    assert!(fault::take_read_tripped());
                    assert!(matches!(got, Err(PerpError::Fatal(_))), "{}, read {k}: {got:?}", s.name);
                    w.h.discard_tx();
                    assert!(dump(&w.h) == before, "{}, read {k}", s.name);
                }
            }
        }
    }

    /// The oracle's push, each write failing in turn: an item of a sweep that fails is skipped and
    /// rolled back, with the ids it took out. The push then equals one that skips that item at its
    /// start. So the orders that expired before it and after it are gone, and it has its place.
    #[test]
    fn a_skipped_item_puts_its_ids_back() {
        let _lock = crate::trading::tests::lock_tripwire_counter();
        let _counted = crate::call::allow_backstop();
        let _skips = crate::sweep_skip::allow_sweep_skip();
        let mut skipped = BTreeMap::<&str, u64>::new();
        for (d, p) in DIRS.into_iter().flat_map(|d| PLACES.map(|p| (d, p))) {
            for s in system_scenes(d, p, 0) {
                if s.name == "cancelMarketOrders" {
                    continue;
                }
                let start = &s.t.w;
                let before = dump(&start.h);
                let mut whole = start.clone();
                let armed = fault::arm(u64::MAX, FaultKind::Reject);
                whole.call(s.caller, &s.input).unwrap();
                drop(armed);
                // Every write of the first items, then one here and there.
                let points = fault::hits();
                for k in (1..=points).filter(|k| *k <= 80 || k % 7 == 0) {
                    let at = format!("{}, {d:?}, {p:?}, write {k}", s.name);
                    let mut w = start.clone();
                    let armed = fault::arm(k, FaultKind::Reject);
                    let out = w.call(s.caller, &s.input).unwrap();
                    drop(armed);
                    assert!(fault::take_tripped(), "{at}");
                    let (count, ids) = w.level(s.at);
                    assert_eq!(count, ids.len() as u64, "{at}");
                    assert!(ids.iter().all(|i| w.record(*i).is_some()), "{at}");
                    if out.reverted {
                        assert!(dump(&w.h) == before, "{at}");
                        continue;
                    }
                    let skips = fault::take_skip_log();
                    assert_eq!(skips.len(), 1, "{at}: {skips:?}");
                    let mut r = start.clone();
                    let forced = fault::force_skip(&skips[0]);
                    let reference = r.call(s.caller, &s.input).unwrap();
                    drop(forced);
                    assert!(fault::forced_skip_consumed(), "{at}");
                    assert_eq!(out.logs, reference.logs, "{at}");
                    assert_eq!(w.level(s.at), r.level(s.at), "{at}");
                    assert!(dump(&w.h) == dump(&r.h), "{at}: the store");
                    if s.name == "band expiry" {
                        // The item kept its order, and that order its place: 64 others expired.
                        let was = start.fifo(s.at);
                        let stays: Vec<Id> = was.into_iter().filter(|i| ids.contains(i)).collect();
                        assert_eq!(ids, stays, "{at}");
                    }
                    *skipped.entry(s.name).or_default() += 1;
                }
            }
        }
        eprintln!("skipped items: {skipped:?}");
        assert!(skipped.len() == 4 && skipped.values().all(|&n| n >= 100), "{skipped:?}");
    }
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// 6 Levels that break the rule
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// Section 4. Such a level is an engine fault; it is planted here. It must hold up neither the owner of
/// an order nor the market.
mod broken {
    use super::*;

    fn plant(w: &mut World, at: Key, count: u64, ids: &[Id], cold: bool) {
        let ids: Vec<[u8; 32]> = ids.iter().map(|i| i.0).collect();
        match at.side {
            BUY => storage::save_bid_level(&mut w.h, at.m, at.price, count, &ids).unwrap(),
            _ => storage::save_ask_level(&mut w.h, at.m, at.price, count, &ids).unwrap(),
        }
        w.h.commit_tx();
        if cold {
            w.end_block();
        }
    }

    /// The level does not list the order that leaves: the call goes through as if it did, the count
    /// goes down by one, the others stay where they are.
    #[test]
    fn an_order_its_level_does_not_list_can_leave() {
        let _faults = storage::level_check::allow_faults();
        let mut n = 0;
        for (d, p) in DIRS.into_iter().flat_map(|d| PLACES.map(|p| (d, p))) {
            for (s, cold) in all_scenes(d, p).flat_map(|s| [(s.clone(), false), (s, true)]) {
                // These two find the order by the level, `modifyOrder, refused` changes nothing.
                if !s.accepted || matches!(s.name, "band expiry" | "cancelMarketOrders") {
                    continue;
                }
                let name = format!("{}, {d:?}, {p:?}, cold {cold}", s.name);
                let mut sound = s.t.w.clone();
                let want = sound.call(s.caller, &s.input).unwrap();
                let mut w = s.t.w.clone();
                let count = w.level(s.at).0;
                plant(&mut w, s.at, count, &s.left, cold);
                let bytes = dump(&w.h);
                let cp = w.h.checkpoint();
                let out = w.inner(s.caller, &s.input).unwrap();
                assert!(!out.reverted, "{name}: {}", reason(&out.bytes));
                assert_eq!((&out.bytes, &out.logs), (&want.bytes, &want.logs), "{name}");
                assert_eq!(w.level(s.at), sound.level(s.at), "{name}");
                assert!(dump(&w.h) == dump(&sound.h), "{name}: the store");
                w.h.checkpoint_revert(cp);
                assert_eq!(w.level(s.at), (count, s.left.clone()), "{name}: rolled back");
                assert!(dump(&w.h) == bytes, "{name}: the store after a rollback");
                n += 1;
            }
        }
        eprintln!("{n} calls");
    }

    /// Three orders leave together and one of them is not listed: the two others go, the count goes
    /// down by three. When it falls to 0, the level is gone, whatever it lists.
    #[test]
    fn one_of_several_is_not_listed() {
        let _faults = storage::level_check::allow_faults();
        let ways = [Way::CancelAll, Way::Batch(0), Way::Batch(1), Way::MarginCover, Way::Liquidate,
            Way::Adl, Way::ReduceOnly];
        for (d, way) in DIRS.into_iter().flat_map(|d| ways.map(|w| (d, w))) {
            for (missing, last) in (0..3).flat_map(|k| [(k, false), (k, true)]) {
                let name = format!("{way:?}, {d:?}, {missing} missing, last {last}");
                let mut t = Book::new();
                way.prepare(&mut t, d);
                let at = d.key();
                let ids = mixed(&mut t, at, 7, 0b0110010, way.owner(), way == Way::ReduceOnly, false);
                let mine = [ids[1], ids[4], ids[5]];
                let (_, caller, input) = way.call(&mut t, d, &mine);
                let mut w = t.w;
                let mut listed = ids.clone();
                listed.retain(|i| *i != mine[missing]);
                plant(&mut w, at, if last { 3 } else { 7 }, &listed, missing == 1);
                let bytes = dump(&w.h);
                let cp = w.h.checkpoint();
                let out = w.inner(caller, &input).unwrap();
                assert!(!out.reverted, "{name}: {}", reason(&out.bytes));
                let left: Vec<Id> = ids.iter().copied().filter(|i| !mine.contains(i)).collect();
                let want = if last { (0, Vec::new()) } else { (4, left) };
                assert_eq!(w.level(at), want, "{name}");
                assert_eq!(w.prices(M, d.0).contains(&at.price), !last, "{name}: its price");
                assert!(mine.iter().all(|i| w.record(*i).is_none()), "{name}");
                w.h.checkpoint_revert(cp);
                assert!(dump(&w.h) == bytes, "{name}: the store after a rollback");
            }
        }
    }

    /// A level that lists ids without a record, or of an order that has ended, beside two live ones
    /// that the count counts. A match, a FOK, the expiry, `cancelMarketOrders` and a cancel pass over
    /// them; none is touched or logged. A match drops those it passes and counts what it leaves.
    #[test]
    fn a_listed_id_without_a_live_order_is_passed_over() {
        let _faults = storage::level_check::allow_faults();
        for (d, cold, ended) in DIRS
            .into_iter()
            .flat_map(|d| [(d, false), (d, true)])
            .flat_map(|(d, cold)| [(d, cold, false), (d, cold, true)])
        {
            let name = format!("{d:?}, cold {cold}, ended {ended}");
            let at = d.key();
            let mut t = Book::new();
            let (a, b) = (t.rest(ALICE, at, 3), t.rest(BOB, at, 3));
            t.ok("status", ADMIN, &status(M, 0));
            let mut start = t.w;
            let ghosts: Vec<Id> = (1..=70u8).map(|i| Id([i; 32])).collect();
            if ended {
                for (i, g) in ghosts.iter().enumerate() {
                    let mut o = start.record(a).unwrap();
                    o.status = [OrderStatus::Filled, OrderStatus::Cancelled][i % 2];
                    storage::save_order(&mut start.h, &g.0, &o).unwrap();
                }
            }
            let mut ids = ghosts.clone();
            ids.insert(66, a);
            ids.insert(68, b);
            plant(&mut start, at, 2, &ids, cold);
            let gone = |out: &Out| -> Vec<(Id, u8)> {
                let row = |e: Ev| match e {
                    Ev::Cancelled { id, reason, .. } => Some((id, reason)),
                    Ev::Trade { maker, .. } => Some((maker, u8::MAX)),
                    _ => None,
                };
                out.evs().into_iter().filter_map(row).collect()
            };
            let other = Key { side: d.close(), ..at };

            // A match fills both, more than 64 ids into the level. With quantity left it passes the
            // ids behind them too, and the level is gone; without, the next one does.
            for (qty, tif, left) in [(6, IOC, 3), (6, FOK, 3), (7, IOC, 0)] {
                let mut w = start.clone();
                let out = w.call(HOUSE, &place(other, qty, tif, 0)).unwrap();
                assert!(!out.reverted, "{name}: {}", reason(&out.bytes));
                assert_eq!(gone(&out), [(a, u8::MAX), (b, u8::MAX)], "{name}");
                assert_eq!(w.level(at), (left as u64, ids[72 - left..].to_vec()), "{name}");
                assert!(!w.call(HOUSE, &place(other, 1, IOC, 0)).unwrap().reverted);
                assert_eq!((w.level(at).0, w.prices(M, d.0)), (0, vec![]), "{name}");
            }
            // One that fills only the first leaves the second, and what it passed is gone.
            let mut w = start.clone();
            w.call(HOUSE, &place(other, 3, IOC, 0)).unwrap();
            assert_eq!(w.level(at), (5, ids[67..].to_vec()), "{name}");
            // A FOK for more than the live ones have is refused.
            let mut w = start.clone();
            assert!(w.call(HOUSE, &place(other, 7, FOK, 0)).unwrap().reverted, "{name}");

            // The expiry.
            let mut w = start.clone();
            w.h.now += INTERVAL;
            let ts = w.h.now;
            let out = w.call(ADMIN, &push_input(M, d.far_index(), ts)).unwrap();
            assert_eq!(gone(&out), [(a, R_BAND), (b, R_BAND)], "{name}");
            assert_eq!((w.level(at).0, w.prices(M, d.0)), (0, vec![]), "{name}");

            // The drain, done in one call.
            let mut w = start.clone();
            w.call(ADMIN, &status(M, 2)).unwrap();
            let out = w.call(ADMIN, &drain_market(M)).unwrap();
            assert!(!out.reverted, "{name}: {}", reason(&out.bytes));
            assert_eq!(gone(&out), [(a, R_MARKET), (b, R_MARKET)], "{name}");
            assert_eq!((w.level(at).0, w.prices(M, d.0)), (0, vec![]), "{name}");
            let ret = cancelMarketOrdersCall::abi_decode_returns(&out.bytes).unwrap();
            assert!(ret.done && ret.cancelledOrders == 2);

            // Its owners' cancels take their own ids, and the last one the level.
            let mut w = start.clone();
            assert!(!w.call(ALICE, &cancel(a)).unwrap().reverted);
            ids.retain(|i| *i != a);
            assert_eq!(w.level(at), (1, ids.clone()), "{name}");
            assert!(!w.call(BOB, &cancel_all(M)).unwrap().reverted);
            assert_eq!((w.level(at).0, w.prices(M, d.0)), (0, vec![]), "{name}");
        }
    }
}
