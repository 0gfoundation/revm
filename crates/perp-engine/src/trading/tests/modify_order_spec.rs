//! **`modifyOrder` (v47), written from the specification**
//! (`docs/perpdex-v47-modify-order-spec.md`, v0.2) and the ABI texts (`interface.rs`). The
//! expectations were written before the handler (`trading::modify_order`) was read.
//!
//! Every call goes through the full shell ([`World::raw`]) on an [`InMemoryHost`], one transaction
//! each.
//!
//! # What every successful call is held to ([`World::ok`])
//!
//! * [`Mirror`] rebuilds the open orders, the queue of every price level, the positions' lives and
//!   what each order opened from the EVENTS ALONE, the way the `OrderModified` text tells a consumer
//!   to: remove the book entry at `OrderModified`, add the new one at `OrderRested`. It also judges
//!   the order of the events, price-time priority of every fill, that no order fills more than its
//!   last total, and the quantity of every set of legs;
//! * [`World::check`] compares the mirror with `getOrder`, `getOpenOrders`, `getOrderTpsl`,
//!   `getBookPrices`, the raw levels, the owners' lists and the records: an id is at most once in at
//!   most one FIFO, a level's count is its number of live orders, no record is left behind;
//! * wallets, margins, open notionals and the insurance fund add up to the same sum.
//!
//! # What every refused call is held to ([`World::refused`])
//!
//! Store bytes, the block's delta, the views and the logs are what they were; a signed call leaves
//! its replay burn and nothing else; and the writes it made are EXACTLY the ones it declared to the
//! shell (section 6), so an over-declaration that would hide a fault fails here too.
//!
//! # Map
//!
//! 1 the call · 2 a move · 3 TP/SL in place · 4 a total not above what has filled · 5 the refusal
//! matrix · 6 signed · 7 the FIFO rule · 8 TP/SL over an order's life · 9 moves that match · 10 the
//! differential check against cancel-and-place ([`oracle`]) · 11 seeded random runs · 12 faults.

use std::collections::{BTreeMap, BTreeSet};

use alloy_sol_types::{SolCall, SolError, SolEvent};
use ed25519_dalek::{Signer, SigningKey};
use perp_core::keys::{is_replay_guard_key, STORED_PREFIXES};
use primitives::{address, keccak256, Address, Bytes, FixedBytes, B256, U256};

use crate::host::InMemoryHost;
use crate::interface::IPerpDex::{self, *};
use crate::types::{
    AccountUpdateReason, AttachedTpsl, MarginTiers, Market, OrderStatus, OrderType,
};
use crate::{run_perp_dex_call, storage};

// ═════════════════════════════════════════════════════════════════════════════════════════════
// Constants
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// The owner of the order under test.
const ALICE: Address = address!("1111111111111111111111111111111111111111");
const BOB: Address = address!("2222222222222222222222222222222222222222");
const CAROL: Address = address!("3333333333333333333333333333333333333333");
/// The other side of every trade that sets a scene; also the relayer of the signed calls.
const HOUSE: Address = address!("4444444444444444444444444444444444444444");
const ADMIN: Address = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");

const M: u64 = 1;
const M2: u64 = 2;
/// $100.00 at `price_decimals` 2. The default 10 % band is 9_000 ..= 11_000.
const MARK: u64 = 10_000;
const TICK: u64 = 10;
const MAX_PRICE: u64 = 1_000_000;
const MAX_QTY: u64 = 1_000_000;
/// One contract at price `p` is worth `p · UNIT` quote units (base decimals 0, quote decimals 6).
const UNIT: i64 = 10_000;
/// $1e9.
const WALLET: i64 = 1_000_000_000_000_000;
const GAS: u64 = 30_000_000;
const INTERVAL: u64 = 15;
const T0: u64 = 1_500;
const CHAIN: u64 = 7;

const BUY: u8 = 0;
const SELL: u8 = 1;
const LIMIT: u8 = 0;
const GTC: u8 = 0;
const IOC: u8 = 1;
const PO: u8 = 3;
/// `flags`.
const RO: u8 = 0b0001;
const EXPIRE_MAKER: u8 = 0b0000;
const EXPIRE_TAKER: u8 = 0b0100;
const EXPIRE_BOTH: u8 = 0b1000;
/// `tpslMode`.
const KEEP: u8 = 0;
const SET_TP: u8 = 1;
const SET_SL: u8 = 2;
const SET: u8 = 3;
/// `AlgoOrderType`.
const STOP_MARKET: u8 = 1;
const TAKE_PROFIT_MARKET: u8 = 3;
/// `OrderTpslResolved.outcome`.
const ARMED: u8 = 0;
const NOT_FILLED: u8 = 1;
const NOTHING_OPEN: u8 = 2;
const CLEARED: u8 = 3;
const REMOVED: u8 = 4;
/// `CancelReason`.
const R_USER: u8 = 0;
const R_BAND: u8 = 4;
const R_OVERTAKEN: u8 = 7;
const R_STP: u8 = 9;
const R_MARKET: u8 = 13;

const E_CALLDATA: &str = "modifyOrder: invalid calldata";
const E_CALLDATA_SIGNED: &str = "modifyOrderSigned: invalid calldata";
const E_ZERO: &str = "modifyOrder: totalQuantity must be > 0";
const E_MODE: &str = "modifyOrder: invalid tpslMode";
const E_BIT: &str = "modifyOrder: a trigger price needs its tpslMode bit";
const E_NOT_FOUND: &str = "modifyOrder: order not found";
const E_NOT_OWNER: &str = "modifyOrder: not owner";
const E_NOT_MODIFIABLE: &str = "modifyOrder: order not modifiable";
const E_UNKNOWN_MARKET: &str = "modifyOrder: unknown market";
const E_KEY_SCOPE: &str = "modifyOrder: api key not permitted for this market";
const E_NOTHING: &str = "modifyOrder: nothing to change";
const E_HALTED: &str = "modifyOrder: market halted";
const E_RO_CAPACITY: &str = "modifyOrder: reduce-only capacity is smaller than the order";
const E_OWN: &str = "modifyOrder: the order would meet your own order";
const E_DUP: &str = "modifyOrderSigned: duplicate signature (already submitted)";

const P_HALTED: &str = "placeOrder: market halted";
const P_REDUCE_ONLY: &str =
    "placeOrder: market is reduce-only; only reduce-only orders are accepted";
const P_STALE: &str = "placeOrder: market price is stale; only reduce-only orders are accepted";
const P_CROSS_STALE: &str =
    "placeOrder: a cross market's price is stale; only reduce-only orders are accepted";
const P_2023: &str = "placeOrder: -2023 User in liquidation mode now. Only reduce-only and \
                      closePosition orders are accepted";
const P_MARGIN: &str = "placeOrder: insufficient perp wallet for margin";
const P_CROSS_MARGIN: &str =
    "placeOrder: -2019 Margin is insufficient. The available balance does not cover the order";
const P_CROSS_MAINTENANCE: &str = "placeOrder: -2019 Margin is insufficient. The open would leave \
                                   the cross margin balance below the cross maintenance margin";
const P_SILO: &str = "placeOrder: -2019 Margin is insufficient. An ISOLATED position is funded from \
                      the wallet balance, never from cross unrealized profit";
const P_POST_ONLY: &str = "placeOrder: PostOnly order would match";
const P_BAND: &str = "placeOrder: a new best quote must be inside the price band";
const P_TOUCH: &str =
    "placeOrder: order would match more than 64 resting orders; split it into smaller orders";
const P_OPEN_CAP: &str = "placeOrder: max open orders reached";

const T_RO: &str = "placeOrderWithTpsl: a reduce-only order cannot carry TP/SL";
const T_TP_TICK: &str = "placeOrderWithTpsl: tpTriggerPrice must be a multiple of tickSize";
const T_TP_MAX: &str = "placeOrderWithTpsl: tpTriggerPrice exceeds maxPrice";
const T_SL_TICK: &str = "placeOrderWithTpsl: slTriggerPrice must be a multiple of tickSize";
const T_SL_MAX: &str = "placeOrderWithTpsl: slTriggerPrice exceeds maxPrice";
const T_ALGO_CAP: &str = "placeOrderWithTpsl: too many open conditional orders in this market";

// ═════════════════════════════════════════════════════════════════════════════════════════════
// Ids and directions
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// An order or conditional id; `Debug` shows the first four bytes.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Id([u8; 32]);

const NO_ID: Id = Id([0; 32]);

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

/// The ids of the legs of `id`: `h = keccak256(id ‖ 0x01)`, the take-profit's with the top bit of
/// byte 0 cleared, the stop-loss's with it set.
fn leg_ids(id: Id) -> (Id, Id) {
    let mut pre = id.0.to_vec();
    pre.push(0x01);
    let h = keccak256(&pre).0;
    let (mut tp, mut sl) = (h, h);
    tp[0] &= 0x7f;
    sl[0] |= 0x80;
    (Id(tp), Id(sl))
}

/// The side of the order under test; everything else is mirrored from it.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Dir(u8);

const DIRS: [Dir; 2] = [Dir(BUY), Dir(SELL)];

impl Dir {
    fn open(self) -> u8 {
        self.0
    }
    fn close(self) -> u8 {
        1 - self.0
    }
    fn sign(self) -> i64 {
        1 - 2 * i64::from(self.0)
    }
    /// The price `k` away from the mark, up for a BUY and down for a SELL: a larger `k` is a better
    /// price for whoever trades against the order.
    fn p(self, k: i64) -> u64 {
        (MARK as i64 + self.sign() * k) as u64
    }
    /// `above` for a BUY, `below` for a SELL: where its take-profit has to be.
    fn up(self) -> &'static str {
        if self.0 == BUY {
            "above"
        } else {
            "below"
        }
    }
    fn down(self) -> &'static str {
        Dir(1 - self.0).up()
    }
    fn e_tp_price(self) -> String {
        format!("placeOrderWithTpsl: take-profit trigger must be {} the order price", self.up())
    }
    fn e_tp_mark(self) -> String {
        format!("placeOrderWithTpsl: take-profit trigger must be {} the mark price", self.up())
    }
    fn e_sl_price(self) -> String {
        format!("placeOrderWithTpsl: stop-loss trigger must be {} the order price", self.down())
    }
    fn e_sl_mark(self) -> String {
        format!("placeOrderWithTpsl: stop-loss trigger must be {} the mark price", self.down())
    }
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// Calldata
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// The arguments of a `modifyOrder`.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Args {
    id: Id,
    price: u64,
    total: u64,
    mode: u8,
    tp: u64,
    sl: u64,
}

impl Args {
    fn call(self) -> Vec<u8> {
        modifyOrderCall {
            orderId: self.id.into(),
            price: self.price,
            totalQuantity: self.total,
            tpslMode: self.mode,
            tpTriggerPrice: self.tp,
            slTriggerPrice: self.sl,
        }
        .abi_encode()
    }

    /// The 134-byte message of `modifyOrderSigned`, from the ABI text.
    fn message(self, chain: u64, account: Address, ts: u64, recv: u64, key_id: u8) -> Vec<u8> {
        let mut m = b"perpdex_v1_single_modify".to_vec();
        assert_eq!(m.len(), 24);
        m.extend_from_slice(&chain.to_be_bytes());
        m.extend_from_slice(account.as_slice());
        m.extend_from_slice(&self.id.0);
        m.extend_from_slice(&self.price.to_be_bytes());
        m.extend_from_slice(&self.total.to_be_bytes());
        m.push(self.mode);
        m.extend_from_slice(&self.tp.to_be_bytes());
        m.extend_from_slice(&self.sl.to_be_bytes());
        m.extend_from_slice(&ts.to_be_bytes());
        m.extend_from_slice(&recv.to_be_bytes());
        m.push(key_id);
        assert_eq!(m.len(), 134);
        m
    }

    fn signed_with(self, account: Address, ts: u64, recv: u64, key_id: u8, sig: [u8; 64]) -> Vec<u8> {
        modifyOrderSignedCall {
            account,
            orderId: self.id.into(),
            price: self.price,
            totalQuantity: self.total,
            tpslMode: self.mode,
            tpTriggerPrice: self.tp,
            slTriggerPrice: self.sl,
            timestamp: ts,
            recvWindow: recv,
            keyId: key_id,
            signature: Bytes::copy_from_slice(&sig),
        }
        .abi_encode()
    }

    /// Signed by `key(account)` in slot 1 at the block's time. `salt` goes into `recvWindow` (a value
    /// above 60 acts as 60), so equal payloads can be sent twice in a second.
    fn signed(self, account: Address, now: u64, salt: u64) -> Vec<u8> {
        let recv = 60 + salt;
        let sig = key(account).sign(&self.message(CHAIN, account, now, recv, 1)).to_bytes();
        self.signed_with(account, now, recv, 1, sig)
    }
}

/// The ed25519 key every user holds in slot 1.
fn key(user: Address) -> SigningKey {
    SigningKey::from_bytes(&keccak256(user.as_slice()).0)
}

fn place_in(market: u64, side: u8, price: u64, qty: u64, tif: u8, flags: u8) -> Vec<u8> {
    placeOrderCall {
        marketId: market,
        side,
        price,
        quantity: qty,
        orderType: LIMIT,
        tif,
        clientOrderId: FixedBytes([0xc1; 16]),
        flags,
    }
    .abi_encode()
}

fn place(side: u8, price: u64, qty: u64, tif: u8, flags: u8) -> Vec<u8> {
    place_in(M, side, price, qty, tif, flags)
}

#[allow(clippy::too_many_arguments)]
fn entry_in(m: u64, side: u8, price: u64, qty: u64, tif: u8, flags: u8, tp: u64, sl: u64) -> Vec<u8> {
    placeOrderWithTpslCall {
        marketId: m,
        side,
        price,
        quantity: qty,
        orderType: LIMIT,
        tif,
        clientOrderId: FixedBytes([0xc1; 16]),
        flags,
        tpTriggerPrice: tp,
        slTriggerPrice: sl,
    }
    .abi_encode()
}

fn algo_in(m: u64, kind: u8, side: u8, trigger: u64, qty: u64, flags: u8) -> Vec<u8> {
    placeAlgoOrderCall {
        algoType: 0,
        marketId: m,
        side,
        orderType: kind,
        triggerPrice: trigger,
        price: 0,
        quantity: qty,
        tif: 0,
        workingType: 0,
        clientAlgoId: FixedBytes::default(),
        flags,
    }
    .abi_encode()
}

fn stop(side: u8, trigger: u64, qty: u64) -> Vec<u8> {
    algo_in(M, STOP_MARKET, side, trigger, qty, RO)
}

fn cancel(id: Id) -> Vec<u8> {
    cancelOrderCall { orderId: id.into(), marketId: 0 }.abi_encode()
}

fn cancel_all(m: u64) -> Vec<u8> {
    cancelAllOrdersCall { marketId: m }.abi_encode()
}

fn status_call(status: u8) -> Vec<u8> {
    setMarketStatusCall { marketId: M, status }.abi_encode()
}

fn wrapped(sub: Address, data: Vec<u8>) -> Vec<u8> {
    asSubAccountCall { subAccount: sub, data: data.into() }.abi_encode()
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// Events
// ═════════════════════════════════════════════════════════════════════════════════════════════

#[derive(Clone, Copy, Debug, PartialEq)]
#[allow(clippy::large_enum_variant)]
enum Ev {
    Placed { user: Address, m: u64, id: Id, side: u8, price: u64, qty: u64, kind: u8, tif: u8, flags: u8 },
    Modified { user: Address, m: u64, id: Id, price: u64, qty: u64, filled: u64 },
    Attached { user: Address, m: u64, id: Id, tp: u64, sl: u64, tp_id: Id, sl_id: Id },
    Resolved { user: Address, m: u64, id: Id, qty: u64, outcome: u8 },
    Rested { user: Address, m: u64, id: Id, side: u8, price: u64, qty: u64, tif: u8, client: [u8; 16], assuming: u64, flags: u8 },
    Cancelled { user: Address, m: u64, id: Id, reason: u8 },
    Expired { user: Address, m: u64, id: Id, filled: u64, expired: u64, reason: u8 },
    Trade { m: u64, taker: Address, maker: Address, taker_id: Id, maker_id: Id, price: u64, qty: u64, side: u8, taker_fee: u64, maker_fee: i64 },
    Position { user: Address, m: u64, amount: i64, closed: u64 },
    Balance(Address),
    AlgoPlaced { user: Address, m: u64, id: Id, side: u8, kind: u8, trigger: u64, qty: u64, flags: u8 },
    Triggered { user: Address, m: u64, id: Id },
    AlgoCancelled { user: Address, m: u64, id: Id, reason: u8 },
    Reduced { user: Address, m: u64, id: Id, qty: u64 },
    Liquidated(Address),
    Adl(Address, Address),
    Funding(Address),
    Other(B256),
}

fn decode(log: &primitives::Log) -> Ev {
    let (t, d) = (log.data.topics(), &log.data.data);
    let h = t[0];
    macro_rules! decode {
        ($($event:ident as $e:ident => $out:expr,)*) => {
            $(if h == $event::SIGNATURE_HASH {
                let $e = $event::decode_raw_log(t, d).unwrap();
                return $out;
            })*
        };
    }
    decode!(
        OrderPlaced as e => Ev::Placed {
            user: e.user, m: e.marketId, id: Id(e.orderId.0), side: e.side, price: e.price,
            qty: e.quantity, kind: e.orderType, tif: e.tif, flags: e.flags,
        },
        OrderModified as e => Ev::Modified {
            user: e.user, m: e.marketId, id: Id(e.orderId.0), price: e.price, qty: e.quantity,
            filled: e.filledQuantity,
        },
        OrderTpslAttached as e => Ev::Attached {
            user: e.user, m: e.marketId, id: Id(e.orderId.0), tp: e.tpTriggerPrice,
            sl: e.slTriggerPrice, tp_id: Id(e.tpAlgoId.0), sl_id: Id(e.slAlgoId.0),
        },
        OrderTpslResolved as e => Ev::Resolved {
            user: e.user, m: e.marketId, id: Id(e.orderId.0), qty: e.quantity, outcome: e.outcome,
        },
        OrderRested as e => Ev::Rested {
            user: e.user, m: e.marketId, id: Id(e.orderId.0), side: e.side, price: e.price,
            qty: e.quantity, tif: e.tif, client: e.clientOrderId.0, assuming: e.assumingPrice,
            flags: e.flags,
        },
        OrderCancelled as e => Ev::Cancelled {
            user: e.user, m: e.marketId, id: Id(e.orderId.0), reason: e.reason,
        },
        OrderExpired as e => Ev::Expired {
            user: e.user, m: e.marketId, id: Id(e.orderId.0), filled: e.filledQuantity,
            expired: e.expiredQuantity, reason: e.reason,
        },
        Trade as e => Ev::Trade {
            m: e.marketId, taker: e.taker, maker: e.maker, taker_id: Id(e.takerOrderId.0),
            maker_id: Id(e.makerOrderId.0), price: e.price, qty: e.quantity, side: e.takerSide,
            taker_fee: e.takerFee, maker_fee: e.makerFee,
        },
        PositionChanged as e => Ev::Position {
            user: e.user, m: e.marketId, amount: e.amount, closed: e.closedQuantity,
        },
        AccountBalanceChanged as e => Ev::Balance(e.user),
        AlgoOrderPlaced as e => Ev::AlgoPlaced {
            user: e.user, m: e.marketId, id: Id(e.algoId.0), side: e.side, kind: e.orderType,
            trigger: e.triggerPrice, qty: e.quantity, flags: e.flags,
        },
        AlgoOrderTriggered as e => Ev::Triggered {
            user: e.user, m: e.marketId, id: Id(e.algoId.0),
        },
        AlgoOrderCancelled as e => Ev::AlgoCancelled {
            user: e.user, m: e.marketId, id: Id(e.algoId.0), reason: e.reason,
        },
        AlgoOrderReduced as e => Ev::Reduced {
            user: e.user, m: e.marketId, id: Id(e.algoId.0), qty: e.quantity,
        },
        Liquidation as e => Ev::Liquidated(e.user),
        Adl as e => Ev::Adl(e.liquidatedUser, e.adlUser),
        FundingSettled as e => Ev::Funding(e.user),
    );
    Ev::Other(h)
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// The mirror: what the events alone say
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// One open order as a consumer of the events knows it.
#[derive(Clone, Debug, PartialEq)]
struct Open {
    user: Address,
    m: u64,
    side: u8,
    price: u64,
    /// The total of the latest `OrderPlaced` / `OrderModified`.
    total: u64,
    filled: u64,
    tif: u8,
    flags: u8,
    tp: u64,
    sl: u64,
    /// What it opened while it carried TP/SL, in the position life `life`.
    opened: u64,
    life: u64,
    resting: bool,
}

impl Open {
    fn left(&self) -> u64 {
        self.total - self.filled
    }
    fn ro(&self) -> bool {
        self.flags & RO != 0
    }
    fn has_tpsl(&self) -> bool {
        self.tp != 0 || self.sl != 0
    }
    fn legs(&self) -> u8 {
        u8::from(self.tp != 0) | u8::from(self.sl != 0) << 1
    }
    fn dir(&self) -> Dir {
        Dir(self.side)
    }
}

/// The rows of one match, between its first `Trade` and whatever ends it.
#[derive(Clone, Debug)]
struct Matching {
    m: u64,
    taker: Address,
    taker_id: Id,
    /// Per user: the amount before the match, and after its fills so far.
    amount: BTreeMap<Address, (i64, i64)>,
    /// Per resting order it filled: what those fills opened.
    opened: BTreeMap<Id, u64>,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Mirror {
    orders: BTreeMap<Id, Open>,
    /// `(market, side, price)` → the live orders resting there, oldest arrival first.
    levels: BTreeMap<(u64, u8, u64), Vec<Id>>,
    algos: BTreeMap<Id, (Address, u64)>,
    amount: BTreeMap<(Address, u64), i64>,
    life: BTreeMap<(Address, u64), u64>,
    /// Every order id ever placed.
    seen: BTreeSet<Id>,
    /// Orders with TP/SL that ended, until their `OrderTpslResolved`.
    full: BTreeMap<Id, Open>,
    /// Conditionals that fired in this call: spent, or re-armed without an event of their own.
    fired: BTreeSet<Id>,
}

fn life_ended(old: i64, new: i64) -> bool {
    old != 0 && (new == 0 || (old > 0) != (new > 0))
}

/// What the end of an order makes of its TP/SL: `min(opened, position)` when the position is on the
/// order's side and still in the life it opened into.
fn legs_for(o: &Open, amount: i64, life: u64) -> u64 {
    let on_side = amount.signum() == Dir(o.side).sign();
    if on_side && o.life == life {
        o.opened.min(amount.unsigned_abs())
    } else {
        0
    }
}

impl Mirror {
    fn amount(&self, u: Address, m: u64) -> i64 {
        self.amount.get(&(u, m)).copied().unwrap_or(0)
    }

    fn life(&self, u: Address, m: u64) -> u64 {
        self.life.get(&(u, m)).copied().unwrap_or(0)
    }

    fn set_amount(&mut self, u: Address, m: u64, new: i64) {
        let old = self.amount.insert((u, m), new).unwrap_or(0);
        if life_ended(old, new) {
            *self.life.entry((u, m)).or_default() += 1;
        }
    }

    fn unqueue(&mut self, id: Id, o: &Open) {
        assert!(o.resting, "{id:?} left a book it was not in");
        let key = (o.m, o.side, o.price);
        let q = self.levels.get_mut(&key).expect("its level");
        let at = q.iter().position(|&x| x == id).expect("its place");
        q.remove(at);
        if q.is_empty() {
            self.levels.remove(&key);
        }
    }

    /// The match is over: positions, lives and what the orders it filled opened.
    fn settle(&mut self, cur: &mut Option<Matching>) {
        let Some(c) = cur.take() else { return };
        for (&u, &(_, new)) in &c.amount {
            self.set_amount(u, c.m, new);
        }
        let mut opened = c.opened;
        // The taker counts once, from the amount before the match to the amount after it.
        let (old, new) = c.amount[&c.taker];
        let same = old != 0 && !life_ended(old, new);
        let grown =
            if same { new.abs().saturating_sub(old.abs()).max(0) } else { new.abs() } as u64;
        *opened.entry(c.taker_id).or_default() += grown;
        for (id, qty) in opened {
            let Some(o) = self.orders.get(&id).or(self.full.get(&id)) else { continue };
            if !o.has_tpsl() || qty == 0 {
                continue;
            }
            let life = self.life(o.user, o.m);
            let o = match self.orders.get_mut(&id) {
                Some(o) => o,
                None => self.full.get_mut(&id).unwrap(),
            };
            if o.life != life {
                o.life = life;
                o.opened = 0;
            }
            o.opened += qty;
        }
    }

    /// Follows one call. `mark` is the one in force; `system` calls (an oracle push, a drain) may
    /// also liquidate, which the mirror follows without judging the legs.
    fn follow(&mut self, evs: &[Ev], marks: &BTreeMap<u64, u64>) {
        let liquidates = evs.iter().any(|e| matches!(e, Ev::Liquidated(_) | Ev::Adl(..)));
        let mut cur: Option<Matching> = None;
        for (i, e) in evs.iter().enumerate() {
            match *e {
                Ev::Trade { .. } | Ev::Position { .. } | Ev::Balance(_) | Ev::Cancelled { .. } => {}
                Ev::AlgoCancelled { .. } | Ev::Funding(_) | Ev::Other(_) => {}
                _ => self.settle(&mut cur),
            }
            let prev = i.checked_sub(1).map(|j| evs[j]);
            match *e {
                Ev::Placed { user, m, id, side, price, qty, kind, tif, flags } => {
                    assert!(self.seen.insert(id), "a second OrderPlaced for {id:?}: {evs:#?}");
                    let o = Open {
                        user, m, side, price: if kind == LIMIT { price } else { 0 }, total: qty,
                        filled: 0, tif, flags, tp: 0, sl: 0, opened: 0, life: 0, resting: false,
                    };
                    self.orders.insert(id, o);
                }
                Ev::Modified { user, m, id, price, qty, filled } => {
                    let o = self.orders.get(&id).cloned().expect("OrderModified of a live order");
                    assert_eq!((o.user, o.m), (user, m));
                    assert_eq!(o.filled, filled, "OrderModified.filledQuantity");
                    assert!(qty > filled, "OrderModified to a total that ends the order");
                    // A reduce-only order cut back to its own total moves without a change.
                    let changed = (o.price, o.total) != (price, qty);
                    assert!(changed || o.ro(), "OrderModified without a change: {evs:#?}");
                    self.unqueue(id, &o);
                    let o = self.orders.get_mut(&id).unwrap();
                    (o.price, o.total, o.resting) = (price, qty, false);
                }
                Ev::Attached { user, m, id, tp, sl, tp_id, sl_id } => {
                    assert!(tp != 0 || sl != 0, "OrderTpslAttached without a trigger");
                    let (t, s) = leg_ids(id);
                    let want = (
                        if tp != 0 { t } else { NO_ID },
                        if sl != 0 { s } else { NO_ID },
                    );
                    assert_eq!((tp_id, sl_id), want, "leg ids");
                    let o = self.orders.get_mut(&id).expect("OrderTpslAttached of a live order");
                    assert_eq!((o.user, o.m), (user, m));
                    assert!((o.tp, o.sl) != (tp, sl), "OrderTpslAttached without a change");
                    match prev {
                        // A new order's, or a moved one's: directly after it.
                        Some(Ev::Placed { id: p, .. } | Ev::Modified { id: p, .. }) => {
                            assert_eq!(p, id)
                        }
                        // In place, or on an order that ends: the call's first row.
                        None => assert!(o.resting),
                        _ => panic!("OrderTpslAttached at {i} of {evs:#?}"),
                    }
                    if !o.has_tpsl() {
                        o.opened = 0; // counts from now on
                    }
                    (o.tp, o.sl) = (tp, sl);
                }
                Ev::Resolved { user, m, id, qty, outcome: REMOVED } => {
                    let o = self.orders.get_mut(&id).expect("Removed on a live order");
                    assert_eq!((o.user, o.m, qty), (user, m, 0));
                    assert!(o.has_tpsl(), "Removed on an order without TP/SL");
                    match prev {
                        Some(Ev::Modified { id: p, .. }) => assert_eq!(p, id),
                        None => {}
                        _ => panic!("Removed at {i} of {evs:#?}"),
                    }
                    (o.tp, o.sl, o.opened) = (0, 0, 0);
                }
                Ev::Resolved { user, m, id, qty, outcome } => {
                    assert!(!self.orders.contains_key(&id), "{id:?} resolved while it is open");
                    let o = self.full.remove(&id).expect("resolved once, after its end");
                    assert_eq!((o.user, o.m), (user, m));
                    assert!(o.has_tpsl(), "resolved without a pending OrderTpslAttached");
                    if !liquidates && outcome != CLEARED {
                        let legs = legs_for(&o, self.amount(user, m), self.life(user, m));
                        let want = match (o.filled, legs) {
                            (0, _) => (0, NOT_FILLED),
                            (_, 0) => (0, NOTHING_OPEN),
                            (_, q) => (q, ARMED),
                        };
                        assert_eq!((qty, outcome), want, "{o:?}: {evs:#?}");
                    }
                    assert_eq!(qty > 0, outcome == ARMED);
                    let (t, s) = leg_ids(id);
                    let mut rows = Vec::new();
                    if outcome == ARMED {
                        for (trigger, leg, kind) in
                            [(o.tp, t, TAKE_PROFIT_MARKET), (o.sl, s, STOP_MARKET)]
                        {
                            if trigger != 0 {
                                rows.push(Ev::AlgoPlaced {
                                    user, m, id: leg, side: 1 - o.side, kind, trigger, qty,
                                    flags: RO | o.flags & 0b1100,
                                });
                            }
                        }
                    }
                    assert_eq!(evs[i + 1..].iter().take(rows.len()).copied().collect::<Vec<_>>(), rows);
                }
                Ev::Rested { user, m, id, side, price, qty, tif, flags, .. } => {
                    let o = self.orders.get_mut(&id).expect("OrderRested of a live order");
                    assert!(!o.resting, "{id:?} rests twice: {evs:#?}");
                    assert_eq!(
                        (o.user, o.m, o.side, o.price, o.left(), o.tif, o.flags),
                        (user, m, side, price, qty, tif, flags),
                        "OrderRested: {evs:#?}"
                    );
                    assert!(qty > 0);
                    o.resting = true;
                    self.levels.entry((m, side, price)).or_default().push(id);
                }
                Ev::Cancelled { user, m, id, .. } => {
                    let o = self.orders.remove(&id).expect("OrderCancelled of a live order");
                    assert_eq!((o.user, o.m), (user, m));
                    self.unqueue(id, &o);
                    if o.has_tpsl() {
                        self.full.insert(id, o);
                    }
                }
                Ev::Expired { user, m, id, filled, expired, .. } => {
                    let o = self.orders.remove(&id).expect("OrderExpired of a live order");
                    assert_eq!((o.user, o.m, o.filled, o.left()), (user, m, filled, expired));
                    assert!(!o.resting, "a resting order is cancelled, not expired");
                    if o.has_tpsl() {
                        self.full.insert(id, o);
                    }
                }
                Ev::Trade { m, taker, maker, taker_id, maker_id, price, qty, side, .. } => {
                    if cur.as_ref().is_some_and(|c| c.taker_id != taker_id || c.m != m) {
                        self.settle(&mut cur);
                    }
                    let (a, b) = (self.amount(taker, m), self.amount(maker, m));
                    let c = cur.get_or_insert_with(|| Matching {
                        m, taker, taker_id, amount: BTreeMap::new(), opened: BTreeMap::new(),
                    });
                    c.amount.entry(taker).or_insert((a, a));
                    c.amount.entry(maker).or_insert((b, b));
                    let sign = Dir(side).sign();
                    let q = qty as i64;
                    c.amount.get_mut(&taker).unwrap().1 += sign * q;
                    let held = &mut c.amount.get_mut(&maker).unwrap().1;
                    let closed = (sign * *held).clamp(0, q);
                    *held -= sign * q;
                    *c.opened.entry(maker_id).or_default() += (q - closed) as u64;

                    // The resting order: first of its level, and no better level in the band.
                    let o = self.orders.get_mut(&maker_id).expect("a fill of a live order");
                    assert!(o.resting, "a fill of an order that is not in the book");
                    assert_eq!((o.user, o.m, o.side, o.price), (maker, m, 1 - side, price));
                    assert!(qty > 0 && qty <= o.left(), "{maker_id:?} filled past its total");
                    o.filled += qty;
                    let o = o.clone();
                    let queue = &self.levels[&(m, 1 - side, price)];
                    assert_eq!(queue[0], maker_id, "time priority at {price}: {queue:?} {evs:#?}");
                    let band = marks[&m] / 10;
                    for (&(lm, ls, lp), _) in &self.levels {
                        let better = if side == BUY { lp < price } else { lp > price };
                        if (lm, ls) == (m, 1 - side) && better {
                            let off = if side == BUY {
                                lp < marks[&m] - band
                            } else {
                                lp > marks[&m] + band
                            };
                            assert!(off, "traded at {price} past {lp}");
                        }
                    }
                    if o.left() == 0 {
                        self.unqueue(maker_id, &o);
                        self.orders.remove(&maker_id);
                        if o.has_tpsl() {
                            self.full.insert(maker_id, o);
                        }
                    }
                    // The taker, unless it is a liquidation's.
                    if let Some(o) = self.orders.get_mut(&taker_id) {
                        assert!(!o.resting, "the taker rests: {evs:#?}");
                        assert_eq!((o.user, o.side), (taker, side));
                        assert!(qty <= o.left(), "{taker_id:?} filled past its total");
                        if o.price != 0 {
                            let ok = if side == BUY { price <= o.price } else { price >= o.price };
                            assert!(ok, "filled at {price}, worse than its limit {}", o.price);
                        }
                        o.filled += qty;
                        if o.left() == 0 {
                            let o = self.orders.remove(&taker_id).unwrap();
                            if o.has_tpsl() {
                                self.full.insert(taker_id, o);
                            }
                        }
                    }
                }
                // The position row of a funding payment, which is not the match's.
                Ev::Position { user, .. }
                    if evs[..i].iter().rev().find(|e| !matches!(e, Ev::Balance(_) | Ev::Other(_)))
                        == Some(&Ev::Funding(user)) => {}
                Ev::Position { user, m, amount, .. } => match &cur {
                    Some(c) if c.amount.contains_key(&user) => {
                        assert_eq!(c.amount[&user].1, amount, "PositionChanged of {user}");
                    }
                    _ => {
                        self.settle(&mut cur);
                        self.set_amount(user, m, amount);
                    }
                },
                Ev::AlgoPlaced { user, m, id, .. } => {
                    assert!(self.algos.insert(id, (user, m)).is_none(), "{id:?} placed twice");
                }
                Ev::Triggered { id, .. } => {
                    assert!(self.algos.contains_key(&id));
                    self.fired.insert(id);
                }
                Ev::AlgoCancelled { id, .. } => {
                    assert!(self.algos.remove(&id).is_some(), "{id:?} is not live");
                }
                Ev::Reduced { id, .. } => assert!(self.algos.contains_key(&id)),
                Ev::Balance(_) | Ev::Liquidated(_) | Ev::Adl(..) | Ev::Funding(_) | Ev::Other(_) => {}
            }
        }
        self.settle(&mut cur);
        if liquidates {
            // The closing order of a liquidation has no terminal event; it never rests.
            self.orders.retain(|_, o| o.resting || o.tif != IOC);
        }
        assert!(self.full.is_empty(), "never resolved: {:?} in {evs:#?}", self.full);
        for (id, o) in &self.orders {
            assert!(o.resting, "{id:?} is neither resting nor ended: {evs:#?}");
        }
    }

    /// `u`'s open orders on one side as `getOpenOrders` lists them.
    fn list(&self, u: Address, m: u64, side: u8) -> Vec<(Id, &Open)> {
        let mut v = Vec::new();
        for ((lm, ls, _), q) in &self.levels {
            if (*lm, *ls) == (m, side) {
                let mine = q.iter().map(|&id| (id, &self.orders[&id])).filter(|(_, o)| o.user == u);
                if side == BUY {
                    // Best price first: the levels come in ascending order, each oldest first.
                    let mut level: Vec<_> = mine.collect();
                    level.append(&mut v);
                    v = level;
                } else {
                    v.extend(mine);
                }
            }
        }
        v
    }
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// The world
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// One successful call.
#[derive(Clone, Debug)]
struct Call {
    ret: Bytes,
    gas: u64,
    evs: Vec<Ev>,
    logs: Vec<primitives::Log>,
}

impl Call {
    fn id(&self) -> Id {
        Id(self.ret[..32].try_into().unwrap())
    }
    /// The events this file judges row by row: without the account snapshots.
    fn flow(&self) -> Vec<Ev> {
        self.evs.iter().copied().filter(|e| !matches!(e, Ev::Balance(_) | Ev::Funding(_) | Ev::Other(_))).collect()
    }
    fn filled(&self, taker: Id) -> u64 {
        self.trades().iter().filter(|t| t.0 == taker).map(|t| t.3).sum()
    }
    /// `(taker order, maker order, price, quantity)`.
    fn trades(&self) -> Vec<(Id, Id, u64, u64)> {
        let row = |e: &Ev| match *e {
            Ev::Trade { taker_id, maker_id, price, qty, .. } => {
                Some((taker_id, maker_id, price, qty))
            }
            _ => None,
        };
        self.evs.iter().filter_map(row).collect()
    }
    fn cancels(&self) -> Vec<(Id, u8)> {
        let row = |e: &Ev| match *e {
            Ev::Cancelled { id, reason, .. } => Some((id, reason)),
            _ => None,
        };
        self.evs.iter().filter_map(row).collect()
    }
    fn resolutions(&self) -> Vec<(Id, u64, u8)> {
        let row = |e: &Ev| match *e {
            Ev::Resolved { id, qty, outcome, .. } => Some((id, qty, outcome)),
            _ => None,
        };
        self.evs.iter().filter_map(row).collect()
    }
    fn triggered(&self) -> usize {
        self.evs.iter().filter(|e| matches!(e, Ev::Triggered { .. })).count()
    }
}

type Store = BTreeMap<B256, Vec<u8>>;

/// Every stored byte but the replay guard's, as the next block will read it.
fn dump(h: &InMemoryHost) -> Store {
    let mut c = h.clone();
    c.end_block();
    c.committed
        .into_iter()
        .filter(|(k, _)| !is_replay_guard_key(k))
        .map(|(k, (b, _))| (k, b))
        .collect()
}

/// What the block would commit now, the replay guard's keys left out.
fn delta(h: &InMemoryHost) -> Store {
    let d = h.clone().end_block();
    d.into_iter().filter(|(k, _)| !is_replay_guard_key(k)).map(|(k, e)| (k, e.bytes)).collect()
}

fn reason(bytes: &[u8]) -> String {
    alloy_sol_types::Revert::abi_decode(bytes).unwrap().reason
}

#[derive(Clone)]
struct World {
    h: InMemoryHost,
    users: Vec<Address>,
    /// Sub-account → master: their calls are wrapped in `asSubAccount`.
    masters: BTreeMap<Address, Address>,
    markets: Vec<u64>,
    m: Mirror,
    /// Every price an order ever rested at, per market and side.
    prices: BTreeSet<(u64, u8, u64)>,
    salt: u64,
    /// Funding is on: what is owed but not settled yet is in no balance.
    funding: bool,
}

impl World {
    /// Two markets at a $100 mark: tick 10, step 1, no fees, no funding, the default band and tier.
    /// ALICE, BOB, CAROL and HOUSE hold $1e9 each, isolated at 1x, with an API key in slot 1.
    fn new() -> World {
        crate::margin::margin_type::test_gate::isolated_by_default();
        World::with(|_| {})
    }

    fn with(edit: impl Fn(&mut Market)) -> World {
        let mut h = InMemoryHost::new(T0).with_chain_id(CHAIN);
        storage::save_admin(&mut h, ADMIN).unwrap();
        storage::save_oracle(&mut h, ADMIN).unwrap();
        for m in [M, M2] {
            let mut market = Market {
                market_id: m,
                base_decimals: 0,
                price_decimals: 2,
                tick_size: TICK,
                step_size: 1,
                min_quantity: 1,
                max_quantity: MAX_QTY,
                max_price: MAX_PRICE,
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
        let mut w = World {
            h,
            users: vec![ADMIN],
            masters: BTreeMap::new(),
            markets: vec![M, M2],
            m: Mirror::default(),
            prices: BTreeSet::new(),
            salt: 0,
            funding: false,
        };
        for u in [ALICE, BOB, CAROL, HOUSE] {
            w.enroll(u);
        }
        w
    }

    fn enroll(&mut self, u: Address) {
        self.users.push(u);
        self.set_wallet(u, WALLET);
        let register = registerApiKeyCall {
            keyId: 1,
            pubkey: key(u).verifying_key().to_bytes().into(),
            expiry: 0,
        };
        self.ok(u, &register.abi_encode());
    }

    fn sub_of(&mut self, master: Address, name: &str) -> Address {
        let c = self.ok(master, &createSubAccountCall { name: name.into() }.abi_encode());
        let sub = createSubAccountCall::abi_decode_returns(&c.ret).unwrap();
        self.masters.insert(sub, master);
        self.users.push(sub);
        self.set_wallet(sub, WALLET);
        sub
    }

    fn set_wallet(&mut self, u: Address, perp: i64) {
        let mut a = storage::load_account(&mut self.h, u).unwrap();
        a.perp_wallet_balance = i128::from(perp);
        storage::save_account(&mut self.h, u, a, AccountUpdateReason::Adjustment).unwrap();
        self.h.logs.clear();
        self.h.commit_tx();
    }

    fn edit_market(&mut self, m: u64, edit: impl FnOnce(&mut Market)) {
        let mut market = storage::load_market(&mut self.h, m).unwrap().unwrap();
        edit(&mut market);
        storage::save_market(&mut self.h, &market).unwrap();
        self.h.commit_tx();
    }

    fn now(&self) -> u64 {
        self.h.now
    }

    fn mark(&mut self, m: u64) -> u64 {
        storage::load_mark_price(&mut self.h, m).unwrap()
    }

    // ── Calls ────────────────────────────────────────────────────────────────────────────────

    /// One call through the shell, as one transaction. A sub-account's is wrapped.
    fn raw(&mut self, caller: Address, input: &[u8]) -> crate::call::PerpOutput {
        self.h.logs.clear();
        self.h.commit_tx();
        match self.masters.get(&caller) {
            Some(&master) => {
                let input = wrapped(caller, input.to_vec());
                run_perp_dex_call(&input, GAS, master, U256::ZERO, false, &mut self.h).unwrap()
            }
            None => run_perp_dex_call(input, GAS, caller, U256::ZERO, false, &mut self.h).unwrap(),
        }
    }

    /// A call that must succeed, held to every check of the module docs.
    fn ok(&mut self, caller: Address, input: &[u8]) -> Call {
        self.attempt(caller, input).unwrap_or_else(|text| panic!("unexpected revert: {text}"))
    }

    /// `Err` with the text of a refusal, which must have left no trace.
    fn attempt(&mut self, caller: Address, input: &[u8]) -> Result<Call, String> {
        let value = self.value();
        let (writes, sticky) = self.writes();
        let out = self.raw(caller, input);
        if out.reverted {
            let text = reason(&out.bytes);
            self.no_trace(writes, sticky, &text);
            return Err(text);
        }
        let logs = self.h.logs.clone();
        let evs: Vec<Ev> = logs.iter().map(decode).collect();
        let marks = self.markets.clone().into_iter().map(|m| (m, self.mark(m))).collect();
        self.m.follow(&evs, &marks);
        for e in &evs {
            if let Ev::Rested { m, side, price, .. } = *e {
                self.prices.insert((m, side, price));
            }
        }
        self.check();
        if !self.funding {
            assert_eq!(self.value(), value, "value not conserved: {evs:#?}");
        }
        Ok(Call { ret: out.bytes, gas: out.gas_used, evs, logs })
    }

    fn writes(&mut self) -> (u64, u64) {
        use crate::host::PerpHost;
        (self.h.perp_write_count(), self.h.perp_sticky_write_count())
    }

    /// After a refusal: no log, and no write beyond the replay burn and the declared ones. Returns
    /// the number of replay writes.
    fn no_trace(&mut self, writes: u64, sticky: u64, text: &str) -> u64 {
        assert!(self.h.logs.is_empty(), "[{text}] logged");
        let (w, s) = self.writes();
        let (written, burned) = (w - writes, s - sticky);
        let declared = storage::declared_rollback(&mut self.h);
        assert_eq!(written - burned, declared, "[{text}] writes against declared writes");
        burned
    }

    /// A call refused with exactly `text`: the same bytes, the same delta, the same views.
    fn refused(&mut self, caller: Address, input: &[u8], text: &str) {
        self.refusal(caller, input, text, false);
    }

    fn refusal(&mut self, caller: Address, input: &[u8], text: &str, burns: bool) {
        let (store, block, views) = (dump(&self.h), delta(&self.h), self.views());
        let cache = self.h.live.clone();
        let (writes, sticky) = self.writes();
        let out = self.raw(caller, input);
        assert!(out.reverted, "expected `{text}`, the call succeeded: {:#?}", self.h.logs.iter().map(decode).collect::<Vec<_>>());
        assert_eq!(reason(&out.bytes), text);
        let burned = self.no_trace(writes, sticky, text);
        assert_eq!(burned > 0, burns, "[{text}] {burned} replay writes");
        assert!(dump(&self.h) == store, "[{text}] changed the store");
        assert!(delta(&self.h) == block, "[{text}] changed the block's delta");
        // What is resident but not dirty shows in neither of the two.
        assert!(self.h.live.resident_disagreements(&cache).is_empty(), "[{text}] changed the cache");
        assert_eq!(self.views(), views, "[{text}] changed a view");
    }

    /// A signed call by `account` refused after its burn, and as a duplicate when sent again.
    fn refused_signed(&mut self, account: Address, args: Args, text: &str) {
        self.salt += 1;
        let input = args.signed(account, self.now(), self.salt);
        self.refusal(HOUSE, &input, text, true);
        self.refusal(HOUSE, &input, E_DUP, false);
    }

    fn view(&mut self, input: &[u8]) -> Bytes {
        let out = run_perp_dex_call(input, GAS, HOUSE, U256::ZERO, true, &mut self.h).unwrap();
        out.bytes
    }

    // ── Shortcuts ────────────────────────────────────────────────────────────────────────────

    /// A plain GTC limit order that must rest untouched.
    fn rest(&mut self, u: Address, side: u8, price: u64, qty: u64) -> Id {
        self.rest_with(u, side, price, qty, GTC, 0)
    }

    fn rest_with(&mut self, u: Address, side: u8, price: u64, qty: u64, tif: u8, flags: u8) -> Id {
        let c = self.ok(u, &place(side, price, qty, tif, flags));
        assert!(matches!(c.flow()[..], [Ev::Placed { .. }, Ev::Rested { .. }]), "{:?}", c.evs);
        c.id()
    }

    /// An order with TP/SL that must rest untouched.
    fn rest_entry(&mut self, u: Address, side: u8, price: u64, qty: u64, tp: u64, sl: u64) -> Id {
        let c = self.ok(u, &entry_in(M, side, price, qty, GTC, 0, tp, sl));
        let flow = c.flow();
        assert!(
            matches!(flow[..], [Ev::Placed { .. }, Ev::Attached { .. }, Ev::Rested { .. }]),
            "{flow:?}"
        );
        c.id()
    }

    /// `u` takes `qty` at `price` or better.
    fn take(&mut self, u: Address, side: u8, price: u64, qty: u64) -> Call {
        self.ok(u, &place(side, price, qty, IOC, 0))
    }

    /// HOUSE fills `qty` of whatever rests first at `price`, the side of `d`.
    fn fill(&mut self, d: Dir, price: u64, qty: u64) -> Call {
        let c = self.take(HOUSE, d.close(), price, qty);
        assert_eq!(c.filled(c.id()), qty, "{:?}", c.evs);
        c
    }

    /// Gives `u` a position of `qty` on the side `side`, at the mark, against BOB; the book is as
    /// before.
    fn open(&mut self, u: Address, side: u8, qty: u64) {
        let price = MARK;
        self.rest(BOB, 1 - side, price, qty);
        let c = self.take(u, side, price, qty);
        assert_eq!(c.filled(c.id()), qty);
    }

    fn modify(&mut self, u: Address, a: Args) -> Call {
        let c = self.ok(u, &a.call());
        assert!(c.ret.is_empty(), "modifyOrder returns nothing");
        c
    }

    /// The oracle publishes `index` for `ms`, one interval after the last push.
    fn push(&mut self, ms: &[u64], index: u64) -> Call {
        let last = ms
            .iter()
            .map(|&m| storage::load_index_price_state(&mut self.h, m).unwrap().timestamp)
            .max()
            .unwrap();
        let ts = (last + INTERVAL).max(self.h.now);
        self.h.now = ts;
        let input = if let [m] = ms {
            updateIndexPriceCall { marketId: *m, indexPrice: index, timestamp: ts }.abi_encode()
        } else {
            updateIndexPricesCall {
                marketIds: ms.to_vec(),
                indexPrices: vec![index; ms.len()],
                timestamp: ts,
            }
            .abi_encode()
        };
        self.ok(ADMIN, &input)
    }

    /// [`Self::push`] on market `M` with no last trade, so that the mark is the index.
    fn tick(&mut self, index: u64) -> Call {
        storage::save_last_traded_price(&mut self.h, M, 0).unwrap();
        let c = self.push(&[M], index);
        assert_eq!(self.mark(M), index, "fixture: mark != index");
        c
    }

    fn block(&mut self) {
        self.h.logs.clear();
        self.h.end_block();
    }

    fn open_order(&self, id: Id) -> Open {
        self.m.orders.get(&id).cloned().unwrap_or_else(|| panic!("{id:?} is not open"))
    }

    /// The raw FIFO of a level.
    fn fifo(&mut self, m: u64, side: u8, price: u64) -> Vec<Id> {
        let ids = if side == BUY {
            storage::load_bid_level(&mut self.h, m, price)
        } else {
            storage::load_ask_level(&mut self.h, m, price)
        };
        ids.unwrap().into_iter().map(Id).collect()
    }

    fn amount(&mut self, u: Address) -> i64 {
        storage::load_position(&mut self.h, u, M).unwrap().amount
    }

    fn algos(&mut self, u: Address) -> Vec<Id> {
        let ids = storage::load_user_algo_orders(&mut self.h, u, M).unwrap();
        ids.into_iter().map(Id).collect()
    }

    fn algo_qty(&mut self, id: Id) -> Option<u64> {
        storage::load_order(&mut self.h, &id.0).unwrap().map(|o| o.quantity)
    }

    // ── Checks ───────────────────────────────────────────────────────────────────────────────

    /// What the public views say, whatever is resident.
    fn views(&mut self) -> Vec<Bytes> {
        let mut v = Vec::new();
        for m in self.markets.clone() {
            for u in self.users.clone() {
                v.push(self.view(&getOpenOrdersCall { user: u, marketId: m }.abi_encode()));
                v.push(self.view(&getOpenAlgoOrdersCall { user: u, marketId: m }.abi_encode()));
                v.push(self.view(&getPositionCall { user: u, marketId: m }.abi_encode()));
            }
            for side in [BUY, SELL] {
                v.push(self.view(&getBookPricesCall { marketId: m, side }.abi_encode()));
            }
        }
        for (m, side, price) in self.prices.clone() {
            v.push(self.view(&getBookLevelCall { marketId: m, side, price }.abi_encode()));
        }
        for id in self.m.seen.clone() {
            v.push(self.view(&getOrderCall { orderId: id.into(), marketId: M }.abi_encode()));
            v.push(self.view(&getOrderTpslCall { orderId: id.into() }.abi_encode()));
        }
        v
    }

    fn value(&mut self) -> i128 {
        let mut v = storage::load_insurance_fund(&mut self.h).unwrap();
        for u in self.users.clone() {
            v += storage::load_account(&mut self.h, u).unwrap().perp_wallet_balance;
            for m in self.markets.clone() {
                let p = storage::load_position(&mut self.h, u, m).unwrap();
                v += i128::from(p.margin) + i128::from(p.v_quote_balance);
            }
        }
        v
    }

    /// The stored state against the mirror.
    fn check(&mut self) {
        let h = &mut self.h;
        for id in std::mem::take(&mut self.m.fired) {
            if storage::load_order(h, &id.0).unwrap().is_none_or(|o| o.trigger_price == 0) {
                self.m.algos.remove(&id);
            }
        }
        // The orders.
        for (id, o) in &self.m.orders {
            let input = getOrderCall { orderId: (*id).into(), marketId: o.m }.abi_encode();
            let out = run_perp_dex_call(&input, GAS, HOUSE, U256::ZERO, true, h).unwrap();
            assert!(!out.reverted, "{id:?} {o:?} has no record");
            let r = getOrderCall::abi_decode_returns(&out.bytes).unwrap();
            assert_eq!(
                (r.owner, r.marketId, r.side, r.price, r.quantity, r.filled, r.flags),
                (o.user, o.m, o.side, o.price, o.total, o.filled, o.flags),
                "getOrder of {id:?}"
            );
            let rec = storage::load_order(h, &id.0).unwrap().unwrap();
            let status =
                if o.filled == 0 { OrderStatus::Open } else { OrderStatus::PartiallyFilled };
            assert_eq!(rec.status, status, "{id:?} {o:?}");
            assert_eq!(r.status, status as u8);
            assert_eq!((rec.order_type, rec.tif as u8, rec.trigger_price), (OrderType::Limit, o.tif, 0));
            assert_eq!((rec.attached.tp, rec.attached.sl), (o.tp, o.sl), "{id:?}");
            assert_eq!(rec.attached.opened, o.opened, "opened of {id:?} {o:?}");
            if o.opened > 0 {
                assert_eq!(rec.position_generation, o.life, "the life {id:?} opened into");
            }
            if !o.has_tpsl() {
                assert_eq!(rec.attached, AttachedTpsl::default(), "{id:?}");
            }
            let input = getOrderTpslCall { orderId: (*id).into() }.abi_encode();
            let out = run_perp_dex_call(&input, GAS, HOUSE, U256::ZERO, true, h).unwrap();
            let r = getOrderTpslCall::abi_decode_returns(&out.bytes).unwrap();
            let (t, s) = leg_ids(*id);
            assert_eq!(
                (r.tpTriggerPrice, r.slTriggerPrice, Id(r.tpAlgoId.0), Id(r.slAlgoId.0)),
                (o.tp, o.sl, if o.tp != 0 { t } else { NO_ID }, if o.sl != 0 { s } else { NO_ID }),
                "getOrderTpsl of {id:?}"
            );
        }
        // The owners' lists.
        for &m in &self.markets {
            for &u in &self.users {
                let input = getOpenOrdersCall { user: u, marketId: m }.abi_encode();
                let out = run_perp_dex_call(&input, GAS, HOUSE, U256::ZERO, true, h).unwrap();
                let r = getOpenOrdersCall::abi_decode_returns(&out.bytes).unwrap();
                let mut want = self.m.list(u, m, BUY);
                want.extend(self.m.list(u, m, SELL));
                let want: Vec<_> =
                    want.iter().map(|(id, o)| (*id, o.side, o.price, o.left(), o.flags)).collect();
                let got: Vec<_> = (0..r.orderIds.len())
                    .map(|i| {
                        let id = Id(r.orderIds[i].0);
                        (id, r.sides[i], r.prices[i], r.remainingQuantities[i], r.flags[i])
                    })
                    .collect();
                assert_eq!(got, want, "getOpenOrders({u}, {m})");
                let pos = storage::load_position(h, u, m).unwrap();
                assert_eq!(pos.amount, self.m.amount(u, m), "position of {u}");
                assert_eq!(pos.generation, self.m.life(u, m), "position life of {u}");
                let mut reserved = 0;
                for (side, list) in [
                    (BUY, storage::load_buy_orders(h, u, m).unwrap()),
                    (SELL, storage::load_sell_orders(h, u, m).unwrap()),
                ] {
                    let (mut qty, mut notional) = (0, 0);
                    for e in &list {
                        let o = &self.m.orders[&Id(e.order_id)];
                        assert_eq!(e.attached_legs, o.legs(), "the entry's TP/SL mirror");
                        assert_eq!((e.reduce_only, (e.stp as u8) << 2), (o.ro(), o.flags & 0b1100));
                        reserved += o.legs().count_ones() as usize;
                        qty += e.amount;
                        notional += e.assuming_price * e.amount * UNIT as u64;
                        if side == BUY {
                            assert_eq!(e.assuming_price, e.price);
                        } else {
                            assert!(e.assuming_price >= e.price);
                        }
                    }
                    let totals = if side == BUY {
                        (pos.total_buy_qty, pos.total_buy_notional)
                    } else {
                        (pos.total_sell_qty, pos.total_sell_notional)
                    };
                    assert_eq!(totals, (qty, notional), "{u}'s totals on side {side}");
                }
                // The conditionals, the caps, the market index.
                let algos: BTreeSet<Id> =
                    storage::load_user_algo_orders(h, u, m).unwrap().into_iter().map(Id).collect();
                let want: BTreeSet<Id> =
                    self.m.algos.iter().filter(|(_, v)| **v == (u, m)).map(|(k, _)| *k).collect();
                assert_eq!(algos, want, "the conditionals of {u}");
                assert!(algos.len() + reserved <= 32, "{u}: {} live + {reserved}", algos.len());
                assert!(got.len() + algos.len() + reserved <= 200);
                let active = pos.amount != 0 || !got.is_empty() || !algos.is_empty();
                let member = storage::load_user_markets(h, u).unwrap().contains(&m);
                assert_eq!(member, active, "{u}'s market index");
            }
            // The book.
            for side in [BUY, SELL] {
                let input = getBookPricesCall { marketId: m, side }.abi_encode();
                let out = run_perp_dex_call(&input, GAS, HOUSE, U256::ZERO, true, h).unwrap();
                let mut got = getBookPricesCall::abi_decode_returns(&out.bytes).unwrap();
                if side == BUY {
                    got.reverse();
                }
                let want: Vec<u64> =
                    self.m.levels.keys().filter(|k| (k.0, k.1) == (m, side)).map(|k| k.2).collect();
                assert_eq!(got, want, "getBookPrices({m}, {side})");
                let hot = storage::load_market_hot(h, m).unwrap();
                let (cached, best) = if side == BUY {
                    (hot.best_bid, want.last())
                } else {
                    (hot.best_ask, want.first())
                };
                assert_eq!(cached, best.copied().unwrap_or(0), "the cached best of {side}");
            }
        }
        // The raw levels, wherever an order ever rested: exactly its orders, in their order.
        for &(m, side, price) in &self.prices {
            let blob = if side == BUY {
                storage::load_bid_level_arc(h, m, price).unwrap()
            } else {
                storage::load_ask_level_arc(h, m, price).unwrap()
            };
            let listed: Vec<Id> = blob.ids.iter().map(|&id| Id(id)).collect();
            let want = self.m.levels.get(&(m, side, price)).cloned().unwrap_or_default();
            assert_eq!(listed, want, "the ids at {price} on side {side}");
            assert_eq!(blob.count, want.len() as u64, "the live count at {price}");
        }
        // Nothing of an ended order is left.
        for id in &self.m.seen {
            if !self.m.orders.contains_key(id) {
                let gone = storage::load_order(h, &id.0).unwrap();
                assert!(gone.is_none_or(|o| o.trigger_price != 0), "{id:?} ended, its record is left");
            }
        }
    }

    /// Every order record in the store belongs to an open order or a live conditional.
    fn no_orphans(&self) {
        for key in dump(&self.h).keys() {
            let id = Id(key.0);
            if !STORED_PREFIXES.contains(&key.0[..4].try_into().unwrap()) {
                assert!(
                    self.m.orders.contains_key(&id) || self.m.algos.contains_key(&id),
                    "a record nobody lists: {id:?}"
                );
            }
        }
    }
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// The scene: ALICE's order, in every state the refusals and the outcomes are tried in
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// Where the order stands in its level.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Spot {
    Alone,
    /// Others' orders at its price, ahead of it too unless it has filled (the first in the queue
    /// fills first). Some more stood there and were cancelled, from every place around it.
    Queue,
    /// The same with others ahead and behind, which a filled order reaches by a move.
    Moved,
}

const SPOTS: [Spot; 3] = [Spot::Alone, Spot::Queue, Spot::Moved];

#[derive(Clone, Copy, Debug, PartialEq)]
struct Cfg {
    d: Dir,
    /// 4 of its 10 have filled.
    part: bool,
    tpsl: bool,
    spot: Spot,
    flags: u8,
    tif: u8,
    /// ALICE's market is CROSSED (ISOLATED otherwise).
    crossed: bool,
}

impl Cfg {
    fn new(d: Dir) -> Cfg {
        Cfg { d, part: false, tpsl: false, spot: Spot::Alone, flags: 0, tif: GTC, crossed: false }
    }

    /// Unfilled and partly filled, with and without TP/SL, at each spot.
    fn all(d: Dir, flags: u8, tif: u8) -> Vec<Cfg> {
        let mut v = Vec::new();
        for part in [false, true] {
            for tpsl in [false, true] {
                for spot in SPOTS {
                    if !(tpsl && flags & RO != 0) {
                        v.push(Cfg { d, part, tpsl, spot, flags, tif, crossed: false });
                    }
                }
            }
        }
        v
    }
}

#[derive(Clone)]
struct Scene {
    w: World,
    cfg: Cfg,
    d: Dir,
    id: Id,
    /// The others at its price (BOB's last).
    others: Vec<Id>,
}

/// The order's price, 1 % on its passive side of the mark; its total and what a `part` one filled.
const AT: i64 = -100;
const TOTAL: u64 = 10;
const PART: u64 = 4;
/// Its triggers, 5 % away from the mark.
const FAR: i64 = 500;

impl Scene {
    fn new(cfg: Cfg) -> Scene {
        Scene::in_world(World::new(), cfg)
    }

    fn in_world(mut w: World, cfg: Cfg) -> Scene {
        let d = cfg.d;
        if cfg.crossed {
            w.ok(ALICE, &setMarginTypeCall { marketId: M, marginType: 0 }.abi_encode());
        }
        if cfg.flags & RO != 0 {
            w.open(ALICE, d.close(), 30);
        }
        let at = d.p(AT);
        let first = if cfg.spot == Spot::Moved { d.p(AT - 100) } else { at };
        let (mut others, mut cancelled) = (Vec::new(), Vec::new());
        let mut other = |w: &mut World, u: Address, qty: u64, stays: bool| {
            let id = w.rest(u, d.open(), at, qty);
            if stays {
                others.push(id);
            } else {
                cancelled.push((u, id));
            }
        };
        let place_it = |w: &mut World| {
            let id = if cfg.tpsl {
                let (tp, sl) = (d.p(FAR), d.p(-FAR));
                let c = w.ok(ALICE, &entry_in(M, d.0, first, TOTAL, cfg.tif, cfg.flags, tp, sl));
                c.id()
            } else {
                w.rest_with(ALICE, d.open(), first, TOTAL, cfg.tif, cfg.flags)
            };
            if cfg.part {
                w.fill(d, first, PART);
            }
            id
        };
        let id = match cfg.spot {
            Spot::Alone => place_it(&mut w),
            Spot::Queue if cfg.part => {
                let id = place_it(&mut w);
                other(&mut w, BOB, 2, false);
                other(&mut w, CAROL, 3, true);
                other(&mut w, CAROL, 2, false);
                other(&mut w, BOB, 5, true);
                id
            }
            Spot::Queue => {
                other(&mut w, CAROL, 3, true);
                other(&mut w, BOB, 2, false);
                let id = place_it(&mut w);
                other(&mut w, CAROL, 2, false);
                other(&mut w, BOB, 5, true);
                other(&mut w, CAROL, 1, false);
                id
            }
            Spot::Moved => {
                let id = place_it(&mut w);
                other(&mut w, CAROL, 3, true);
                other(&mut w, BOB, 2, false);
                let c = w.modify(ALICE, Args { price: at, ..Args::keep(id, first, TOTAL) });
                assert_eq!(c.flow().len(), 2);
                other(&mut w, CAROL, 2, false);
                other(&mut w, BOB, 5, true);
                other(&mut w, CAROL, 1, false);
                id
            }
        };
        for (u, id) in cancelled {
            w.ok(u, &cancel(id));
        }
        let mut s = Scene { w, cfg, d, id, others };
        let (at, open) = (s.at(), d.open());
        let fifo = s.w.fifo(M, open, at);
        for id in &s.others {
            assert!(fifo.contains(id), "fixture: {id:?} is not in the FIFO");
        }
        assert_eq!(fifo.len(), 1 + s.others.len());
        let o = s.w.open_order(s.id);
        assert_eq!((o.price, o.total, o.filled, o.has_tpsl()), (at, TOTAL, s.filled(), cfg.tpsl));
        assert_eq!(o.opened, if cfg.tpsl && cfg.part { PART } else { 0 });
        s
    }

    fn at(&self) -> u64 {
        self.d.p(AT)
    }
    fn filled(&self) -> u64 {
        if self.cfg.part {
            PART
        } else {
            0
        }
    }
    /// The order as it is.
    fn args(&self) -> Args {
        Args::keep(self.id, self.at(), TOTAL)
    }
}

impl Args {
    /// `price` and `total`, TP/SL kept.
    fn keep(id: Id, price: u64, total: u64) -> Args {
        Args { id, price, total, mode: KEEP, tp: 0, sl: 0 }
    }
    fn price(self, price: u64) -> Args {
        Args { price, ..self }
    }
    fn total(self, total: u64) -> Args {
        Args { total, ..self }
    }
    fn tp(self, tp: u64) -> Args {
        Args { mode: self.mode | SET_TP, tp, ..self }
    }
    fn sl(self, sl: u64) -> Args {
        Args { mode: self.mode | SET_SL, sl, ..self }
    }
}

/// `max(⌈last · 1.0015⌉, mark, limit)` for a sell, the limit for a buy.
fn assuming(w: &mut World, side: u8, price: u64) -> u64 {
    if side == BUY {
        return price;
    }
    let last = storage::load_last_traded_price(&mut w.h, M).unwrap();
    (last * 10_015).div_ceil(10_000).max(w.mark(M)).max(price)
}

fn attached(o: &Open, id: Id, tp: u64, sl: u64) -> Ev {
    let (t, s) = leg_ids(id);
    Ev::Attached {
        user: o.user,
        m: o.m,
        id,
        tp,
        sl,
        tp_id: if tp != 0 { t } else { NO_ID },
        sl_id: if sl != 0 { s } else { NO_ID },
    }
}

fn removed(o: &Open, id: Id) -> Ev {
    Ev::Resolved { user: o.user, m: o.m, id, qty: 0, outcome: REMOVED }
}

/// `OrderTpslResolved` with `outcome` and, when armed, the legs of `(tp, sl)`.
fn resolved(o: &Open, id: Id, tp: u64, sl: u64, qty: u64, outcome: u8) -> Vec<Ev> {
    let mut v = vec![Ev::Resolved { user: o.user, m: o.m, id, qty, outcome }];
    if outcome == ARMED {
        let (t, s) = leg_ids(id);
        for (trigger, id, kind) in [(tp, t, TAKE_PROFIT_MARKET), (sl, s, STOP_MARKET)] {
            if trigger != 0 {
                v.push(Ev::AlgoPlaced {
                    user: o.user,
                    m: o.m,
                    id,
                    side: 1 - o.side,
                    kind,
                    trigger,
                    qty,
                    flags: RO | o.flags & 0b1100,
                });
            }
        }
    }
    v
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// 1 The call
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// 680,000 gas flat for each of the three outcomes, direct and signed; not static; no nonce used.
#[test]
fn the_call_costs_680_000_uses_no_nonce_and_is_not_static() {
    for d in DIRS {
        let s = Scene::new(Cfg { part: true, tpsl: true, ..Cfg::new(d) });
        let a = s.args();
        for (what, a) in [
            ("ends", a.total(PART)),
            ("in place", a.tp(d.p(600))),
            ("moves", a.price(d.p(-120))),
            ("moves and matches nothing", a.total(20).tp(d.p(600))),
        ] {
            let mut w = s.w.clone();
            let nonce = storage::load_user_nonce(&mut w.h, ALICE).unwrap();
            assert_eq!(w.modify(ALICE, a).gas, 680_000, "{what}");
            assert_eq!(storage::load_user_nonce(&mut w.h, ALICE).unwrap(), nonce);
            let mut t = s.w.clone();
            let c = t.ok(HOUSE, &a.signed(ALICE, T0, 0));
            assert_eq!((c.gas, c.ret.len()), (680_000, 0), "{what}, signed");
            assert_eq!(storage::load_user_nonce(&mut t.h, ALICE).unwrap(), nonce);
            // The two selectors do the same thing.
            assert!(dump(&t.h) == dump(&w.h), "{what}: signed and direct differ");
            for input in [a.call(), a.signed(ALICE, T0, 0)] {
                let mut w = s.w.clone();
                let run = |gas, fixed, w: &mut World| {
                    run_perp_dex_call(&input, gas, ALICE, U256::ZERO, fixed, &mut w.h)
                };
                assert!(matches!(run(679_999, false, &mut w), Err(crate::PerpError::OutOfGas)));
                let fixed = run(GAS, true, &mut w);
                assert!(matches!(fixed, Err(crate::PerpError::StaticRestrictionViolation)));
                assert!(!run(680_000, false, &mut w).unwrap().reverted);
            }
        }
    }
}

/// Section 7's lists: a selector is on the signed list exactly when its name ends in `Signed`.
#[test]
fn a_selector_is_on_the_signed_list_exactly_when_its_name_says_so() {
    // The functions as the ABI text declares them, comments dropped.
    let abi: String = include_str!("../../interface.rs")
        .lines()
        .map(|l| l.split("//").next().unwrap())
        .collect::<Vec<_>>()
        .join(" ");
    let mut named = BTreeMap::new();
    for f in abi.split(" function ").skip(1) {
        let (name, rest) = f.split_once('(').unwrap();
        let args = rest.split_once(')').unwrap().0;
        let types: Vec<&str> =
            args.split(',').filter_map(|a| a.split_whitespace().next()).collect();
        let item = "(uint64,uint8,uint64,uint64,uint8,uint8,bytes16,uint8)";
        let sig = format!("{name}({})", types.join(",")).replace("PlaceItem", item);
        let sel: [u8; 4] = keccak256(&sig).0[..4].try_into().unwrap();
        assert!(named.insert(sel, name).is_none(), "{sig}");
    }
    let all: BTreeSet<[u8; 4]> =
        IPerpDex::IPerpDexCalls::SELECTORS.iter().copied().collect();
    assert_eq!(named.keys().copied().collect::<BTreeSet<_>>(), all, "every function was parsed");
    let mut signed = 0;
    for (&sel, name) in &named {
        assert_eq!(crate::call::is_signed_selector(sel), name.ends_with("Signed"), "{name}");
        signed += usize::from(name.ends_with("Signed"));
    }
    assert_eq!((all.len(), signed), (122, 17));
    assert_eq!(crate::call::SIGNED_SELECTORS.len(), 17);
    assert_eq!(IPerpDex::IPerpDexEvents::SELECTORS.len(), 65);
}

/// Through `asSubAccount` it changes the sub-account's order; the signed form is refused there, and
/// a sub's own key signs for it. A master is not the owner of its sub's order.
#[test]
fn a_sub_account_modifies_its_own_orders() {
    for d in DIRS {
        let mut w = World::new();
        let sub = w.sub_of(ALICE, "s0");
        let register = registerApiKeyCall {
            keyId: 1,
            pubkey: key(sub).verifying_key().to_bytes().into(),
            expiry: 0,
        };
        w.ok(sub, &register.abi_encode());
        let id = w.rest_entry(sub, d.open(), d.p(-100), 10, d.p(500), d.p(-500));
        let a = Args::keep(id, d.p(-150), 12);
        w.refused(ALICE, &a.call(), E_NOT_OWNER);
        w.refused(sub, &a.total(0).call(), E_ZERO);
        // The placement's refusal comes back through the wrapper too, and so do its declared writes.
        w.refused(sub, &a.price(d.p(600)).call(), &d.e_tp_price());
        let c = w.modify(sub, a);
        assert!(matches!(c.flow()[..], [Ev::Modified { .. }, Ev::Rested { .. }]));
        assert_eq!(w.open_order(id).user, sub);
        let signed = a.price(d.p(-160)).signed(sub, T0, 0);
        let text = {
            let out = w.raw(sub, &signed);
            assert!(out.reverted);
            reason(&out.bytes)
        };
        assert!(text.starts_with("asSubAccount: "), "{text}");
        w.ok(HOUSE, &signed);
        assert_eq!(w.open_order(id).price, d.p(-160));
        w.ok(HOUSE, &a.total(1).signed(sub, T0, 1)); // moves: nothing has filled
        w.fill(d, d.p(-150), 1);
        assert_eq!(w.algos(sub).len(), 2);
    }
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// 2 A move
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// Another price, another total, both: `OrderModified` then `OrderRested`, the back of the new
/// level's queue, and nothing else of the order changes.
#[test]
fn a_move_is_the_same_order_at_the_back_of_a_level() {
    for d in DIRS {
        for flags in [0, EXPIRE_TAKER, EXPIRE_BOTH, RO, RO | EXPIRE_BOTH] {
            for tif in [GTC, PO] {
                for cfg in Cfg::all(d, flags, tif) {
                    a_move(cfg);
                }
            }
        }
    }
}

fn a_move(cfg: Cfg) {
    let d = cfg.d;
    let mut s = Scene::new(cfg);
    // The levels the order moves to are not empty.
    for k in [-150, -50] {
        let carols = s.w.rest(CAROL, d.open(), d.p(k), 1);
        assert_eq!(s.w.fifo(M, d.open(), d.p(k)), [carols]);
    }
    let before = storage::load_order(&mut s.w.h, &s.id.0).unwrap().unwrap();
    let rate = setUserFeeRatesCall { user: ALICE, makerFeePpm: 123, takerFeePpm: 456 };
    s.w.ok(ADMIN, &rate.abi_encode());
    for (k, total) in [
        (AT, 12),
        (AT, 7),
        (AT, PART + 1),
        (-150, TOTAL),
        (-50, TOTAL),
        (-50, 20),
        (-150, 5),
        (-70, 11), // a level of its own
    ] {
        let mut w = s.w.clone();
        let price = d.p(k);
        let o = w.open_order(s.id);
        let old_level: Vec<Id> =
            w.fifo(M, d.open(), s.at()).into_iter().filter(|&i| i != s.id).collect();
        let nonce = storage::load_user_nonce(&mut w.h, ALICE).unwrap();
        let c = w.modify(ALICE, s.args().price(price).total(total));
        let assuming = assuming(&mut w, d.open(), price);
        let what = format!("{cfg:?} to {k} for {total}");
        assert_eq!(
            c.flow(),
            [
                Ev::Modified { user: ALICE, m: M, id: s.id, price, qty: total, filled: s.filled() },
                Ev::Rested {
                    user: ALICE,
                    m: M,
                    id: s.id,
                    side: d.open(),
                    price,
                    qty: total - s.filled(),
                    tif: cfg.tif,
                    client: [0; 16],
                    assuming,
                    flags: cfg.flags,
                },
            ],
            "{what}"
        );
        // The record: the two terms and nothing else.
        let after = storage::load_order(&mut w.h, &s.id.0).unwrap().unwrap();
        let want = crate::types::Order { price, quantity: total, ..before.clone() };
        assert_eq!(after, want, "{what}");
        assert_eq!(after.attached.opened, o.opened);
        assert_eq!(storage::load_user_nonce(&mut w.h, ALICE).unwrap(), nonce);
        // The FIFOs: last at the new level; gone from the old one, whose other ids keep their order.
        let mut old = w.fifo(M, d.open(), s.at());
        if k == AT {
            assert_eq!(old.pop(), Some(s.id), "{what}");
        } else {
            assert_eq!(w.fifo(M, d.open(), price).last(), Some(&s.id), "{what}");
        }
        if s.others.is_empty() && k != AT {
            assert!(old.is_empty());
        } else {
            assert_eq!(old, old_level, "{what}");
        }
        // The entry: the maker rate and the Assuming Price of now.
        let list = if d.0 == BUY {
            storage::load_buy_orders(&mut w.h, ALICE, M).unwrap()
        } else {
            storage::load_sell_orders(&mut w.h, ALICE, M).unwrap()
        };
        let e = list.iter().find(|e| e.order_id == s.id.0).unwrap();
        assert_eq!((e.maker_fee_ppm, e.assuming_price, e.price), (123, assuming, price), "{what}");
        assert!(w.algos(ALICE).is_empty(), "{what}: a move creates no legs");
        w.no_orphans();
    }
}

/// A move that also sets TP/SL: the TP/SL event directly after `OrderModified`, with the resulting
/// pair, and only when the pair changed.
#[test]
fn a_move_with_new_tpsl() {
    for d in DIRS {
        for cfg in Cfg::all(d, 0, GTC) {
            let s = Scene::new(cfg);
            let o = s.w.open_order(s.id);
            let (tp, sl) = (d.p(700), d.p(-700));
            let a = s.args().price(d.p(-130)).total(15);
            for (a, want) in [
                (a.tp(tp), (tp, o.sl)),
                (a.sl(sl), (o.tp, sl)),
                (a.tp(tp).sl(sl), (tp, sl)),
                (a.tp(0), (0, o.sl)),
                (a.sl(0), (o.tp, 0)),
                (a.tp(0).sl(0), (0, 0)),
                (a.tp(o.tp).sl(o.sl), (o.tp, o.sl)),
                (a.tp(tp).sl(0), (tp, 0)),
            ] {
                let mut w = s.w.clone();
                let c = w.modify(ALICE, a);
                let (n, was) = (w.open_order(s.id), (o.tp, o.sl));
                assert_eq!((n.price, n.total, n.tp, n.sl), (a.price, 15, want.0, want.1));
                let flow = c.flow();
                assert!(matches!(flow[0], Ev::Modified { .. }));
                assert!(matches!(flow[flow.len() - 1], Ev::Rested { .. }));
                let middle = &flow[1..flow.len() - 1];
                if want == was {
                    assert!(middle.is_empty(), "{flow:?}");
                } else if want == (0, 0) {
                    assert_eq!(middle, [removed(&o, s.id)]);
                } else {
                    assert_eq!(middle, [attached(&o, s.id, want.0, want.1)]);
                }
                // What it opened stays counted unless both are gone.
                let opened = if cfg.tpsl && want != (0, 0) { s.filled() } else { 0 };
                assert_eq!(n.opened, opened, "{a:?}");
                assert!(w.algos(ALICE).is_empty());
            }
        }
    }
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// 3 Only the TP/SL
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// In place: one event, at most two stored values (the record and the owner's list), the queue
/// untouched — under a reduce-only status, with a stale price and in liquidation as well.
#[test]
fn only_the_tpsl_change_in_place() {
    for d in DIRS {
        for cfg in Cfg::all(d, 0, GTC) {
            let s = Scene::new(cfg);
            let o = s.w.open_order(s.id);
            let (tp, sl) = (d.p(700), d.p(-700));
            let a = s.args();
            for (a, want) in [
                (a.tp(tp), (tp, o.sl)),
                (a.sl(sl), (o.tp, sl)),
                (a.tp(tp).sl(sl), (tp, sl)),
                (a.tp(0), (0, o.sl)),
                (a.sl(0), (o.tp, 0)),
                (a.tp(0).sl(0), (0, 0)),
                (a.tp(o.tp).sl(sl), (o.tp, sl)),
            ] {
                for state in ["normal", "reduce-only", "stale", "in liquidation"] {
                    let mut w = s.w.clone();
                    match state {
                        "reduce-only" => drop(w.ok(ADMIN, &status_call(1))),
                        "stale" => w.h.now += 10 * INTERVAL,
                        "in liquidation" => {
                            storage::set_in_liquidation_for_test(&mut w.h, ALICE, true).unwrap()
                        }
                        _ => {}
                    }
                    let (store, fifo) = (dump(&w.h), w.fifo(M, d.open(), s.at()));
                    if want == (o.tp, o.sl) {
                        w.refused(ALICE, &a.call(), E_NOTHING);
                        continue;
                    }
                    let c = w.modify(ALICE, a);
                    let row = if want == (0, 0) {
                        removed(&o, s.id)
                    } else {
                        attached(&o, s.id, want.0, want.1)
                    };
                    assert_eq!(c.flow(), [row], "{cfg:?} {a:?} {state}");
                    assert_eq!(c.evs.len(), 1);
                    assert_eq!(w.fifo(M, d.open(), s.at()), fifo, "the queue");
                    let n = w.open_order(s.id);
                    let opened = if cfg.tpsl && want != (0, 0) { s.filled() } else { 0 };
                    assert_eq!((n.tp, n.sl, n.opened), (want.0, want.1, opened));
                    let after = dump(&w.h);
                    let changed: Vec<_> =
                        after.iter().filter(|(k, v)| store.get(*k) != Some(*v)).collect();
                    // The record; the list only when a trigger was added or removed.
                    let values = 1 + usize::from(n.legs() != o.legs());
                    assert_eq!((changed.len(), after.len()), (values, store.len()), "stored");
                }
            }
        }
    }
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// 4 A total not above what has filled
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// The order ends like a cancelled one: `OrderCancelled` reason 0, then its TP/SL become legs for
/// what it opened. `price` is not looked at, and no market state refuses it. The rows, the balances
/// and the conditionals are those `cancelOrder` leaves.
#[test]
fn a_total_not_above_what_has_filled_ends_the_order() {
    for d in DIRS {
        for flags in [0, RO] {
            for cfg in Cfg::all(d, flags, GTC).into_iter().filter(|c| c.part) {
                for (total, price) in [(4, d.p(AT)), (3, 0), (1, 7), (4, u64::MAX), (4, d.p(-300))] {
                    for state in ["normal", "reduce-only", "halted", "stale", "in liquidation"] {
                        let mut s = Scene::new(cfg);
                        match state {
                            "reduce-only" => drop(s.w.ok(ADMIN, &status_call(1))),
                            "halted" => drop(s.w.ok(ADMIN, &status_call(2))),
                            "stale" => s.w.h.now += 10 * INTERVAL,
                            "in liquidation" => {
                                storage::set_in_liquidation_for_test(&mut s.w.h, ALICE, true)
                                    .unwrap()
                            }
                            _ => {}
                        }
                        let o = s.w.open_order(s.id);
                        let mut twin = s.w.clone();
                        let t = twin.ok(ALICE, &cancel(s.id));
                        let c = s.w.modify(ALICE, s.args().price(price).total(total));
                        assert_eq!(c.logs, t.logs, "{cfg:?} {state}: the rows of a cancel");
                        let mut want =
                            vec![Ev::Cancelled { user: ALICE, m: M, id: s.id, reason: R_USER }];
                        if cfg.tpsl {
                            want.extend(resolved(&o, s.id, o.tp, o.sl, PART, ARMED));
                        }
                        assert_eq!(c.flow(), want);
                        assert!(dump(&s.w.h) == dump(&twin.h), "{cfg:?} {state}: a cancel's store");
                        s.w.no_orphans();
                    }
                }
            }
        }
    }
}

/// With a TP/SL change in the same call: the change first, then the terminal rows with the new pair.
#[test]
fn an_ending_total_with_new_tpsl() {
    for d in DIRS {
        for cfg in Cfg::all(d, 0, GTC).into_iter().filter(|c| c.part) {
            let s = Scene::new(cfg);
            let o = s.w.open_order(s.id);
            let (tp, sl) = (d.p(700), d.p(-700));
            let a = s.args().total(PART).price(0);
            for (a, want) in [
                (a.tp(tp), (tp, o.sl)),
                (a.sl(sl), (o.tp, sl)),
                (a.tp(tp).sl(sl), (tp, sl)),
                (a.tp(0), (0, o.sl)),
                (a.tp(0).sl(0), (0, 0)),
                (a.tp(o.tp).sl(o.sl), (o.tp, o.sl)),
            ] {
                let mut w = s.w.clone();
                let c = w.modify(ALICE, a);
                let mut rows = Vec::new();
                if want != (o.tp, o.sl) {
                    rows.push(if want == (0, 0) {
                        removed(&o, s.id)
                    } else {
                        attached(&o, s.id, want.0, want.1)
                    });
                }
                rows.push(Ev::Cancelled { user: ALICE, m: M, id: s.id, reason: R_USER });
                if want != (0, 0) {
                    // Placed without TP/SL, it has not counted what it opened.
                    let (qty, outcome) =
                        if cfg.tpsl { (PART, ARMED) } else { (0, NOTHING_OPEN) };
                    rows.extend(resolved(&o, s.id, want.0, want.1, qty, outcome));
                }
                assert_eq!(c.flow(), rows, "{cfg:?} {a:?}");
                w.no_orphans();
            }
        }
    }
}

/// The triggers of an ending order: one this call sets, and that becomes a leg, is held to the tick,
/// `maxPrice` and its side of the mark; a kept one passes as on a cancel, even past the mark.
#[test]
fn the_triggers_of_an_ending_order() {
    for d in DIRS {
        for spot in SPOTS {
            let s = Scene::new(Cfg { part: true, tpsl: true, spot, ..Cfg::new(d) });
            let a = s.args().total(PART);
            let mut w = s.w.clone();
            for (bad, text) in [
                (a.tp(d.p(505)), T_TP_TICK.to_string()),
                (a.tp(MAX_PRICE + TICK), T_TP_MAX.to_string()),
                (a.sl(d.p(-505)), T_SL_TICK.to_string()),
                (a.sl(MAX_PRICE + TICK), T_SL_MAX.to_string()),
                (a.tp(MARK), d.e_tp_mark()),
                (a.tp(d.p(-10)), d.e_tp_mark()),
                (a.sl(MARK), d.e_sl_mark()),
                (a.sl(d.p(10)), d.e_sl_mark()),
                (a.tp(d.p(600)).sl(MARK), d.e_sl_mark()),
                // Set to nothing next to a bad one.
                (a.tp(0).sl(MARK), d.e_sl_mark()),
            ] {
                w.refused(ALICE, &bad.call(), &text);
                w.refused_signed(ALICE, bad, &text);
            }
            // One tick past the mark is enough, wherever the order's price is.
            w.clone().modify(ALICE, a.tp(d.p(10)).sl(d.p(-10)));
            // The mark is now past the kept take-profit (at 5 %): it passes, the next push fires it.
            let mut w = s.w.clone();
            w.tick(d.p(600));
            let c = w.clone().modify(ALICE, a);
            assert_eq!(c.resolutions(), [(s.id, PART, ARMED)]);
            let c = w.clone().modify(ALICE, a.sl(d.p(590)));
            assert_eq!(c.resolutions(), [(s.id, PART, ARMED)], "the kept one is not judged");
            w.refused(ALICE, &a.tp(d.p(590)).call(), &d.e_tp_mark());
        }
    }
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// 5 The refusal matrix
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// One refusal: the orders it can be provoked on, what else the scene needs, the call and its text.
struct Row {
    name: &'static str,
    on: fn(&Cfg) -> bool,
    /// Flags and tif of ALICE's order.
    flags: u8,
    tif: u8,
    setup: fn(&mut Scene),
    call: fn(&Scene) -> (Args, String),
    /// Who sends it (and signs it).
    by: Address,
    /// Refused before the signature is spent (section 4, stages 1 and 2).
    unspent: bool,
    crossed: bool,
}

impl World {
    /// Many calls without the checks between them, only after the last one.
    fn bulk(&mut self, calls: impl IntoIterator<Item = (Address, Vec<u8>)>) -> Vec<Id> {
        let marks = self.markets.clone().into_iter().map(|m| (m, self.mark(m))).collect();
        let mut ids = Vec::new();
        for (u, input) in calls {
            let out = self.raw(u, &input);
            assert!(!out.reverted, "{}", reason(&out.bytes));
            ids.push(Id(out.bytes[..32].try_into().unwrap()));
            let evs: Vec<Ev> = self.h.logs.iter().map(decode).collect();
            self.m.follow(&evs, &marks);
            for e in &evs {
                if let Ev::Rested { m, side, price, .. } = *e {
                    self.prices.insert((m, side, price));
                }
            }
        }
        self.check();
        ids
    }

    /// Lifts whatever a row's setup did to the market and to ALICE, straight in the store: the same
    /// edit in both worlds that are compared.
    fn heal(&mut self) {
        self.edit_market(M, |m| {
            (m.status, m.step_size, m.min_quantity, m.min_notional) = (0, 1, 1, 0);
            m.max_quantity = MAX_QTY;
            // Not the default's 3x: a position opened at 20x stays where it is.
            m.tiers = tiers(&[(0, 50)], 0);
        });
        let mut global = storage::load_global_trading_state(&mut self.h).unwrap();
        global.global_status = 0;
        storage::save_global_trading_state(&mut self.h, &global).unwrap();
        storage::set_in_liquidation_for_test(&mut self.h, ALICE, false).unwrap();
        self.set_wallet(ALICE, WALLET);
        self.push(&[M, M2], MARK);
    }

    /// A fixed series of calls that depends on every place in the order's level, on its record and
    /// on the caches; returns all they answered and logged.
    fn follow_ups(&mut self, d: Dir, id: Id) -> Vec<Result<(Bytes, Vec<primitives::Log>), String>> {
        let mut out = Vec::new();
        let mut run = |w: &mut World, u: Address, input: Vec<u8>| {
            out.push(w.attempt(u, &input).map(|c| (c.ret, c.logs)));
        };
        let at = d.p(AT);
        let a = Args::keep(id, at, TOTAL);
        // In the block of the refusal, before anything is healed.
        run(self, HOUSE, place(d.close(), at, 2, IOC, 0));
        run(self, ALICE, a.price(d.p(-120)).total(TOTAL + 1).call());
        run(self, ALICE, a.price(at).total(TOTAL + 1).call());
        self.heal();
        run(self, BOB, place(d.open(), at, 4, GTC, 0));
        run(self, HOUSE, place(d.close(), at, 5, IOC, 0));
        run(self, ALICE, a.total(TOTAL + 5).tp(d.p(520)).call());
        run(self, HOUSE, place(d.close(), at, 9, IOC, 0));
        run(self, ALICE, a.total(TOTAL + 4).price(d.p(-150)).call());
        run(self, HOUSE, place(d.open(), d.p(-90), 1, GTC, 0));
        run(self, HOUSE, cancel(id)); // not hers
        self.push(&[M, M2], d.p(20));
        run(self, HOUSE, place(d.close(), d.p(-150), 200, IOC, 0));
        run(self, ALICE, cancel(id));
        run(self, ALICE, a.price(d.p(-200)).call());
        run(self, BOB, cancel_all(M));
        run(self, ADMIN, status_call(2));
        run(self, ADMIN, cancelMarketOrdersCall { marketId: M }.abi_encode());
        out
    }
}

fn any(_: &Cfg) -> bool {
    true
}
fn with_tpsl(c: &Cfg) -> bool {
    c.tpsl
}
fn without_tpsl(c: &Cfg) -> bool {
    !c.tpsl
}
fn part(c: &Cfg) -> bool {
    c.part
}
fn part_with_tpsl(c: &Cfg) -> bool {
    c.part && c.tpsl
}
fn nothing(_: &mut Scene) {}

/// Margin tiers from `(lower notional bound, max leverage)`, and a notional cap (0 = none).
fn tiers(rows: &[(u64, u32)], cap: u64) -> MarginTiers {
    let row = |&(lower_bound_notional, max_leverage): &(u64, u32)| crate::types::MarginTier {
        lower_bound_notional,
        max_leverage,
        maint_margin_rate_ppm: 0,
    };
    let rows: Vec<_> = rows.iter().map(row).collect();
    MarginTiers::from_tiers(&rows).unwrap().with_notional_cap(cap)
}

/// These tiers, and ALICE at 20x.
fn leverage_20(s: &mut Scene, rows: &[(u64, u32)], cap: u64) {
    s.w.edit_market(M, |m| m.tiers = tiers(rows, cap));
    s.w.ok(ALICE, &setLeverageCall { marketId: M, leverage: 20 }.abi_encode());
}

fn quote(s: &mut Scene, k: i64, qty: u64) -> Id {
    let (d, id) = (s.d, HOUSE);
    s.w.rest(id, d.close(), d.p(k), qty)
}

#[rustfmt::skip]
fn rows() -> Vec<Row> {
    const BASE: Row = Row {
        name: "", on: any, flags: 0, tif: GTC, setup: nothing,
        call: |s| (s.args(), E_NOTHING.into()), by: ALICE, unspent: false, crossed: false,
    };
    let mut v = Vec::new();
    // ── Stage 2: the arguments alone ──
    let u = || Row { unspent: true, ..BASE };
    v.push(Row { name: "zero total", call: |s| (s.args().total(0), E_ZERO.into()), ..u() });
    v.push(Row { name: "zero total and a bad mode", call: |s| (Args { mode: 4, tp: 5, ..s.args().total(0) }, E_ZERO.into()), ..u() });
    v.push(Row { name: "mode 4", call: |s| (Args { mode: 4, ..s.args() }, E_MODE.into()), ..u() });
    v.push(Row { name: "mode 255 and a trigger", call: |s| (Args { mode: 255, tp: 5, ..s.args() }, E_MODE.into()), ..u() });
    v.push(Row { name: "tp without its bit", call: |s| (Args { tp: s.d.p(600), ..s.args() }, E_BIT.into()), ..u() });
    v.push(Row { name: "sl without its bit", call: |s| (Args { sl: s.d.p(-600), ..s.args() }, E_BIT.into()), ..u() });
    v.push(Row { name: "sl with the other bit", call: |s| (Args { mode: SET_TP, tp: s.d.p(600), sl: s.d.p(-600), ..s.args() }, E_BIT.into()), ..u() });
    v.push(Row { name: "tp with the other bit", call: |s| (Args { mode: SET_SL, tp: s.d.p(600), sl: s.d.p(-600), ..s.args() }, E_BIT.into()), ..u() });
    v.push(Row { name: "arguments before the target", call: |s| (Args { id: NO_ID, tp: 1, ..s.args() }, E_BIT.into()), ..u() });

    // ── Stage 4: the target ──
    v.push(Row { name: "unknown id", call: |s| (Args { id: Id([0xee; 32]), ..s.args() }.total(12), E_NOT_FOUND.into()), ..BASE });
    v.push(Row { name: "zero id", call: |s| (Args { id: NO_ID, ..s.args() }.total(1), E_NOT_FOUND.into()), ..BASE });
    v.push(Row { name: "cancelled", ..BASE });
    v.last_mut().unwrap().setup = |s| { let d = s.d; let id = s.w.rest(ALICE, d.open(), d.p(-300), 1); s.w.ok(ALICE, &cancel(id)); s.others = vec![id]; };
    v.last_mut().unwrap().call = |s| (Args { id: s.others[0], ..s.args() }.total(12), E_NOT_FOUND.into());
    v.push(Row { name: "expired", ..BASE });
    v.last_mut().unwrap().setup = |s| { let d = s.d; let c = s.w.ok(ALICE, &place(d.open(), d.p(-300), 1, IOC, 0)); s.others = vec![c.id()]; };
    v.last_mut().unwrap().call = |s| (Args { id: s.others[0], ..s.args() }.total(12), E_NOT_FOUND.into());
    v.push(Row { name: "filled", ..BASE });
    v.last_mut().unwrap().setup = |s| { let d = s.d; let id = s.w.rest(ALICE, d.open(), MARK, 1); s.w.fill(d, MARK, 1); s.others = vec![id]; };
    v.last_mut().unwrap().call = |s| (Args { id: s.others[0], ..s.args() }.total(1), E_NOT_FOUND.into());
    v.push(Row { name: "not the owner", by: CAROL, call: |s| (s.args().total(12), E_NOT_OWNER.into()), ..BASE });
    v.push(Row { name: "not the owner, ending", by: CAROL, call: |s| (s.args().total(1), E_NOT_OWNER.into()), ..BASE });
    v.push(Row { name: "a conditional", ..BASE });
    v.last_mut().unwrap().setup = |s| { let d = s.d; let c = s.w.ok(ALICE, &stop(d.close(), d.p(-600), 2)); s.others = vec![c.id()]; };
    v.last_mut().unwrap().call = |s| (Args { id: s.others[0], ..s.args() }.total(12), E_NOT_MODIFIABLE.into());
    v.push(Row { name: "a leg", ..BASE });
    v.last_mut().unwrap().setup = |s| { let d = s.d; let id = s.w.rest_entry(ALICE, d.open(), MARK, 1, d.p(400), d.p(-400)); s.w.fill(d, MARK, 1); s.others = vec![leg_ids(id).0]; };
    v.last_mut().unwrap().call = |s| (Args { id: s.others[0], ..s.args() }.total(12), E_NOT_MODIFIABLE.into());
    v.push(Row { name: "an unknown market", ..BASE });
    v.last_mut().unwrap().setup = |s| {
        // No call removes a market: a record that names none, straight in the store.
        let o = storage::load_order(&mut s.w.h, &s.id.0).unwrap().unwrap();
        storage::save_order(&mut s.w.h, &[0x99; 32], &crate::types::Order { market_id: 99, ..o }).unwrap();
        s.w.h.commit_tx();
    };
    v.last_mut().unwrap().call = |s| (Args { id: Id([0x99; 32]), ..s.args() }.total(12), E_UNKNOWN_MARKET.into());

    // ── Stage 5 ──
    v.push(Row { name: "nothing to change", ..BASE });
    v.push(Row { name: "nothing to change, the triggers its own", call: |s| { let o = s.w.open_order(s.id); (s.args().tp(o.tp).sl(o.sl), E_NOTHING.into()) }, ..BASE });
    v.push(Row { name: "nothing to change, one trigger its own", call: |s| { let o = s.w.open_order(s.id); (s.args().sl(o.sl), E_NOTHING.into()) }, ..BASE });
    v.push(Row { name: "nothing to change, reduce-only", flags: RO, call: |s| (s.args().tp(0).sl(0), E_NOTHING.into()), ..BASE });
    v.push(Row { name: "nothing to change, halted", setup: |s| drop(s.w.ok(ADMIN, &status_call(2))), ..BASE });

    // ── Stage 6, (i) ──
    v.push(Row { name: "ends: tp off the tick", on: part_with_tpsl, call: |s| (s.args().total(3).tp(s.d.p(505)), T_TP_TICK.into()), ..BASE });
    v.push(Row { name: "ends: sl above maxPrice", on: part_with_tpsl, call: |s| (s.args().total(3).sl(MAX_PRICE + TICK), T_SL_MAX.into()), ..BASE });
    v.push(Row { name: "ends: tp at the mark", on: part_with_tpsl, call: |s| (s.args().total(4).tp(MARK), s.d.e_tp_mark()), ..BASE });
    v.push(Row { name: "ends: sl past the mark", on: part_with_tpsl, call: |s| (s.args().total(4).sl(s.d.p(10)), s.d.e_sl_mark()), ..BASE });

    // ── Stage 6, (ii) ──
    v.push(Row { name: "in place, halted", setup: |s| drop(s.w.ok(ADMIN, &status_call(2))), call: |s| (s.args().tp(s.d.p(600)), E_HALTED.into()), ..BASE });
    v.push(Row { name: "in place, halted, removing", on: with_tpsl, setup: |s| drop(s.w.ok(ADMIN, &status_call(2))), call: |s| (s.args().tp(0).sl(0), E_HALTED.into()), ..BASE });
    v.push(Row { name: "in place, all markets halted", setup: |s| drop(s.w.ok(ADMIN, &setGlobalStatusCall { status: 2 }.abi_encode())), call: |s| (s.args().tp(s.d.p(600)), E_HALTED.into()), ..BASE });
    v.push(Row { name: "in place, reduce-only order", flags: RO, call: |s| (s.args().tp(s.d.p(600)), T_RO.into()), ..BASE });
    v.push(Row { name: "in place, tp off the tick", call: |s| (s.args().tp(s.d.p(605)), T_TP_TICK.into()), ..BASE });
    v.push(Row { name: "in place, tp above maxPrice", call: |s| (s.args().tp(MAX_PRICE + TICK), T_TP_MAX.into()), ..BASE });
    v.push(Row { name: "in place, sl off the tick", call: |s| (s.args().sl(s.d.p(-605)), T_SL_TICK.into()), ..BASE });
    v.push(Row { name: "in place, sl above maxPrice", call: |s| (s.args().sl(MAX_PRICE + TICK), T_SL_MAX.into()), ..BASE });
    v.push(Row { name: "in place, tp at the price", call: |s| (s.args().tp(s.at()), s.d.e_tp_price()), ..BASE });
    v.push(Row { name: "in place, sl at the price", call: |s| (s.args().tp(s.d.p(600)).sl(s.at()), s.d.e_sl_price()), ..BASE });
    v.push(Row { name: "in place, a kept sl past the mark", on: with_tpsl, setup: |s| drop(s.w.tick(s.d.p(-600))), call: |s| (s.args().tp(s.d.p(600)), s.d.e_sl_mark()), ..BASE });
    v.push(Row { name: "in place, a new sl past the mark", on: without_tpsl, setup: |s| drop(s.w.tick(s.d.p(-600))), call: |s| (s.args().sl(s.d.p(-500)), s.d.e_sl_mark()), ..BASE });
    v.push(Row { name: "in place, 32 conditionals", on: without_tpsl, setup: stops_31, call: |s| (s.args().tp(s.d.p(600)).sl(s.d.p(-600)), T_ALGO_CAP.into()), ..BASE });
    v.push(Row { name: "in place, 200 orders", on: |c| !c.tpsl && c.spot == Spot::Queue, setup: orders_199, call: |s| (s.args().tp(s.d.p(600)).sl(s.d.p(-600)), P_OPEN_CAP.into()), ..BASE });

    // ── Stage 6, (iii): the placement's own ──
    v.push(Row { name: "halted", setup: |s| drop(s.w.ok(ADMIN, &status_call(2))), call: |s| (s.args().total(9), P_HALTED.into()), ..BASE });
    v.push(Row { name: "halted, reduce-only", flags: RO, setup: |s| drop(s.w.ok(ADMIN, &status_call(2))), call: |s| (s.args().total(9), P_HALTED.into()), ..BASE });
    v.push(Row { name: "reduce-only market", setup: |s| drop(s.w.ok(ADMIN, &status_call(1))), call: |s| (s.args().total(5), P_REDUCE_ONLY.into()), ..BASE });
    v.push(Row { name: "stale price", setup: |s| s.w.h.now += 10 * INTERVAL, call: |s| (s.args().total(9), P_STALE.into()), ..BASE });
    v.push(Row { name: "a stale cross market", setup: stale_cross, call: |s| (s.args().price(s.d.p(-110)), P_CROSS_STALE.into()), ..BASE });
    v.push(Row { name: "in liquidation", setup: |s| storage::set_in_liquidation_for_test(&mut s.w.h, ALICE, true).unwrap(), call: |s| (s.args().total(5), P_2023.into()), ..BASE });
    v.push(Row { name: "a quarantined position", on: part, setup: |s| { storage::quarantine_position(&mut s.w.h, ALICE, M).unwrap(); s.w.h.commit_tx() }, call: |s| (s.args().total(12), P_2023.into()), ..BASE });
    v.push(Row { name: "below the minimum quantity", setup: |s| s.w.edit_market(M, |m| m.min_quantity = 6), call: |s| (s.args().total(5), "placeOrder: quantity below minimum".into()), ..BASE });
    v.push(Row { name: "above the maximum quantity", call: |s| (s.args().total(MAX_QTY + 1), "placeOrder: quantity exceeds maximum".into()), ..BASE });
    v.push(Row { name: "u64::MAX", call: |s| (s.args().total(u64::MAX), "placeOrder: quantity exceeds maximum".into()), ..BASE });
    v.push(Row { name: "off the step", setup: |s| s.w.edit_market(M, |m| m.step_size = 5), call: |s| (s.args().total(12), "placeOrder: quantity not multiple of step_size".into()), ..BASE });
    v.push(Row { name: "price 0", call: |s| (s.args().price(0), "placeOrder: limit order price must be > 0".into()), ..BASE });
    v.push(Row { name: "price above maxPrice", call: |s| (s.args().price(MAX_PRICE + TICK), "placeOrder: price exceeds maximum".into()), ..BASE });
    v.push(Row { name: "price off the tick", call: |s| (s.args().price(s.d.p(-105)), "placeOrder: price not multiple of tick_size".into()), ..BASE });
    v.push(Row { name: "below the minimum notional", setup: |s| { let min = 8 * s.at() * UNIT as u64; s.w.edit_market(M, |m| m.min_notional = min) }, call: |s| (s.args().total(7), "placeOrder: notional below minimum".into()), ..BASE });
    v.push(Row { name: "PostOnly at the quote", tif: PO, setup: |s| { quote(s, 50, 3); }, call: |s| (s.args().price(s.d.p(50)), P_POST_ONLY.into()), ..BASE });
    v.push(Row { name: "PostOnly, reduce-only, past the quote", tif: PO, flags: RO, setup: |s| { quote(s, 50, 3); }, call: |s| (s.args().price(s.d.p(60)), P_POST_ONLY.into()), ..BASE });
    v.push(Row { name: "PostOnly at one's own quote", tif: PO, flags: EXPIRE_TAKER, setup: |s| { let d = s.d; s.w.rest(ALICE, d.close(), d.p(50), 1); }, call: |s| (s.args().price(s.d.p(50)), P_POST_ONLY.into()), ..BASE });
    v.push(Row { name: "outside the band", on: without_tpsl, call: |s| (s.args().price(s.d.p(1_010)), P_BAND.into()), ..BASE });
    v.push(Row { name: "outside the band after a match", on: without_tpsl, setup: |s| { quote(s, 100, 3); }, call: |s| (s.args().price(s.d.p(1_010)), P_BAND.into()), ..BASE });
    v.push(Row { name: "65 resting orders", setup: |s| {
        let d = s.d;
        s.w.bulk((0..65).map(|_| (HOUSE, place(d.close(), d.p(50), 1, GTC, 0))));
    }, call: |s| (s.args().price(s.d.p(50)).total(PART + 65), P_TOUCH.into()), ..BASE });
    v.last_mut().unwrap().on = part;
    v.push(Row { name: "65 resting orders, unfilled", on: |c| !c.part, setup: |s| {
        let d = s.d;
        s.w.bulk((0..65).map(|_| (HOUSE, place(d.close(), d.p(50), 1, GTC, 0))));
    }, call: |s| (s.args().price(s.d.p(50)).total(65), P_TOUCH.into()), ..BASE });
    v.push(Row { name: "no margin for the rest", setup: |s| s.w.set_wallet(ALICE, 2_000_000_000), call: |s| (s.args().total(1_000), P_MARGIN.into()), ..BASE });
    v.push(Row { name: "no margin next to another order", setup: |s| { let d = s.d; s.w.rest(ALICE, d.open(), d.p(-300), 1); s.w.set_wallet(ALICE, 2_000_000_000) }, call: |s| (s.args().total(1_000).price(s.d.p(-90)), P_MARGIN.into()), ..BASE });
    v.push(Row { name: "no margin after a match", setup: |s| { let d = s.d; quote(s, 0, 3); s.w.rest(ALICE, d.open(), d.p(-300), 1); s.w.set_wallet(ALICE, 2_000_000_000) }, call: |s| (s.args().total(1_000).price(MARK), P_MARGIN.into()), ..BASE });
    v.push(Row { name: "the open would be below maintenance", on: without_tpsl, setup: |s| { leverage_20(s, &[(0, 50)], 0); quote(s, 900, 250); }, call: |s| (s.args().price(s.d.p(900)).total(200), "placeOrder: open would breach maintenance margin".into()), ..BASE });
    v.push(Row { name: "leverage too high for the tier", setup: |s| { leverage_20(s, &[(0, 50), (1_500_000_000, 15)], 0); quote(s, 0, 30); }, call: |s| (s.args().price(MARK).total(30), "placeOrder: leverage exceeds the margin tier for this position size".into()), ..BASE });
    v.push(Row { name: "past the notional cap", setup: |s| { leverage_20(s, &[(0, 50)], 1_500_000_000); let d = s.d; for u in [BOB, CAROL] { s.w.rest(u, d.close(), MARK, 14); } }, call: |s| (s.args().price(MARK).total(30), "placeOrder: -2027 position exceeds the market's maximum notional".into()), ..BASE });
    v.push(Row { name: "crossed: no margin for the rest", crossed: true, setup: |s| s.w.set_wallet(ALICE, 2_000_000_000), call: |s| (s.args().total(1_000), P_CROSS_MARGIN.into()), ..BASE });
    v.push(Row { name: "crossed: no margin after a match", crossed: true, setup: |s| { let d = s.d; quote(s, 0, 3); s.w.rest(ALICE, d.open(), d.p(-300), 1); s.w.set_wallet(ALICE, 2_000_000_000) }, call: |s| (s.args().total(1_000).price(MARK), P_CROSS_MARGIN.into()), ..BASE });
    v.push(Row { name: "crossed: below the account's maintenance margin", on: part, crossed: true, setup: |s| {
        // At 20x under a 3x table: 4 at $100 need $20 to open and $66.67 to keep. $55 and $4 or $8
        // of profit admit the rest's $30 but do not keep the position.
        leverage_20(s, &[(0, 50)], 0);
        s.w.edit_market(M, |m| m.tiers = MarginTiers::default());
        s.w.set_wallet(ALICE, 55_000_000);
    }, call: |s| (s.args().price(s.d.p(-110)), P_CROSS_MAINTENANCE.into()), ..BASE });
    v.push(Row { name: "isolated: backed by cross profit only", setup: |s| {
        // 10 of a second market, CROSSED at 3x, from $100 to $300: $2,000 of profit for $1,000 of
        // margin. The wallet itself holds $500, and the order needs $600 or $1,000.
        s.w.ok(ALICE, &setMarginTypeCall { marketId: M2, marginType: 0 }.abi_encode());
        s.w.ok(ALICE, &setLeverageCall { marketId: M2, leverage: 3 }.abi_encode());
        s.w.ok(BOB, &place_in(M2, SELL, MARK, 10, GTC, 0));
        s.w.ok(ALICE, &place_in(M2, BUY, MARK, 10, IOC, 0));
        s.w.edit_market(M2, |m| m.mark_price = 3 * MARK);
        s.w.set_wallet(ALICE, 500_000_000);
        quote(s, 0, 30);
    }, call: |s| (s.args().price(MARK), P_SILO.into()), ..BASE });
    // The TP/SL against the new price, kept and new.
    v.push(Row { name: "a kept tp at the new price", on: with_tpsl, call: |s| (s.args().price(s.d.p(FAR)), s.d.e_tp_price()), ..BASE });
    v.push(Row { name: "a kept sl past the new price", on: with_tpsl, call: |s| (s.args().price(s.d.p(-FAR - 50)), s.d.e_sl_price()), ..BASE });
    v.push(Row { name: "a kept sl past the mark", on: with_tpsl, setup: |s| drop(s.w.tick(s.d.p(-600))), call: |s| (s.args().total(12), s.d.e_sl_mark()), ..BASE });
    v.push(Row { name: "a new sl past the mark", call: |s| (s.args().price(s.d.p(200)).sl(s.d.p(100)), s.d.e_sl_mark()), ..BASE });
    v.push(Row { name: "a new tp off the tick", call: |s| (s.args().total(12).tp(s.d.p(505)), T_TP_TICK.into()), ..BASE });
    v.push(Row { name: "a new sl above maxPrice", call: |s| (s.args().total(12).sl(MAX_PRICE + TICK), T_SL_MAX.into()), ..BASE });
    v.push(Row { name: "a tp short of the mark on an order that matches", setup: |s| { quote(s, -20, 1); }, call: |s| (s.args().price(s.d.p(-20)).tp(s.d.p(-10)), s.d.e_tp_mark()), ..BASE });
    v.push(Row { name: "tpsl on a reduce-only order that moves", flags: RO, call: |s| (s.args().total(12).sl(s.d.p(-600)), T_RO.into()), ..BASE });
    v.push(Row { name: "moves, 32 conditionals", on: without_tpsl, setup: stops_31, call: |s| (s.args().total(12).tp(s.d.p(600)).sl(s.d.p(-600)), T_ALGO_CAP.into()), ..BASE });
    v.push(Row { name: "moves, 200 orders", on: |c| !c.tpsl && c.spot == Spot::Queue, setup: orders_199, call: |s| (s.args().total(12).tp(s.d.p(600)).sl(s.d.p(-600)), P_OPEN_CAP.into()), ..BASE });

    // ── Stage 6, (iii): the two a placement would accept ──
    v.push(Row { name: "reduce-only behind one's own orders", flags: RO, setup: |s| { let d = s.d; s.w.rest(ALICE, d.open(), d.p(-150), 25); }, call: |s| (s.args().price(s.d.p(-160)), E_RO_CAPACITY.into()), ..BASE });
    v.push(Row { name: "reduce-only, a smaller total behind one's own orders", flags: RO, setup: |s| { let d = s.d; s.w.rest(ALICE, d.open(), d.p(-150), 25); }, call: |s| (s.args().price(s.d.p(-160)).total(9), E_RO_CAPACITY.into()), ..BASE });
    v.push(Row { name: "reduce-only PostOnly behind one's own orders", flags: RO, tif: PO, setup: |s| { let d = s.d; s.w.rest(ALICE, d.open(), d.p(-150), 25); }, call: |s| (s.args().price(s.d.p(-150)).total(20), E_RO_CAPACITY.into()), ..BASE });
    v.push(Row { name: "reduce-only with no room at all", flags: RO, setup: |s| { let d = s.d; s.w.rest(ALICE, d.open(), d.p(-150), 30); }, call: |s| {
        let held = 30 - s.filled();
        (s.args().price(s.d.p(-160)), format!("placeOrder: reduce-only capacity exhausted (position {held}, ahead 30, resting reduce-only 0, step 1)"))
    }, ..BASE });
    v.push(Row { name: "one's own quote, EXPIRE_TAKER", flags: EXPIRE_TAKER, setup: |s| { let d = s.d; s.w.rest(ALICE, d.close(), d.p(50), 1); quote(s, 50, 20); }, call: |s| (s.args().price(s.d.p(50)), E_OWN.into()), ..BASE });
    v.push(Row { name: "one's own quote, EXPIRE_BOTH", flags: EXPIRE_BOTH, setup: |s| { let d = s.d; s.w.rest(ALICE, d.close(), d.p(50), 1); quote(s, 60, 20); }, call: |s| (s.args().price(s.d.p(70)).total(12), E_OWN.into()), ..BASE });
    v.push(Row { name: "one's own quote, reduce-only EXPIRE_BOTH", flags: RO | EXPIRE_BOTH, setup: |s| { let d = s.d; s.w.rest(ALICE, d.close(), d.p(50), 1); }, call: |s| (s.args().price(s.d.p(50)), E_OWN.into()), ..BASE });
    v
}

/// 31 conditionals of ALICE's: with two more she would have 33.
fn stops_31(s: &mut Scene) {
    let d = s.d;
    let one = move |k: i64| stop(d.close(), d.p(-700 - 10 * k), 1);
    s.w.bulk((0..31).map(|k| (ALICE, one(k))));
}

/// 199 open orders of ALICE's, the one under test included.
fn orders_199(s: &mut Scene) {
    let d = s.d;
    let orders = (0..198).map(|k| (ALICE, place(d.open(), d.p(-300 - 10 * (k % 20)), 1, GTC, 0)));
    s.w.bulk(orders);
}

/// ALICE has a CROSSED order in a second market, which has no fresh price.
fn stale_cross(s: &mut Scene) {
    s.w.ok(ALICE, &setMarginTypeCall { marketId: M2, marginType: 0 }.abi_encode());
    s.w.ok(ALICE, &place_in(M2, BUY, MARK - 100, 1, GTC, 0));
    s.w.h.now += 10 * INTERVAL;
    s.w.tick(MARK);
}

/// One row on one order: refused direct and signed with no trace, and then, in the same block and
/// after a block boundary, a fixed series of calls cannot tell the world from one that never saw it.
fn refuse_and_go_on(row: &Row, cfg: Cfg) {
    let mut s = Scene::new(Cfg { flags: row.flags, tif: row.tif, crossed: row.crossed, ..cfg });
    (row.setup)(&mut s);
    let (a, text) = (row.call)(&s);
    let place = s.w.fifo(M, s.d.open(), s.at());

    let mut direct = s.w.clone();
    direct.refused(row.by, &a.call(), &text);
    direct.refused(row.by, &a.call(), &text); // and again
    let mut signed = s.w.clone();
    if row.unspent {
        let input = a.signed(row.by, signed.now(), 0);
        signed.refusal(HOUSE, &input, &text, false);
        signed.refusal(HOUSE, &input, &text, false);
    } else {
        signed.refused_signed(row.by, a, &text);
    }

    for boundary in [false, true] {
        let mut never = s.w.clone();
        if boundary {
            never.block();
        }
        let answers = never.follow_ups(s.d, s.id);
        assert!(answers.iter().filter(|a| a.is_ok()).count() >= 6, "{answers:?}");
        for (how, w) in [("direct", &direct), ("signed", &signed)] {
            if s.d.0 == SELL && boundary != (how == "signed") {
                continue; // the buy side has all four
            }
            let mut w = w.clone();
            if boundary {
                w.block();
            }
            assert_eq!(w.fifo(M, s.d.open(), s.at()), place, "its place in the queue");
            let got = w.follow_ups(s.d, s.id);
            for (i, (x, y)) in got.iter().zip(&answers).enumerate() {
                assert_eq!(x, y, "{how}, boundary {boundary}, follow-up {i}");
            }
            assert!(dump(&w.h) == dump(&never.h), "{how}, boundary {boundary}: the store after");
        }
    }
}

fn matrix(d: Dir, range: std::ops::Range<usize>) {
    let rows = rows();
    let n = rows.len();
    for (i, row) in rows.iter().enumerate().skip(range.start).take(range.len()) {
        let _ = i;
        let mut cells = 0;
        for cfg in Cfg::all(d, row.flags, row.tif).into_iter().filter(|c| (row.on)(c)) {
            let cell = std::panic::AssertUnwindSafe(|| refuse_and_go_on(row, cfg));
            if let Err(e) = std::panic::catch_unwind(cell) {
                eprintln!("in `{}`, {cfg:?}", row.name);
                std::panic::resume_unwind(e);
            }
            cells += 1;
        }
        assert!(cells > 0, "`{}` was never provoked", row.name);
    }
    assert!(range.start < n && (range.end >= n || range.end % 10 == 0), "{n} rows");
}

macro_rules! matrix_tests {
    ($($buy:ident $sell:ident $from:literal $to:literal,)*) => {
        $(
            #[test]
            fn $buy() {
                matrix(Dir(BUY), $from..$to);
            }
            #[test]
            fn $sell() {
                matrix(Dir(SELL), $from..$to);
            }
        )*
    };
}

matrix_tests! {
    refusals_leave_no_trace_buy_0 refusals_leave_no_trace_sell_0 0 10,
    refusals_leave_no_trace_buy_1 refusals_leave_no_trace_sell_1 10 20,
    refusals_leave_no_trace_buy_2 refusals_leave_no_trace_sell_2 20 30,
    refusals_leave_no_trace_buy_3 refusals_leave_no_trace_sell_3 30 40,
    refusals_leave_no_trace_buy_4 refusals_leave_no_trace_sell_4 40 50,
    refusals_leave_no_trace_buy_5 refusals_leave_no_trace_sell_5 50 60,
    refusals_leave_no_trace_buy_6 refusals_leave_no_trace_sell_6 60 70,
    refusals_leave_no_trace_buy_7 refusals_leave_no_trace_sell_7 70 80,
    refusals_leave_no_trace_buy_8 refusals_leave_no_trace_sell_8 80 1000,
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// 6 Signed
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// Every field of the 134-byte message is covered by the signature, and a call that differs in one
/// is refused with nothing spent: the original still runs, once.
#[test]
fn every_field_is_signed() {
    let s = Scene::new(Cfg { part: true, tpsl: true, ..Cfg::new(Dir(BUY)) });
    let a = s.args().price(9_850).total(12).tp(10_700).sl(9_300);
    let sig = |m: &[u8]| key(ALICE).sign(m).to_bytes();
    let good = sig(&a.message(CHAIN, ALICE, T0, 60, 1));
    let e = "modifyOrderSigned: signature verification failed";
    let mut w = s.w.clone();
    let other = Id([1; 32]);
    for bad in [
        Args { id: other, ..a },
        a.price(9_840),
        a.total(13),
        Args { mode: SET_TP, sl: 0, ..a },
        a.tp(10_710),
        a.sl(9_310),
    ] {
        w.refused(HOUSE, &bad.signed_with(ALICE, T0, 60, 1, good), e);
    }
    w.refused(HOUSE, &a.signed_with(ALICE, T0 + 1, 60, 1, good), e);
    w.refused(HOUSE, &a.signed_with(ALICE, T0, 59, 1, good), e);
    w.refused(HOUSE, &a.signed_with(BOB, T0, 60, 1, good), e);
    // The same key in another slot: the slot is signed too.
    let register = registerApiKeyCall {
        keyId: 2,
        pubkey: key(ALICE).verifying_key().to_bytes().into(),
        expiry: 0,
    };
    w.ok(ALICE, &register.abi_encode());
    w.refused(HOUSE, &a.signed_with(ALICE, T0, 60, 2, good), e);
    // Another chain's message, another prefix.
    let wrong_chain = sig(&a.message(CHAIN + 1, ALICE, T0, 60, 1));
    w.refused(HOUSE, &a.signed_with(ALICE, T0, 60, 1, wrong_chain), e);
    let mut m = a.message(CHAIN, ALICE, T0, 60, 1);
    m[..24].copy_from_slice(b"perpdex_v1_modify_orders");
    w.refused(HOUSE, &a.signed_with(ALICE, T0, 60, 1, sig(&m)), e);

    let input = a.signed_with(ALICE, T0, 60, 1, good);
    w.ok(HOUSE, &input);
    w.refused(HOUSE, &input, E_DUP);
    w.block();
    w.refused(HOUSE, &input, E_DUP);
}

/// The preamble's refusals carry the selector's name and spend nothing; truncated calldata too.
#[test]
fn the_signed_preamble() {
    let s = Scene::new(Cfg { part: true, tpsl: true, ..Cfg::new(Dir(SELL)) });
    let mut w = s.w.clone();
    let a = s.args().total(12);
    for (ts, text) in [
        (T0 + 6, "modifyOrderSigned: timestamp is in the future"),
        (T0 - 61, "modifyOrderSigned: timestamp expired (outside recvWindow)"),
    ] {
        w.refused(HOUSE, &a.signed(ALICE, ts, 0), text);
        w.refused(HOUSE, &a.signed(ALICE, ts, 500), text); // a window above 60 acts as 60
    }
    w.ok(ALICE, &revokeApiKeyCall { keyId: 1 }.abi_encode());
    let input = a.signed(ALICE, T0, 0);
    w.refused(HOUSE, &input, "modifyOrderSigned: no api key registered for account");
    let register = |expiry| registerApiKeyCall {
        keyId: 1,
        pubkey: key(ALICE).verifying_key().to_bytes().into(),
        expiry,
    };
    w.ok(ALICE, &register(T0 + 1).abi_encode());
    let mut late = w.clone();
    late.h.now = T0 + 2;
    late.refused(HOUSE, &input, "modifyOrderSigned: api key has expired");
    // The arguments alone come before the key.
    w.ok(ALICE, &revokeApiKeyCall { keyId: 1 }.abi_encode());
    w.refused(HOUSE, &a.total(0).signed(ALICE, T0, 0), E_ZERO);
    w.refused(HOUSE, &Args { mode: 9, ..a }.signed(ALICE, T0, 0), E_MODE);
    w.refused(HOUSE, &Args { sl: 9, ..a }.signed(ALICE, T0, 0), E_BIT);
    // Calldata.
    w.refused(HOUSE, &input[..4 + 32 * 10], E_CALLDATA_SIGNED);
    w.refused(HOUSE, &modifyOrderSignedCall::SELECTOR, E_CALLDATA_SIGNED);
    let direct = a.call();
    w.refused(ALICE, &direct[..direct.len() - 1], E_CALLDATA);
    w.refused(ALICE, &modifyOrderCall::SELECTOR, E_CALLDATA);
    let mut wide = direct.clone();
    wide[4 + 32 * 3] = 1; // tpslMode is a uint8
    w.refused(ALICE, &wide, E_CALLDATA);
}

/// The key's market scope is the target order's market, judged after the target and before
/// everything else, with the signature spent.
#[test]
fn the_key_scope() {
    for d in DIRS {
        let mut s = Scene::new(Cfg { part: true, tpsl: true, ..Cfg::new(d) });
        let c = s.w.ok(ALICE, &stop(d.close(), d.p(-600), 1));
        let bobs = s.w.rest(BOB, d.open(), d.p(-400), 1);
        let scope = |w: &mut World, market: u64| {
            let call = registerApiKeyWithPermissionsCall {
                keyId: 1,
                pubkey: key(ALICE).verifying_key().to_bytes().into(),
                expiry: 0,
                permissions: 0,
                marketIds: vec![market],
            };
            w.ok(ALICE, &call.abi_encode());
        };
        scope(&mut s.w, M2);
        let a = s.args();
        let w = &mut s.w;
        w.refused_signed(ALICE, Args { id: NO_ID, ..a }.total(12), E_NOT_FOUND);
        w.refused_signed(ALICE, Args { id: bobs, ..a }.total(12), E_NOT_OWNER);
        w.refused_signed(ALICE, Args { id: c.id(), ..a }.total(12), E_NOT_MODIFIABLE);
        w.refused_signed(ALICE, a, E_KEY_SCOPE); // nothing to change
        w.refused_signed(ALICE, a.total(12), E_KEY_SCOPE);
        w.refused_signed(ALICE, a.tp(d.p(600)), E_KEY_SCOPE);
        w.refused_signed(ALICE, a.total(1), E_KEY_SCOPE);
        w.refused_signed(ALICE, a.price(0), E_KEY_SCOPE);
        w.clone().modify(ALICE, a.total(12)); // the wallet itself is not scoped
        scope(w, M);
        w.salt += 1;
        let input = a.total(12).signed(ALICE, T0, w.salt);
        w.ok(HOUSE, &input);
    }
}

/// `modifyOrderSigned: ...`'s prefix is no prefix of another message's, nor another of it, and the
/// ABI text states its length.
#[test]
fn the_prefix_nests_with_no_other() {
    let abi = include_str!("../../interface.rs");
    let mut prefixes = BTreeSet::new();
    for part in abi.split("\"perpdex_v1_").skip(1) {
        let (name, rest) = part.split_once('"').unwrap();
        let full = format!("perpdex_v1_{name}");
        if let Some(n) = rest.strip_prefix('(').and_then(|r| r.split_once(')')) {
            assert_eq!(n.0.parse::<usize>().unwrap(), full.len(), "{full}");
        }
        prefixes.insert(full);
    }
    let ours = "perpdex_v1_single_modify".to_string();
    assert!(prefixes.contains(&ours) && prefixes.len() >= 17, "{prefixes:?}");
    for p in prefixes.iter().filter(|p| **p != ours) {
        assert!(!p.starts_with(&ours) && !ours.starts_with(p.as_str()), "{p}");
    }
}

/// A fill between signing and execution: the total is what was signed for, whatever has filled.
#[test]
fn a_fill_between_signing_and_execution() {
    for d in DIRS {
        for tpsl in [false, true] {
            for total in [3, 6, 10, 12] {
                for fills in 0..TOTAL {
                    let mut s = Scene::new(Cfg { tpsl, ..Cfg::new(d) });
                    let input = s.args().total(total).price(d.p(-150)).signed(ALICE, T0, 0);
                    if fills > 0 {
                        s.w.fill(d, s.at(), fills);
                    }
                    let c = s.w.ok(HOUSE, &input);
                    if total <= fills {
                        assert_eq!(c.cancels(), [(s.id, R_USER)]);
                        assert!(!s.w.m.orders.contains_key(&s.id));
                    } else {
                        let o = s.w.open_order(s.id);
                        assert_eq!((o.total, o.filled, o.left()), (total, fills, total - fills));
                    }
                    s.w.take(HOUSE, d.close(), d.p(-150), 50);
                    let sign = d.sign();
                    assert_eq!(s.w.amount(ALICE), sign * total.max(fills) as i64);
                }
            }
        }
    }
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// 7 The total, and the FIFO rule
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// Any chain of modifies with the same total buys that total and no more, however it fills in
/// between; the legs come once and cover all of it.
#[test]
fn a_chain_of_modifies_never_fills_more_than_the_last_total() {
    for d in DIRS {
        for tpsl in [false, true] {
            let mut s = Scene::new(Cfg { tpsl, spot: Spot::Queue, ..Cfg::new(d) });
            let mut filled = 0;
            for (i, k) in [-150, -100, -100, -90, -150, -100, -80].into_iter().enumerate() {
                let price = d.p(k);
                let a = s.args().price(price);
                // Same price and total twice in a row: refused, and nothing is lost.
                if s.w.open_order(s.id).price == price {
                    s.w.refused(ALICE, &a.call(), E_NOTHING);
                    s.w.modify(ALICE, a.total(TOTAL + 1));
                }
                if s.w.open_order(s.id).total != TOTAL || s.w.open_order(s.id).price != price {
                    s.w.modify(ALICE, a);
                }
                assert_eq!(s.w.open_order(s.id).filled, filled);
                assert!(s.w.algos(ALICE).is_empty(), "no leg while it rests");
                if i % 2 == 0 {
                    // Everything else at the level goes first.
                    let ahead: u64 = s.w.m.levels[&(M, d.open(), price)]
                        .iter()
                        .take_while(|&&x| x != s.id)
                        .map(|x| s.w.m.orders[x].left())
                        .sum();
                    let better: u64 = s
                        .w
                        .m
                        .orders
                        .values()
                        .filter(|o| o.side == d.open() && (o.price as i64 - price as i64) * d.sign() > 0)
                        .map(|o| o.left())
                        .sum();
                    s.w.fill(d, price, better + ahead + 2);
                    filled += 2;
                }
            }
            assert_eq!(s.w.open_order(s.id).filled, 8);
            s.w.take(HOUSE, d.close(), d.p(-400), 100);
            assert_eq!(s.w.amount(ALICE), 10 * d.sign());
            assert_eq!(s.w.algos(ALICE).len(), if tpsl { 2 } else { 0 });
            for leg in s.w.algos(ALICE) {
                assert_eq!(s.w.algo_qty(leg), Some(10));
            }
            // The last total counts: a smaller one ends it earlier.
            let mut s = Scene::new(Cfg { tpsl, part: true, ..Cfg::new(d) });
            s.w.modify(ALICE, s.args().total(20));
            s.w.modify(ALICE, s.args().total(6));
            s.w.take(HOUSE, d.close(), s.at(), 100);
            assert_eq!(s.w.amount(ALICE), 6 * d.sign());
        }
    }
}

/// Away and back is the back of the queue, not the old place; the same price with a new total too,
/// up or down. Walks of the old level, cancels, the band and the sweeps after a move meet the order
/// where it rests, once.
#[test]
fn an_id_is_in_one_fifo_once_buy() {
    one_fifo_once(Dir(BUY));
}

/// The same, sold.
#[test]
fn an_id_is_in_one_fifo_once_sell() {
    one_fifo_once(Dir(SELL));
}

fn one_fifo_once(d: Dir) {
    #[derive(Clone, Copy, Debug)]
    enum Then {
        MatchOld,
        MatchAll,
        Band,
        CancelMarket,
        CancelAll,
        Cancel,
        OthersCancel,
    }
    use Then::*;
    let all = [MatchOld, MatchAll, Band, CancelMarket, CancelAll, Cancel, OthersCancel];
    for (n, cfg) in Cfg::all(d, 0, GTC).into_iter().enumerate() {
        for back in [false, true] {
            for (i, then) in all.into_iter().enumerate() {
                // Every other time with a block boundary after each step.
                let block = (n + i + usize::from(back)) % 2 == 0;
                let mut s = Scene::new(cfg);
                let what = format!("{cfg:?} back {back} block {block} {then:?}");
                let at = s.at();
                for i in 0..3 {
                    s.w.modify(ALICE, s.args().price(d.p(-150)));
                    assert!(!s.w.fifo(M, d.open(), at).contains(&s.id), "{what}");
                    if s.others.is_empty() {
                        assert!(s.w.fifo(M, d.open(), at).is_empty(), "{what}");
                    }
                    if back || i < 2 {
                        s.w.modify(ALICE, s.args());
                        s.w.modify(ALICE, s.args().total(TOTAL + 1));
                        s.w.modify(ALICE, s.args());
                        let fifo = s.w.fifo(M, d.open(), at);
                        assert_eq!(fifo.iter().filter(|&&x| x == s.id).count(), 1);
                        assert_eq!(fifo.last(), Some(&s.id), "{what}");
                    }
                    if block {
                        s.w.block();
                    }
                }
                let left = TOTAL - s.filled();
                match then {
                    MatchOld => {
                        // Others hold 8 at the old level.
                        let c = s.w.take(HOUSE, d.close(), at, 8);
                        let mine = c.trades().iter().filter(|t| t.1 == s.id).count();
                        assert_eq!(mine, usize::from(back && s.others.is_empty()), "{what}");
                    }
                    MatchAll => {
                        let c = s.w.take(HOUSE, d.close(), d.p(-150), 100);
                        let price = if back { at } else { d.p(-150) };
                        let last = c.trades().pop().unwrap();
                        assert_eq!((last.1, last.2, last.3), (s.id, price, left), "{what}");
                    }
                    Band => {
                        // −1.5 % and −1 % are past the band once the mark is 13 % away.
                        let c = s.w.tick(d.p(-1_300));
                        let mine: Vec<_> =
                            c.cancels().into_iter().filter(|c| c.0 == s.id).collect();
                        assert_eq!(mine, [(s.id, R_BAND)], "{what}");
                    }
                    CancelMarket => {
                        s.w.ok(ADMIN, &status_call(2));
                        let input = cancelMarketOrdersCall { marketId: M }.abi_encode();
                        let c = s.w.ok(ADMIN, &input);
                        assert_eq!(c.cancels().len(), 1 + s.others.len(), "{what}");
                        assert!(c.cancels().contains(&(s.id, R_MARKET)));
                        assert!(s.w.m.orders.is_empty());
                    }
                    CancelAll => {
                        let c = s.w.ok(ALICE, &cancel_all(M));
                        assert_eq!(c.cancels(), [(s.id, R_USER)], "{what}");
                    }
                    Cancel => {
                        s.w.ok(ALICE, &cancel(s.id));
                    }
                    OthersCancel => {
                        for id in s.others.clone() {
                            let u = s.w.open_order(id).user;
                            s.w.ok(u, &cancel(id));
                        }
                        let price = if back { at } else { d.p(-150) };
                        assert_eq!(s.w.fifo(M, d.open(), price).last(), Some(&s.id));
                    }
                }
                s.w.no_orphans();
            }
        }
    }
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// 8 TP/SL over an order's life
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// Keep, set, remove one, add again, over fills and moves: no leg while it rests, and at the end one
/// pair for all it opened while it carried TP/SL.
#[test]
fn the_legs_come_once_for_all_that_was_opened() {
    for d in DIRS {
        // (steps, total at the end, legs' quantity). A step fills, moves or changes TP/SL.
        #[derive(Clone, Copy, Debug)]
        enum Do {
            Fill(u64),
            Move(i64, u64),
            Tpsl(i64, i64),
            MoveTpsl(i64, u64, i64, i64),
        }
        use Do::*;
        let both = (500, -500);
        for (first, steps, legs) in [
            // Kept through moves.
            (both, vec![Fill(4), Move(-150, 10), Fill(3), Move(-100, 10), Fill(2)], 10),
            (both, vec![Fill(4), Move(-150, 20), Fill(3), Move(-100, 8)], 8),
            // Changed on the way, one trigger only for a while.
            (both, vec![Fill(1), Tpsl(600, 0), Fill(2), MoveTpsl(-120, 12, 0, -700), Fill(3)], 12),
            // Placed without: what had filled is not covered.
            ((0, 0), vec![Fill(4), Tpsl(500, -500), Fill(1)], 6),
            ((0, 0), vec![Fill(4), MoveTpsl(-150, 10, 500, 0), Fill(1), Move(-100, 9)], 5),
            // Removed and added again: from then on.
            (both, vec![Fill(4), Tpsl(0, 0), Fill(2), Tpsl(500, -500), Fill(1)], 4),
            (both, vec![Fill(4), MoveTpsl(-150, 10, 0, 0), MoveTpsl(-100, 10, 0, -400)], 6),
            (both, vec![Fill(4), Tpsl(0, -500), Tpsl(500, 0), Fill(2)], 10),
            // Removed for good.
            (both, vec![Fill(4), Tpsl(0, 0), Fill(2), Move(-150, 10)], 0),
        ] {
            for end in ["fills", "cancelled", "ended by its total", "one leg due"] {
                let mut w = World::new();
                let p = |k: i64| if k == 0 { 0 } else { d.p(k) };
                let c = if first == (0, 0) {
                    w.ok(ALICE, &place(d.open(), d.p(AT), TOTAL, GTC, 0))
                } else {
                    let (tp, sl) = (p(first.0), p(first.1));
                    w.ok(ALICE, &entry_in(M, d.0, d.p(AT), TOTAL, GTC, 0, tp, sl))
                };
                let id = c.id();
                let mut counted = 0; // what it opened while it carried TP/SL
                for step in &steps {
                    let o = w.open_order(id);
                    let a = Args::keep(id, o.price, o.total);
                    match *step {
                        Fill(q) => {
                            w.fill(d, o.price, q);
                            if o.has_tpsl() {
                                counted += q;
                            }
                        }
                        Move(k, total) => drop(w.modify(ALICE, a.price(d.p(k)).total(total))),
                        Tpsl(tp, sl) => drop(w.modify(ALICE, a.tp(p(tp)).sl(p(sl)))),
                        MoveTpsl(k, total, tp, sl) => {
                            drop(w.modify(ALICE, a.price(d.p(k)).total(total).tp(p(tp)).sl(p(sl))))
                        }
                    }
                    let n = w.open_order(id);
                    if !n.has_tpsl() {
                        counted = 0;
                    }
                    assert_eq!(n.opened, counted, "{steps:?} at {step:?}");
                    assert!(w.algos(ALICE).is_empty(), "a leg while the order rests");
                }
                let o = w.open_order(id);
                let a = Args::keep(id, o.price, o.total);
                let qty = match end {
                    "fills" | "one leg due" => {
                        w.fill(d, o.price, o.left());
                        legs
                    }
                    "cancelled" => {
                        w.ok(ALICE, &cancel(id));
                        counted
                    }
                    _ => {
                        w.modify(ALICE, a.total(o.filled));
                        counted
                    }
                };
                let (tp, sl) = leg_ids(id);
                let want = |on: u64| (on != 0 && qty > 0).then_some(qty);
                assert_eq!(w.algo_qty(tp), want(o.tp), "{steps:?}, {end}: take-profit");
                assert_eq!(w.algo_qty(sl), want(o.sl), "{steps:?}, {end}: stop-loss");
                if end == "one leg due" && o.tp != 0 && qty > 0 {
                    w.rest(HOUSE, d.open(), o.tp, 100);
                    let held = w.amount(ALICE).abs();
                    let c = w.tick(o.tp);
                    assert_eq!(c.triggered(), 1);
                    assert_eq!(w.amount(ALICE).abs(), held - qty as i64);
                }
                w.no_orphans();
            }
        }
    }
}

/// What it opened belongs to one life of the position: closed and opened again between two modifies,
/// only the new life's part is covered.
#[test]
fn a_position_that_ended_between_modifies() {
    for d in DIRS {
        let mut s = Scene::new(Cfg { part: true, tpsl: true, ..Cfg::new(d) });
        s.w.rest(HOUSE, d.open(), d.p(-90), 4);
        s.w.take(ALICE, d.close(), d.p(-90), 4); // flat
        assert_eq!(s.w.amount(ALICE), 0);
        s.w.modify(ALICE, s.args().price(d.p(-150)));
        s.w.modify(ALICE, s.args().total(12).tp(d.p(600)));
        // Ended now, nothing it opened is still open.
        let mut now = s.w.clone();
        let c = now.modify(ALICE, s.args().total(1));
        assert_eq!(c.resolutions(), [(s.id, 0, NOTHING_OPEN)]);
        assert!(now.algos(ALICE).is_empty());
        // Going on, it covers what it opens from here.
        s.w.fill(d, s.at(), 3);
        assert_eq!(s.w.open_order(s.id).opened, 3);
        s.w.modify(ALICE, s.args().total(9));
        s.w.fill(d, s.at(), 2);
        assert_eq!(s.w.algos(ALICE).len(), 2);
        assert_eq!(s.w.algo_qty(leg_ids(s.id).0), Some(5));
    }
}

/// A due take-profit does not fire because its order moved: with the mark past it, the filled part
/// has no leg while the order rests, wherever it is moved.
#[test]
fn a_move_does_not_make_a_due_take_profit_fire() {
    for d in DIRS {
        for spot in SPOTS {
            let mut s = Scene::new(Cfg { part: true, tpsl: true, spot, ..Cfg::new(d) });
            s.w.modify(ALICE, s.args().tp(d.p(50)));
            s.w.rest(HOUSE, d.open(), d.p(40), 100);
            s.w.ok(HOUSE, &cancel_all(M));
            for (i, k) in [-150, -100, -120].into_iter().enumerate() {
                let c = s.w.tick(d.p(60 + 10 * i as i64)); // past the take-profit
                assert_eq!(c.triggered(), 0);
                s.w.modify(ALICE, s.args().price(d.p(k)).total(TOTAL + i as u64));
                assert!(s.w.algos(ALICE).is_empty());
                let c = s.w.tick(d.p(60));
                assert_eq!(c.triggered(), 0);
                assert_eq!(s.w.amount(ALICE), PART as i64 * d.sign());
            }
        }
    }
}

/// The caps count the order's own slots as free, in each of the three cases: at 32 conditionals and
/// at 200 orders everything it holds can be moved, exchanged and ended; one more cannot be added.
#[test]
fn the_caps_count_its_own_slots_as_free() {
    for d in DIRS {
        // 16 entries with both triggers: 32.
        let mut w = World::new();
        let entry = |k: i64| entry_in(M, d.open(), d.p(-100 - 10 * k), 10, GTC, 0, d.p(500), d.p(-500));
        let ids = w.bulk((0..16).map(|k| (ALICE, entry(k))));
        w.fill(d, d.p(-100), 4);
        let full = "placeAlgoOrder: too many open conditional orders in this market";
        w.refused(ALICE, &stop(d.close(), d.p(-900), 1), full);
        for (i, &id) in ids.iter().enumerate() {
            let o = w.open_order(id);
            let a = Args::keep(id, o.price, o.total);
            w.modify(ALICE, a.price(d.p(-50)));
            w.modify(ALICE, a.total(12).tp(d.p(600)));
            w.modify(ALICE, a.total(12).sl(d.p(-600)));
            if i == 0 {
                w.clone().modify(ALICE, a.total(4));
                w.clone().modify(ALICE, a.total(3).tp(d.p(610)).sl(d.p(-610)));
            }
        }
        // One slot: the stop-loss for a take-profit, not both.
        let a = Args::keep(ids[3], w.open_order(ids[3]).price, 12);
        w.modify(ALICE, a.sl(0));
        w.ok(ALICE, &stop(d.close(), d.p(-900), 1));
        for a in [a.sl(d.p(-600)), a.sl(d.p(-600)).total(13)] {
            w.refused(ALICE, &a.call(), T_ALGO_CAP);
            w.refused_signed(ALICE, a, T_ALGO_CAP);
        }
        w.modify(ALICE, a.tp(0).sl(d.p(-600)));
        w.modify(ALICE, a.tp(d.p(600)).sl(0).total(13));
        // The part-filled one ends with one trigger more than there is room for.
        let o = w.open_order(ids[0]);
        let a = Args::keep(ids[0], o.price, 4);
        w.modify(ALICE, Args { total: o.total, ..a }.sl(0));
        w.ok(ALICE, &stop(d.close(), d.p(-900), 1));
        w.refused(ALICE, &a.sl(d.p(-600)).call(), T_ALGO_CAP);
        w.modify(ALICE, a.tp(0).sl(d.p(-600)));
        assert_eq!(w.algos(ALICE).len(), 3);

        // 200: 196 plain orders, one with both triggers, one without.
        let mut w = World::new();
        let one = |k: i64| place(d.open(), d.p(-300 - 10 * (k % 20)), 1, GTC, 0);
        w.bulk((0..196).map(|k| (ALICE, one(k))));
        let e = w.rest_entry(ALICE, d.open(), d.p(-100), 10, d.p(500), d.p(-500));
        let plain = w.rest(ALICE, d.open(), d.p(-100), 10);
        w.refused(ALICE, &one(0), P_OPEN_CAP);
        w.fill(d, d.p(-100), 4);
        let a = Args::keep(plain, d.p(-100), 10);
        w.modify(ALICE, a.price(d.p(-110)));
        for bad in [a.price(d.p(-110)).tp(d.p(500)), a.sl(d.p(-500))] {
            w.refused(ALICE, &bad.call(), P_OPEN_CAP);
            w.refused_signed(ALICE, bad, P_OPEN_CAP);
        }
        let a = Args::keep(e, d.p(-100), 10);
        w.modify(ALICE, a.price(d.p(-120)));
        w.modify(ALICE, a.tp(d.p(600)));
        w.modify(ALICE, a.price(d.p(-120)).total(30).tp(0));
        w.modify(ALICE, a.total(4).sl(d.p(-600)));
        assert_eq!(w.algos(ALICE).len(), 1);

        // An order that ends gives its own place too: 199 others, one of them this one's trigger.
        for (others, ok) in [(198, true), (199, false)] {
            let mut w = World::new();
            w.bulk((0..others).map(|k| (ALICE, one(k))));
            let input = entry_in(M, d.open(), d.p(-100), 10, GTC, 0, 0, d.p(-500));
            let Ok(c) = w.attempt(ALICE, &input) else {
                assert_eq!((others, ok), (199, false), "198 + 1 + 1 fit");
                continue;
            };
            w.fill(d, d.p(-100), 4);
            // Two triggers in the place of one trigger and the order.
            w.modify(ALICE, Args::keep(c.id(), 0, 4).tp(d.p(500)));
            assert_eq!(w.algos(ALICE).len(), 2);
        }
    }
}

/// The child of a fired conditional is an ordinary order: it can be moved like any other.
#[test]
fn the_child_of_a_fired_conditional_can_be_moved() {
    for d in DIRS {
        let mut w = World::new();
        w.open(ALICE, d.open(), 10);
        // A stop that rests at a price better than the mark.
        let input = placeAlgoOrderCall {
            algoType: 0,
            marketId: M,
            side: d.close(),
            orderType: 0,
            triggerPrice: d.p(-50),
            price: d.p(40),
            quantity: 6,
            tif: GTC,
            workingType: 0,
            clientAlgoId: FixedBytes::default(),
            flags: RO,
        };
        let id = w.ok(ALICE, &input.abi_encode()).id();
        let a = Args::keep(id, d.p(60), 8);
        w.refused(ALICE, &a.call(), E_NOT_MODIFIABLE);
        assert_eq!(w.tick(d.p(-50)).triggered(), 1);
        assert_eq!(w.open_order(id).left(), 6);
        let c = w.modify(ALICE, a);
        assert!(matches!(c.flow()[..], [Ev::Modified { .. }, Ev::Rested { .. }]));
        w.modify(ALICE, a.price(d.p(40)).total(20)); // cut to the position
        assert_eq!(w.open_order(id).total, 10);
        w.take(HOUSE, d.open(), d.p(40), 50);
        assert_eq!(w.amount(ALICE), 0);
    }
}

/// The other caps a placement has: 10 reduce-only orders, 16 markets. The order's own place in each
/// is free for itself.
#[test]
fn its_own_reduce_only_and_market_slots_are_free() {
    for d in DIRS {
        let mut w = World::new();
        w.open(ALICE, d.close(), 100);
        let mut ids = Vec::new();
        for k in 0..10 {
            ids.push(w.rest_with(ALICE, d.open(), d.p(-100 - 10 * k), 10, GTC, RO));
        }
        let more = place(d.open(), d.p(-300), 1, GTC, RO);
        assert!(w.attempt(ALICE, &more).is_err(), "at the cap");
        for (k, &id) in ids.iter().enumerate() {
            w.modify(ALICE, Args::keep(id, d.p(-300 - 10 * k as i64), 10));
        }

        let mut w = World::new();
        for m in 3..=16 {
            let market = storage::load_market(&mut w.h, M).unwrap().unwrap();
            storage::save_market(&mut w.h, &Market { market_id: m, ..market }).unwrap();
            w.markets.push(m);
        }
        let ids: Vec<Id> = (1..=16)
            .map(|m| w.ok(ALICE, &place_in(m, d.open(), d.p(-100), 5, GTC, 0)).id())
            .collect();
        for &id in &ids {
            w.modify(ALICE, Args::keep(id, d.p(-120), 7));
        }
        assert_eq!(storage::load_user_markets(&mut w.h, ALICE).unwrap().len(), 16);
    }
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// 9 Moves that match
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// `OrderModified`, the TP/SL event, the match with this order as taker, then `OrderRested` for the
/// rest, or nothing for a full fill, whose legs cover all it ever opened.
#[test]
fn a_move_that_crosses() {
    for d in DIRS {
        for cfg in Cfg::all(d, 0, GTC) {
            for total in [7, 9, 10, 15] {
                let mut s = Scene::new(cfg);
                let o = s.w.open_order(s.id);
                let m1 = quote(&mut s, -20, 2);
                let m2 = quote(&mut s, -10, 3);
                quote(&mut s, 10, 50); // out of reach
                let price = MARK;
                let a = s.args().price(price).total(total).tp(d.p(600));
                let house = s.w.amount(HOUSE);
                // Resolved before the match: its own trades do not count.
                let assuming = assuming(&mut s.w, d.open(), price);
                let c = s.w.modify(ALICE, a);
                let left = total - s.filled();
                let (q1, q2) = (left.min(2), left.saturating_sub(2).min(3));
                let (sign, was) = (d.sign(), s.filled());
                let mut want = vec![
                    Ev::Modified { user: ALICE, m: M, id: s.id, price, qty: total, filled: was },
                    attached(&o, s.id, d.p(600), o.sl),
                ];
                let trade = |maker_id, k, qty| Ev::Trade {
                    m: M,
                    taker: ALICE,
                    maker: HOUSE,
                    taker_id: s.id,
                    maker_id,
                    price: d.p(k),
                    qty,
                    side: d.open(),
                    taker_fee: 0,
                    maker_fee: 0,
                };
                let mut held = house;
                for (id, k, q) in [(m1, -20, q1), (m2, -10, q2)] {
                    if q > 0 {
                        want.push(trade(id, k, q));
                        held -= sign * q as i64;
                        // HOUSE sold to the first fill: these add to that position.
                        want.push(Ev::Position { user: HOUSE, m: M, amount: held, closed: 0 });
                    }
                }
                let filled = q1 + q2;
                let now = sign * (was + filled) as i64;
                want.push(Ev::Position { user: ALICE, m: M, amount: now, closed: 0 });
                if filled < left {
                    let qty = left - filled;
                    want.push(Ev::Rested {
                        user: ALICE, m: M, id: s.id, side: d.open(), price, qty, tif: GTC,
                        client: [0; 16], assuming, flags: 0,
                    });
                    assert_eq!(s.w.open_order(s.id).filled, was + filled);
                    assert!(s.w.algos(ALICE).is_empty());
                } else {
                    // Without TP/SL at first, the filled part was not counted.
                    let qty = if cfg.tpsl { total } else { left };
                    want.extend(resolved(&o, s.id, d.p(600), o.sl, qty, ARMED));
                    assert!(!s.w.m.orders.contains_key(&s.id));
                }
                assert_eq!(c.flow(), want, "{cfg:?} to {total}");
                s.w.no_orphans();
            }
        }
    }
}

/// The touch cap is a placement's: 64 orders match, and a 65th that is needed refuses the move (in
/// the matrix). Exactly 64 fill it; a 65th that is not needed does not count.
#[test]
fn a_move_may_match_64_orders() {
    for d in DIRS {
        for (spare, total) in [(0, 64 + PART), (1, 64 + PART), (0, 70 + PART)] {
            let mut s = Scene::new(Cfg { part: true, tpsl: true, ..Cfg::new(d) });
            let one = place(d.close(), d.p(50), 1, GTC, 0);
            s.w.bulk((0..64 + spare).map(|_| (HOUSE, one.clone())));
            let c = s.w.modify(ALICE, s.args().price(d.p(50)).total(total));
            assert_eq!(c.trades().len(), 64);
            let left = total - PART - 64;
            assert_eq!(s.w.m.orders.get(&s.id).map_or(0, |o| o.left()), left);
            assert_eq!(s.w.algos(ALICE).len(), if left == 0 { 2 } else { 0 });
        }
    }
}

/// Each self-trade-prevention mode on a move that fills 2 and then meets ALICE's own order: ended
/// (`OrderExpired` 9, its two quantities over the whole order) or gone on. With nothing filled before
/// her own order, EXPIRE_MAKER goes on and the two others are refused (in the matrix).
#[test]
fn self_trade_prevention_on_a_move() {
    for d in DIRS {
        for mode in [EXPIRE_MAKER, EXPIRE_TAKER, EXPIRE_BOTH] {
            for ro in [0, RO] {
                for first in [0, 2] {
                    for cfg in Cfg::all(d, mode | ro, GTC) {
                        if first == 0 && mode != EXPIRE_MAKER {
                            continue;
                        }
                        let mut s = Scene::new(cfg);
                        let o = s.w.open_order(s.id);
                        if first > 0 {
                            quote(&mut s, 20, first);
                        }
                        let own = s.w.rest(ALICE, d.close(), d.p(30), 3);
                        let behind = quote(&mut s, 40, 1);
                        let c = s.w.modify(ALICE, s.args().price(d.p(50)).total(12));
                        let filled = s.filled() + first;
                        let what = format!("{cfg:?} after {first}");
                        let own_gone = mode != EXPIRE_TAKER;
                        assert_eq!(!s.w.m.orders.contains_key(&own), own_gone, "{what}");
                        let cancels: Vec<_> =
                            c.cancels().into_iter().filter(|c| c.0 == own).collect();
                        assert_eq!(cancels, if own_gone { vec![(own, R_STP)] } else { vec![] });
                        if mode == EXPIRE_MAKER {
                            assert_eq!(c.filled(s.id), first + 1, "{what}");
                            assert!(!s.w.m.orders.contains_key(&behind));
                            let o = s.w.open_order(s.id);
                            assert_eq!((o.filled, o.total), (filled + 1, 12));
                            continue;
                        }
                        let row = Ev::Expired {
                            user: ALICE, m: M, id: s.id, filled, expired: 12 - filled, reason: R_STP,
                        };
                        let flow = c.flow();
                        let at = flow.iter().position(|e| *e == row).unwrap_or_else(|| {
                            panic!("{what}: {flow:#?}")
                        });
                        let mut tail = vec![row];
                        if cfg.tpsl {
                            tail.extend(resolved(&o, s.id, o.tp, o.sl, filled, ARMED));
                        }
                        assert_eq!(flow[at..], tail, "{what}");
                        assert!(!s.w.m.orders.contains_key(&s.id));
                        s.w.no_orphans();
                    }
                }
            }
        }
    }
}

/// The fees of a move are a placement's: the taker rate on what it fills now, the maker rate of now
/// on what it fills after.
#[test]
fn a_move_pays_the_taker_fee_and_takes_the_maker_rate_of_now() {
    for d in DIRS {
        let mut s = Scene::new(Cfg { part: true, tpsl: true, ..Cfg::new(d) });
        quote(&mut s, 0, 2);
        let rates = |maker: i64, taker: u64| {
            setUserFeeRatesCall { user: ALICE, makerFeePpm: maker, takerFeePpm: taker }.abi_encode()
        };
        s.w.ok(ADMIN, &rates(100, 500));
        let c = s.w.modify(ALICE, s.args().price(MARK));
        // 2 · $100 · 500 ppm = $0.10.
        let fee = c.evs.iter().find_map(|e| match e {
            Ev::Trade { taker_fee, .. } => Some(*taker_fee),
            _ => None,
        });
        assert_eq!(fee, Some(100_000));
        s.w.ok(ADMIN, &rates(300, 0));
        // 4 at rest, at the rate of the move: 1 · $100 · 100 ppm.
        let c = s.w.fill(d, MARK, 1);
        let maker = |c: &Call| c.evs.iter().find_map(|e| match e {
            Ev::Trade { maker_fee, .. } => Some(*maker_fee),
            _ => None,
        });
        assert_eq!(maker(&c), Some(10_000));
        s.w.modify(ALICE, s.args().price(MARK).total(11));
        assert_eq!(maker(&s.w.fill(d, MARK, 1)), Some(30_000));
    }
}

/// A reduce-only order that admission cuts below what it asks for, but not below what it had left,
/// moves with the total it got; its own quantity takes no room from it. In a reduce-only market,
/// with a stale price and in liquidation it moves like that too.
#[test]
fn a_reduce_only_order_moves_within_its_capacity() {
    for d in DIRS {
        for (part, asked, others, got) in [
            (false, 30, 0, 30),
            (false, 40, 0, 30),
            (false, 25, 12, 18),
            (false, 12, 20, 10),
            (true, 40, 0, 30),
            (true, 20, 12, 18), // 26 left of the position, 14 free, 4 filled
            (true, 11, 20, 10),
        ] {
            for state in ["normal", "reduce-only", "stale", "in liquidation"] {
                for tif in [GTC, PO] {
                    let mut s = Scene::new(Cfg { part, flags: RO, tif, ..Cfg::new(d) });
                    if others > 0 {
                        s.w.rest_with(ALICE, d.open(), d.p(-300), others, GTC, RO);
                    }
                    match state {
                        "reduce-only" => drop(s.w.ok(ADMIN, &status_call(1))),
                        "stale" => s.w.h.now += 10 * INTERVAL,
                        "in liquidation" => {
                            storage::set_in_liquidation_for_test(&mut s.w.h, ALICE, true).unwrap()
                        }
                        _ => {}
                    }
                    let c = s.w.modify(ALICE, s.args().price(d.p(-120)).total(asked));
                    let row = Ev::Modified {
                        user: ALICE, m: M, id: s.id, price: d.p(-120), qty: got, filled: s.filled(),
                    };
                    assert_eq!(c.flow()[0], row, "{part} {asked} {others}");
                    assert_eq!(s.w.open_order(s.id).total, got);
                }
            }
        }
        // It crosses: it closes, and never more than the position.
        let mut s = Scene::new(Cfg { part: true, flags: RO, ..Cfg::new(d) });
        quote(&mut s, 10, 100);
        s.w.modify(ALICE, s.args().price(d.p(10)).total(100));
        assert_eq!(s.w.amount(ALICE), 0);
        assert!(!s.w.m.orders.contains_key(&s.id));
    }
}

/// A plain order that moves in front of ALICE's reduce-only orders evicts what no longer fits, as a
/// new one does.
#[test]
fn a_move_in_front_of_reduce_only_orders_evicts_them() {
    for d in DIRS {
        let mut w = World::new();
        w.open(ALICE, d.close(), 30);
        let plain = w.rest(ALICE, d.open(), d.p(-300), 15);
        let ro = w.rest_with(ALICE, d.open(), d.p(-200), 20, GTC, RO);
        let c = w.modify(ALICE, Args::keep(plain, d.p(-250), 15));
        assert!(c.cancels().is_empty(), "still behind");
        let c = w.modify(ALICE, Args::keep(plain, d.p(-150), 15));
        assert_eq!(c.cancels(), [(ro, R_OVERTAKEN)]);
        // 10 in front leave room for 20.
        let mut w = World::new();
        w.open(ALICE, d.close(), 30);
        let plain = w.rest(ALICE, d.open(), d.p(-300), 15);
        w.rest_with(ALICE, d.open(), d.p(-200), 20, GTC, RO);
        assert!(w.modify(ALICE, Args::keep(plain, d.p(-150), 10)).cancels().is_empty());
    }
}

/// The basis window gets one sample per call, from the final book: the best quote that leaves and
/// comes back is not a change, and a refused call leaves no sample behind and no scope open.
#[test]
fn one_basis_sample_per_call() {
    for d in DIRS {
        let mut s = Scene::new(Cfg::new(d));
        quote(&mut s, 100, 5);
        let window = |w: &mut World| storage::load_price_basis_window(&mut w.h, M).unwrap();
        let before = window(&mut s.w);
        let mid = |a: u64, b: u64| (a + b) / 2;
        // The best leaves for a worse price: one sample, of the book after.
        let mut w = s.w.clone();
        w.h.now += 1;
        w.modify(ALICE, s.args().price(d.p(-200)));
        let after = window(&mut w);
        let i = before.write_idx as usize;
        assert_eq!(after.count, before.count + 1, "one sample");
        assert_eq!(after.mid_prices[i], mid(d.p(-200), d.p(100)));
        assert_eq!(after.last_mid_price, mid(d.p(-200), d.p(100)));
        // The same best again.
        let mut w = s.w.clone();
        w.h.now += 1;
        w.modify(ALICE, s.args().total(12));
        let after = window(&mut w);
        assert!(after.count <= before.count + 1);
        assert_eq!(after.last_mid_price, mid(d.p(-100), d.p(100)));
        for m in &after.mid_prices[before.count as usize..after.count as usize] {
            assert_eq!(*m, mid(d.p(-100), d.p(100)), "a book in between was sampled");
        }
        // Refused, then a placement in the same block samples as ever.
        let (mut w, mut never) = (s.w.clone(), s.w.clone());
        w.refused(ALICE, &s.args().price(d.p(105)).call(), "placeOrder: price not multiple of tick_size");
        w.refused(ALICE, &s.args().total(MAX_QTY + 1).call(), "placeOrder: quantity exceeds maximum");
        for w in [&mut w, &mut never] {
            w.h.now += 1;
            w.rest(BOB, d.open(), d.p(-50), 1);
        }
        assert_eq!(window(&mut w), window(&mut never));
        assert_eq!(window(&mut w).last_mid_price, mid(d.p(-50), d.p(100)));
    }
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// 10 The oracle: a modify against a cancel and a placement on a copy
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// What section 2 makes of the call.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Case {
    Ends,
    InPlace,
    Moves,
}

impl Args {
    /// The resulting `(take-profit, stop-loss)`.
    fn pair(self, o: &Open) -> (u64, u64) {
        (
            if self.mode & SET_TP != 0 { self.tp } else { o.tp },
            if self.mode & SET_SL != 0 { self.sl } else { o.sl },
        )
    }
}

/// Section 4's stages 2, 4 and 5, from the mirror alone.
fn judge(w: &World, u: Address, a: Args) -> Result<Case, &'static str> {
    if a.total == 0 {
        return Err(E_ZERO);
    }
    if a.mode > 3 {
        return Err(E_MODE);
    }
    if (a.mode & SET_TP == 0 && a.tp != 0) || (a.mode & SET_SL == 0 && a.sl != 0) {
        return Err(E_BIT);
    }
    let Some(o) = w.m.orders.get(&a.id) else {
        return Err(match w.m.algos.get(&a.id) {
            None => E_NOT_FOUND,
            Some(&(owner, _)) if owner != u => E_NOT_OWNER,
            Some(_) => E_NOT_MODIFIABLE,
        });
    };
    if o.user != u {
        return Err(E_NOT_OWNER);
    }
    let same_terms = (a.price, a.total) == (o.price, o.total);
    if same_terms && a.pair(o) == (o.tp, o.sl) {
        return Err(E_NOTHING);
    }
    Ok(if a.total <= o.filled {
        Case::Ends
    } else if same_terms {
        Case::InPlace
    } else {
        Case::Moves
    })
}

impl World {
    fn market(&mut self, m: u64) -> Market {
        storage::load_market(&mut self.h, m).unwrap().unwrap()
    }

    /// `(live conditionals, triggers reserved by other orders than `but`, book orders)`.
    fn load_of(&self, u: Address, m: u64, but: Id) -> (usize, usize, usize) {
        let live = self.m.algos.values().filter(|v| **v == (u, m)).count();
        let mine = || self.m.orders.iter().filter(|(_, o)| (o.user, o.m) == (u, m));
        let reserved =
            mine().filter(|(id, _)| **id != but).map(|(_, o)| o.legs().count_ones() as usize).sum();
        (live, reserved, mine().count())
    }

    /// Section 3 for the pair `(tp, sl)` on the order `o` at its own price: `placeOrderWithTpsl`'s
    /// rules 2 to 5, in their order.
    fn tpsl_refusal(&mut self, id: Id, o: &Open, tp: u64, sl: u64) -> Option<String> {
        if tp == 0 && sl == 0 {
            return None;
        }
        if o.ro() {
            return Some(T_RO.into());
        }
        let market = self.market(o.m);
        for (t, tick, max) in [(tp, T_TP_TICK, T_TP_MAX), (sl, T_SL_TICK, T_SL_MAX)] {
            if t % market.tick_size != 0 {
                return Some(tick.into());
            }
            if t > market.max_price {
                return Some(max.into());
            }
        }
        let d = o.dir();
        // Is `t` past `than` in the take-profit's direction?
        let past = |t: u64, than: u64| if d.0 == BUY { t > than } else { t < than };
        let hot = storage::load_market_hot(&mut self.h, o.m).unwrap();
        let reaches = o.tif != PO
            && if d.0 == BUY {
                hot.best_ask != 0 && o.price >= hot.best_ask
            } else {
                hot.best_bid != 0 && o.price <= hot.best_bid
            };
        if tp != 0 && !past(tp, o.price) {
            return Some(d.e_tp_price());
        }
        if tp != 0 && reaches && !past(tp, market.mark_price) {
            return Some(d.e_tp_mark());
        }
        if sl != 0 && !past(o.price, sl) {
            return Some(d.e_sl_price());
        }
        if sl != 0 && !past(market.mark_price, sl) {
            return Some(d.e_sl_mark());
        }
        self.tpsl_room(id, o, tp, sl, true)
    }

    /// Rule 5. An order that ends (`rests` false) gives its place in the book back.
    fn tpsl_room(&mut self, id: Id, o: &Open, tp: u64, sl: u64, rests: bool) -> Option<String> {
        let n = usize::from(tp != 0) + usize::from(sl != 0);
        let (live, reserved, book) = self.load_of(o.user, o.m, id);
        let book = book - usize::from(!rests);
        if live + reserved + n > 32 {
            return Some(T_ALGO_CAP.into());
        }
        (book + live + reserved + n > 200).then(|| P_OPEN_CAP.into())
    }

    /// Takes the TP/SL off an open order, straight in the store.
    fn strip(&mut self, id: Id) {
        let o = self.m.orders.get_mut(&id).unwrap();
        (o.tp, o.sl, o.opened) = (0, 0, 0);
        let (u, m, side) = (o.user, o.m, o.side);
        let mut rec = storage::load_order(&mut self.h, &id.0).unwrap().unwrap();
        (rec.attached, rec.position_generation) = (AttachedTpsl::default(), 0);
        storage::save_order(&mut self.h, &id.0, &rec).unwrap();
        let mut list = if side == BUY {
            storage::load_buy_orders(&mut self.h, u, m).unwrap()
        } else {
            storage::load_sell_orders(&mut self.h, u, m).unwrap()
        };
        list.iter_mut().find(|e| e.order_id == id.0).unwrap().attached_legs = 0;
        if side == BUY {
            storage::save_buy_orders(&mut self.h, u, m, &list).unwrap();
        } else {
            storage::save_sell_orders(&mut self.h, u, m, &list).unwrap();
        }
        self.h.commit_tx();
    }
}

/// What the oracle expects of a move.
enum Expect {
    /// One of these texts.
    Refused(Vec<String>),
    /// Accepted with this total; the copy, its placement and the id it got there.
    Accepted { total: u64, twin: World, placed: Call, new: Id },
}

/// A move, played on a copy: the order's TP/SL taken off, the order cancelled, its unfilled rest
/// placed as a new order under the new terms. The size rules are judged here, on the total: the
/// copy's market has none.
fn oracle(before: &World, o: &Open, a: Args) -> Expect {
    let one = |t: &str| Expect::Refused(vec![t.to_string()]);
    let mut t = before.clone();
    let market = t.market(o.m);
    t.edit_market(o.m, |m| (m.min_quantity, m.step_size, m.min_notional) = (1, 1, 0));
    if o.has_tpsl() {
        t.strip(a.id);
    }
    t.ok(o.user, &cancel(a.id));
    let nonce = storage::load_user_nonce(&mut t.h, o.user).unwrap();
    let (tp, sl) = a.pair(o);
    let rest = a.total - o.filled;
    let input = if (tp, sl) == (0, 0) {
        let mut c = placeOrderCall::abi_decode(&place_in(o.m, o.side, a.price, rest, o.tif, o.flags)).unwrap();
        c.clientOrderId = FixedBytes::ZERO;
        c.abi_encode()
    } else {
        let input = entry_in(o.m, o.side, a.price, rest, o.tif, o.flags, tp, sl);
        let mut c = placeOrderWithTpslCall::abi_decode(&input).unwrap();
        c.clientOrderId = FixedBytes::ZERO;
        c.abi_encode()
    };
    let got = t.attempt(o.user, &input);
    // The status and the own market's stale price come before the size, the size before the price,
    // the notional after it.
    if let Err(text) = &got {
        if [P_HALTED, P_REDUCE_ONLY, P_STALE].contains(&text.as_str()) {
            return one(text);
        }
    }
    if !o.ro() && a.total < market.min_quantity {
        return one("placeOrder: quantity below minimum");
    }
    if a.total > market.max_quantity {
        return one("placeOrder: quantity exceeds maximum");
    }
    if a.total % market.step_size != 0 {
        return one("placeOrder: quantity not multiple of step_size");
    }
    if let Err(text) = &got {
        if text.contains("price must be") || text.contains("price exceeds") || text.contains("price not") {
            return one(text);
        }
    }
    let p = if o.side == BUY { a.price.min(market.mark_price) } else { a.price.max(market.mark_price) };
    if !o.ro() && p.min(market.max_price) * a.total * (UNIT as u64) < market.min_notional {
        return one("placeOrder: notional below minimum");
    }
    // What a reduce-only order would be cut to: before the match, so before its refusals.
    let cut = o.ro() && {
        let mine = |x: &&Open| (x.user, x.m, x.side) == (o.user, o.m, o.side);
        let far = |p: u64| if o.side == BUY { u64::MAX - p } else { p };
        let others: Vec<&Open> = before
            .m
            .orders
            .iter()
            .filter(|(id, x)| **id != a.id && mine(x))
            .map(|(_, x)| x)
            .collect();
        let edge = others.iter().filter(|x| x.ro()).map(|x| far(x.price)).fold(far(a.price), u64::max);
        let taken: u64 =
            others.iter().filter(|x| x.ro() || far(x.price) <= edge).map(|x| x.left()).sum();
        let room = before.m.amount(o.user, o.m).unsigned_abs().saturating_sub(taken);
        room > 0 && room < rest.min(o.left())
    };
    match got {
        Err(text) if cut => Expect::Refused(vec![E_RO_CAPACITY.into(), text]),
        Err(text) => one(&text),
        Ok(_) if cut => one(E_RO_CAPACITY),
        Ok(placed) => {
            let new = placed.id();
            let accepted = placed.evs.iter().find_map(|e| match *e {
                Ev::Placed { id, qty, .. } if id == new => Some(qty),
                _ => None,
            });
            let ended_at_own = placed.evs.iter().any(|e| {
                matches!(*e, Ev::Expired { id, filled: 0, reason: R_STP, .. } if id == new)
            });
            if ended_at_own {
                return one(E_OWN);
            }
            // The copy as it was but for the match: its nonce, its market's size rules.
            storage::save_user_nonce(&mut t.h, o.user, nonce).unwrap();
            t.edit_market(o.m, |m| {
                (m.min_quantity, m.step_size, m.min_notional) =
                    (market.min_quantity, market.step_size, market.min_notional)
            });
            Expect::Accepted { total: o.filled + accepted.unwrap(), twin: t, placed, new }
        }
    }
}

/// `new` replaced by `id` wherever its 32 bytes appear.
fn renamed(bytes: &[u8], new: Id, id: Id) -> Vec<u8> {
    let mut out = bytes.to_vec();
    let mut i = 0;
    while i + 32 <= out.len() {
        if out[i..i + 32] == new.0 {
            out[i..i + 32].copy_from_slice(&id.0);
            i += 32;
        } else {
            i += 1;
        }
    }
    out
}

/// An accepted move against the oracle's placement: the same rows after its first ones, and the same
/// store but for the order's own record, the ids left in the levels and the samples the copy took of
/// the book between its two calls.
fn same_as_placed(
    before: &World,
    w: &World,
    c: &Call,
    o: &Open,
    a: Args,
    x: (u64, World, Call, Id),
) {
    let (total, twin, placed, new) = x;
    let id = a.id;
    let (tp, sl) = a.pair(o);
    let mut head = vec![Ev::Modified {
        user: o.user, m: o.m, id, price: a.price, qty: total, filled: o.filled,
    }];
    if (tp, sl) != (o.tp, o.sl) {
        head.push(if (tp, sl) == (0, 0) { removed(o, id) } else { attached(o, id, tp, sl) });
    }
    assert_eq!(c.evs[..head.len()], head, "{o:?} {a:?}");
    let (t, s) = leg_ids(id);
    let (nt, ns) = leg_ids(new);
    // The rest, without the end of this order, whose quantities count what came before the call.
    let own = |e: &Ev| match *e {
        Ev::Expired { id: x, .. } | Ev::Resolved { id: x, .. } | Ev::AlgoPlaced { id: x, .. } => {
            [id, new, t, s, nt, ns].contains(&x)
        }
        _ => false,
    };
    let rows = |c: &Call, skip: usize| -> Vec<(Vec<B256>, Vec<u8>)> {
        c.evs
            .iter()
            .zip(&c.logs)
            .skip(skip)
            .filter(|(e, _)| !own(e))
            .map(|(_, l)| {
                let topics =
                    l.data.topics().iter().map(|t| if t.0 == new.0 { B256::new(id.0) } else { *t });
                (topics.collect(), renamed(&l.data.data, new, id))
            })
            .collect()
    };
    let placed_head = 1 + usize::from((tp, sl) != (0, 0));
    assert_eq!(rows(c, head.len()), rows(&placed, placed_head), "{o:?} {a:?}\n{:#?}\n{:#?}", c.evs, placed.evs);

    // One sample of the mid at most, of the book the call leaves and never of one in between. (The
    // copy sampled the book without the order.)
    let window = |h: &InMemoryHost| {
        storage::load_price_basis_window(&mut h.clone(), o.m).unwrap()
    };
    let (was, got) = (window(&before.h), window(&w.h));
    let n = got.mid_prices.len();
    let samples = (usize::from(got.write_idx) + n - usize::from(was.write_idx)) % n;
    assert!(samples <= 1, "{samples} samples");
    if samples == 1 {
        let hot = storage::load_market_hot(&mut w.h.clone(), o.m).unwrap();
        let mid = match (hot.best_bid, hot.best_ask) {
            (0, one) | (one, 0) => one,
            (bid, ask) => (bid + ask) / 2,
        };
        assert_eq!((got.last_mid_price, got.last_sample_ts), (mid, w.now()), "{o:?} {a:?}");
    }

    let lives = w.m.orders.get(&id);
    assert_eq!(lives.is_some(), twin.m.orders.contains_key(&new));
    if let Some(n) = lives {
        let p = &twin.m.orders[&new];
        assert_eq!((n.price, n.total, n.left(), n.tp, n.sl), (p.price, total, p.left(), tp, sl));
        assert_eq!((n.side, n.tif, n.flags), (o.side, o.tif, o.flags));
        assert_eq!((p.side, p.tif, p.flags), (o.side, o.tif, o.flags));
    }
    let legs_differ = lives.is_none() && (tp, sl) != (0, 0);
    let skipped = |k: &B256| {
        let p: &[u8] = &k.0[..4];
        [b"bidl", b"askl", b"bswn"].iter().any(|x| p == &x[..])
            || [id, new, t, s, nt, ns].iter().any(|x| k.0 == x.0)
            || legs_differ
                && [b"ualg", b"aupp", b"adnp", b"aupl", b"adnl"].iter().any(|x| p == &x[..])
    };
    let store = |w: &World, name: bool| -> Store {
        let all = dump(&w.h).into_iter().filter(|(k, _)| !skipped(k));
        if name {
            all.map(|(k, v)| (k, renamed(&v, new, id))).collect()
        } else {
            all.collect()
        }
    };
    let (got, want) = (store(w, false), store(&twin, true));
    for (k, v) in &want {
        assert_eq!(got.get(k), Some(v), "{o:?} {a:?}: {:?}", String::from_utf8_lossy(&k.0[..4]));
    }
    assert_eq!(got.len(), want.len());
}

/// One modify by `u` in any state, against the rules: refused with the expected text and no trace,
/// or accepted with exactly the expected effect. Returns the case it was, and the call.
fn modify_and_judge(w: &mut World, u: Address, a: Args, signed: bool) -> Result<(Case, Call), String> {
    w.salt += 1;
    let (caller, input) = if signed {
        (HOUSE, a.signed(u, w.now(), w.salt))
    } else {
        (u, a.call())
    };
    let refused = |w: &mut World, texts: &[String]| -> Result<(Case, Call), String> {
        let text = {
            let mut probe = w.clone();
            let out = probe.raw(caller, &input);
            let evs: Vec<Ev> = probe.h.logs.iter().map(decode).collect();
            assert!(out.reverted, "expected one of {texts:?} for {a:?}: {evs:#?}");
            reason(&out.bytes)
        };
        assert!(texts.contains(&text), "`{text}`, expected {texts:?} for {a:?}");
        w.refusal(caller, &input, &text, signed && ![E_ZERO, E_MODE, E_BIT].contains(&text.as_str()));
        Err(text)
    };
    let case = match judge(w, u, a) {
        Ok(case) => case,
        Err(text) => return refused(w, &[text.to_string()]),
    };
    let o = w.open_order(a.id);
    let (tp, sl) = a.pair(&o);
    let changed = (tp, sl) != (o.tp, o.sl);
    let before = w.clone();
    match case {
        Case::Ends => {
            if o.ro() && (a.tp != 0 || a.sl != 0) {
                return refused(w, &[T_RO.to_string()]);
            }
            // Only the triggers this call sets are judged, and only if legs will be created.
            let legs = if o.has_tpsl() {
                legs_for(&o, w.m.amount(o.user, o.m), w.m.life(o.user, o.m))
            } else {
                0
            };
            let market = w.market(o.m);
            let (ntp, nsl) = (a.tp, a.sl);
            if legs > 0 {
                let d = o.dir();
                let past = |t: u64, than: u64| if d.0 == BUY { t > than } else { t < than };
                let mark = market.mark_price;
                let mut bad = None;
                if ntp != 0 && ntp % market.tick_size != 0 {
                    bad = Some(T_TP_TICK.to_string());
                } else if ntp > market.max_price {
                    bad = Some(T_TP_MAX.into());
                } else if nsl % market.tick_size != 0 {
                    bad = Some(T_SL_TICK.into());
                } else if nsl > market.max_price {
                    bad = Some(T_SL_MAX.into());
                } else if ntp != 0 && !past(ntp, mark) {
                    bad = Some(d.e_tp_mark());
                } else if nsl != 0 && !past(mark, nsl) {
                    bad = Some(d.e_sl_mark());
                } else if changed {
                    bad = w.tpsl_room(a.id, &o, tp, sl, false);
                }
                if let Some(text) = bad {
                    return refused(w, &[text]);
                }
            }
            let c = w.ok(caller, &input);
            // As a cancel of the order carrying the new pair.
            let mut t = before;
            let mut rec = storage::load_order(&mut t.h, &a.id.0).unwrap().unwrap();
            let opened = if o.has_tpsl() && (tp, sl) != (0, 0) { rec.attached.opened } else { 0 };
            rec.attached = AttachedTpsl { tp, sl, opened };
            storage::save_order(&mut t.h, &a.id.0, &rec).unwrap();
            let m = t.m.orders.get_mut(&a.id).unwrap();
            (m.tp, m.sl, m.opened) = (tp, sl, opened);
            // Its list entry mirrors the pair; the cancel removes it.
            let x = t.ok(u, &cancel(a.id));
            let skip = usize::from(changed);
            if changed {
                let row = if (tp, sl) == (0, 0) { removed(&o, a.id) } else { attached(&o, a.id, tp, sl) };
                assert_eq!(c.evs[0], row);
            }
            assert_eq!(c.logs[skip..], x.logs[..], "the rows of a cancel: {a:?}");
            assert!(dump(&w.h) == dump(&t.h), "the store after a cancel: {a:?}");
            Ok((case, c))
        }
        Case::InPlace => {
            let status = {
                let market = w.market(o.m);
                storage::effective_trading_status(&mut w.h, &market).unwrap() as u8
            };
            if status == 2 {
                let mut texts = vec![E_HALTED.to_string()];
                texts.extend(w.tpsl_refusal(a.id, &o, tp, sl)); // the order of the two is not stated
                return refused(w, &texts);
            }
            if let Some(text) = w.tpsl_refusal(a.id, &o, tp, sl) {
                return refused(w, &[text]);
            }
            let fifo = w.fifo(o.m, o.side, o.price);
            let c = w.ok(caller, &input);
            let row = if (tp, sl) == (0, 0) { removed(&o, a.id) } else { attached(&o, a.id, tp, sl) };
            assert_eq!(c.evs, [row]);
            assert_eq!(w.fifo(o.m, o.side, o.price), fifo, "its place in the queue");
            let keep = before.m.levels.clone();
            assert_eq!(w.m.levels, keep);
            Ok((case, c))
        }
        Case::Moves => match oracle(&before, &o, a) {
            Expect::Refused(texts) => refused(w, &texts),
            Expect::Accepted { total, twin, placed, new } => {
                let c = w.ok(caller, &input);
                same_as_placed(&before, w, &c, &o, a, (total, twin, placed, new));
                Ok((case, c))
            }
        },
    }
}

/// The oracle over the scenes of the matrix and a grid of terms: every price around the opposite
/// quotes, every total from 1 on, with each TP/SL change.
#[test]
fn moves_are_placements_of_the_rest() {
    let threads: Vec<_> = DIRS
        .into_iter()
        .flat_map(|d| [0, EXPIRE_TAKER, EXPIRE_BOTH, RO, RO | EXPIRE_TAKER].map(|f| (d, f)))
        .map(|(d, flags)| std::thread::spawn(move || grid(d, flags)))
        .collect();
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    for t in threads {
        for (k, n) in t.join().unwrap() {
            *seen.entry(k).or_default() += n;
        }
    }
    for k in ["Ends", "InPlace", "Moves", E_OWN, E_NOTHING, E_RO_CAPACITY, P_POST_ONLY, T_RO] {
        assert!(seen.get(k).is_some_and(|&n| n > 20), "`{k}`: {seen:#?}");
    }
}

fn grid(d: Dir, flags: u8) -> BTreeMap<String, usize> {
    crate::margin::margin_type::test_gate::isolated_by_default();
    let mut seen = BTreeMap::new();
    for tif in [GTC, PO] {
        for cfg in Cfg::all(d, flags, tif) {
            let mut s = Scene::new(cfg);
            // Alone, the first order the other way is ALICE's own.
            if cfg.spot != Spot::Alone {
                quote(&mut s, 20, 2);
            }
            s.w.rest(ALICE, d.close(), d.p(30), 3);
            quote(&mut s, 40, 4);
            s.w.rest(ALICE, d.open(), d.p(-120), 24);
            s.w.edit_market(M, |m| m.min_quantity = 3);
            for k in [-130, -120, -110, AT, -50, 20, 30, 40, 50] {
                for total in [1, 2, 4, 5, 6, 10, 11, 40] {
                    for (mode, tp, sl) in
                        [(KEEP, 0, 0), (SET_TP, 45, 0), (SET, 0, 0), (SET, 600, -600), (SET_SL, 0, 10)]
                    {
                        let p = |k: i64| if k == 0 { 0 } else { d.p(k / 10 * 10) };
                        if mode != KEEP && (total % 2 == 0) != (k % 20 == 0) {
                            continue; // half of the grid for the changes
                        }
                        let a = Args { mode, tp: p(tp), sl: p(sl), ..s.args() }.price(d.p(k)).total(total);
                        let got = modify_and_judge(&mut s.w.clone(), ALICE, a, false);
                        let key = got.map_or_else(|text| text, |(case, _)| format!("{case:?}"));
                        *seen.entry(key).or_default() += 1;
                    }
                }
            }
        }
    }
    seen
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// 11 Seeded random runs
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

struct Run {
    w: World,
    r: Rng,
    /// The accounts that trade: isolated and cross ones, and a sub-account.
    traders: Vec<Address>,
    seen: BTreeMap<String, usize>,
    /// Every id ever placed, live or not.
    ids: Vec<Id>,
}

impl Run {
    /// `poor`: wallets of a few thousand dollars, so that margin refuses, covers and liquidates.
    fn new(seed: u64, poor: bool) -> Run {
        crate::margin::margin_type::test_gate::isolated_by_default();
        let mut w = World::with(|m| {
            m.min_quantity = 2;
            m.min_notional = 250_000_000; // $250
            m.taker_fee_ppm = 400;
            m.maker_fee_ppm = 100;
            m.tiers = tiers(&[(0, 20)], 0);
            m.liquidation_fee_rate_bps = 50;
            m.price_band_bps = 1_000;
            if seed % 4 >= 2 {
                m.funding_interval = 60;
                m.interest_rate = 3_000;
            }
        });
        w.funding = seed % 4 >= 2;
        let sub = w.sub_of(BOB, "s");
        let traders = vec![ALICE, BOB, CAROL, HOUSE, sub];
        for (i, &u) in traders.iter().enumerate() {
            if u == sub {
                let register = registerApiKeyCall {
                    keyId: 1,
                    pubkey: key(u).verifying_key().to_bytes().into(),
                    expiry: 0,
                };
                w.ok(u, &register.abi_encode());
            }
            for m in [M, M2] {
                if u == CAROL || u == HOUSE && m == M2 {
                    w.ok(u, &setMarginTypeCall { marketId: m, marginType: 0 }.abi_encode());
                }
                let leverage = [3, 10, 5, 2, 20][i];
                w.ok(u, &setLeverageCall { marketId: m, leverage }.abi_encode());
            }
            if poor {
                w.set_wallet(u, 600_000_000 * (1 + i as i64)); // $600 to $3,000
            }
        }
        Run { w, r: Rng(seed), traders, seen: BTreeMap::new(), ids: Vec::new() }
    }

    fn note(&mut self, what: impl Into<String>) {
        *self.seen.entry(what.into()).or_default() += 1;
    }

    /// A call whose refusal is as good as its success.
    fn call(&mut self, what: &str, u: Address, input: &[u8]) -> Option<Call> {
        let got = self.w.attempt(u, input);
        self.note(format!("{what}: {}", if got.is_ok() { "ok" } else { "refused" }));
        let c = got.ok()?;
        self.note_rows(&c);
        Some(c)
    }

    fn note_rows(&mut self, c: &Call) {
        for e in &c.evs {
            match *e {
                Ev::Placed { id, .. } => self.ids.push(id),
                Ev::Cancelled { reason, .. } => self.note(format!("cancelled {reason}")),
                Ev::Expired { reason, .. } => self.note(format!("expired {reason}")),
                Ev::Resolved { outcome, .. } => self.note(format!("resolved {outcome}")),
                Ev::Triggered { .. } => self.note("triggered"),
                Ev::Liquidated(_) => self.note("liquidated"),
                Ev::Funding(_) => self.note("funding"),
                _ => {}
            }
        }
    }

    /// A price up to `reach` ticks from the mark.
    fn price(&mut self, m: u64, reach: u64) -> u64 {
        let mark = self.w.mark(m) / TICK;
        (mark + self.r.below(2 * reach + 1)).saturating_sub(reach).max(1) * TICK
    }

    /// Triggers on the right side of `price` and the mark, mostly.
    fn triggers(&mut self, m: u64, side: u8, price: u64) -> (u64, u64) {
        let mark = self.w.mark(m);
        let (hi, lo) = (price.max(mark), price.min(mark));
        let mut far = || (1 + self.r.below(40)) * TICK;
        let (up, down) = (hi + far(), lo.saturating_sub(far()).max(TICK));
        let (mut tp, mut sl) = if side == BUY { (up, down) } else { (down, up) };
        match self.r.below(12) {
            0..=2 => sl = 0,
            3..=5 => tp = 0,
            6 => tp = self.price(m, 30),
            7 => sl = self.price(m, 30),
            8 => tp += 3,
            _ => {}
        }
        (tp, sl)
    }

    fn flags(&mut self) -> u8 {
        self.r.pick(&[EXPIRE_MAKER, EXPIRE_MAKER, EXPIRE_TAKER, EXPIRE_BOTH])
    }

    fn modify(&mut self) {
        let live: Vec<Id> = self.w.m.orders.keys().copied().collect();
        let any_id = [NO_ID].into_iter().chain(self.ids.iter().copied()).collect::<Vec<_>>();
        let id = if live.is_empty() || self.r.one_in(25) {
            self.r.pick(&any_id)
        } else {
            // The part-filled ones half of the time, and the reduce-only ones.
            let ro: Vec<Id> = live.iter().copied().filter(|i| self.w.m.orders[i].ro()).collect();
            let part: Vec<Id> =
                live.iter().copied().filter(|i| self.w.m.orders[i].filled > 0).collect();
            if !ro.is_empty() && self.r.one_in(4) {
                self.r.pick(&ro)
            } else if part.is_empty() || self.r.one_in(2) {
                self.r.pick(&live)
            } else {
                self.r.pick(&part)
            }
        };
        let o = self.w.m.orders.get(&id).cloned();
        let mut u = o.as_ref().map_or(ALICE, |o| o.user);
        if self.r.one_in(40) {
            u = self.r.pick(&self.traders.clone());
        }
        let (m, side, price, total, filled) =
            o.as_ref().map_or((M, BUY, MARK, 5, 1), |o| (o.m, o.side, o.price, o.total, o.filled));
        let mut a = Args::keep(id, price, total);
        if o.as_ref().is_some_and(|o| o.ro()) && self.r.one_in(3) {
            a.price = self.price(m, 40);
            a.total = total + self.r.below(10);
        } else if !self.r.one_in(3) {
            a.price = match self.r.below(20) {
                0 => self.price(m, 130),
                1 => price + 3,
                _ => self.price(m, 12),
            };
        }
        if !self.r.one_in(3) {
            a.total = match self.r.below(20) {
                0 => self.r.below(filled + 1),
                1..=2 => self.r.below(filled + 1).max(1),
                3..=5 => filled + 1,
                6 => MAX_QTY + self.r.below(3),
                _ => filled + 1 + self.r.below(20),
            };
        }
        if self.r.one_in(3) {
            let (tp, sl) = self.triggers(m, side, a.price);
            a = match self.r.below(8) {
                0 => a.tp(0),
                1 => a.sl(0),
                2 => a.tp(0).sl(0),
                3 => a.tp(tp),
                4 => a.sl(sl),
                5 if self.r.one_in(4) => Args { mode: self.r.below(6) as u8, tp, sl, ..a },
                _ => a.tp(tp).sl(sl),
            };
        }
        // A sub-account's own key, or its master.
        let signed = self.r.one_in(3);
        let part = if filled > 0 { "part" } else { "unfilled" };
        match modify_and_judge(&mut self.w, u, a, signed) {
            Ok((case, c)) => {
                self.note(format!("modify {part}: {case:?}"));
                if case == Case::Moves && !c.trades().is_empty() {
                    self.note(format!("modify {part}: matches"));
                }
                self.note_rows(&c);
            }
            Err(text) => self.note(format!("modify: {text}")),
        }
    }

    fn step(&mut self) {
        let u = self.r.pick(&self.traders.clone());
        let m = if self.r.one_in(5) { M2 } else { M };
        let side = self.r.below(2) as u8;
        let qty = 2 + self.r.below(14);
        // A thin book is filled up first.
        let kind = if self.w.m.orders.len() < 10 && self.r.one_in(2) {
            45 + self.r.below(20)
        } else {
            self.r.below(100)
        };
        match kind {
            0..=44 => self.modify(),
            45..=54 => {
                let price = self.price(m, 12);
                let tif = self.r.pick(&[GTC, GTC, GTC, PO]);
                let flags = self.flags();
                self.call("rest", u, &place_in(m, side, price, qty, tif, flags));
            }
            55..=64 => {
                let price = self.price(m, 12);
                let (tp, sl) = self.triggers(m, side, price);
                let flags = self.flags();
                self.call("entry", u, &entry_in(m, side, price, qty, GTC, flags, tp, sl));
            }
            65..=72 => {
                let price = self.price(m, 14);
                let flags = self.flags();
                self.call("take", u, &place_in(m, side, price, qty, IOC, flags));
            }
            73..=78 => {
                // On the closing side of what the account holds.
                let held = self.w.m.amount(u, m);
                let side = if held > 0 { SELL } else { BUY };
                let (price, flags) = (self.price(m, 12), RO | self.flags());
                let tif = self.r.pick(&[GTC, GTC, PO]);
                self.call("reduce-only", u, &place_in(m, side, price, qty, tif, flags));
            }
            79..=81 => {
                let held = self.w.m.amount(u, m);
                let side = if held > 0 { SELL } else { BUY };
                let kind = self.r.pick(&[STOP_MARKET, TAKE_PROFIT_MARKET]);
                let trigger = self.price(m, 40);
                self.call("conditional", u, &algo_in(m, kind, side, trigger, qty, RO));
            }
            82..=85 => {
                let live: Vec<Id> = self.w.m.orders.keys().copied().collect();
                if !live.is_empty() {
                    let id = self.r.pick(&live);
                    let owner = self.w.m.orders[&id].user;
                    self.call("cancel", owner, &cancel(id));
                }
            }
            86 => {
                let mine: Vec<FixedBytes<32>> = self
                    .w.m.orders.iter().filter(|(_, o)| o.user == u).map(|(id, _)| (*id).into()).take(3).collect();
                let price = self.price(m, 12);
                let item = |side, price| PlaceItem {
                    marketId: m, side, price, quantity: qty, orderType: LIMIT, tif: GTC,
                    clientOrderId: FixedBytes::ZERO, flags: 0,
                };
                let input = if self.r.one_in(2) {
                    batchCancelOrdersCall { orderIds: mine }.abi_encode()
                } else {
                    modifyOrdersCall {
                        mode: 1,
                        cancelOrderIds: mine,
                        newOrders: vec![item(side, price), item(1 - side, price)],
                    }
                    .abi_encode()
                };
                self.call("lists", u, &input);
            }
            87 => drop(self.call("cancel all", u, &cancel_all(m))),
            88..=93 => {
                let ms: &[u64] = if self.r.one_in(2) { &[M] } else { &[M, M2] };
                let index = match self.r.below(12) {
                    0 => self.w.mark(M) * 88 / 100 / TICK * TICK, // past the band
                    1 => self.w.mark(M) * 113 / 100 / TICK * TICK,
                    2 => self.price(M, 60),
                    _ => self.price(M, 6),
                }
                .clamp(4_000, 25_000);
                let last = storage::load_index_price_state(&mut self.w.h, M).unwrap().timestamp;
                self.w.h.now = (last + INTERVAL).max(self.w.h.now);
                let ts = self.w.h.now;
                let input = if ms.len() == 1 {
                    updateIndexPriceCall { marketId: M, indexPrice: index, timestamp: ts }.abi_encode()
                } else {
                    updateIndexPricesCall {
                        marketIds: ms.to_vec(), indexPrices: vec![index; 2], timestamp: ts,
                    }
                    .abi_encode()
                };
                self.call("push", ADMIN, &input);
            }
            94 => drop(self.call("drain", u, &drainDeferredWorkCall { marketId: M }.abi_encode())),
            95 => {
                // Off for a few calls.
                let status = self.r.pick(&[1, 2]);
                self.call("status", ADMIN, &status_call(status));
                for _ in 0..3 {
                    self.modify();
                }
                if status == 2 && self.r.one_in(2) {
                    let input = cancelMarketOrdersCall { marketId: M }.abi_encode();
                    self.call("cancel market", ADMIN, &input);
                }
                self.call("status", ADMIN, &status_call(0));
            }
            96 => {
                self.w.h.now += 8 * INTERVAL; // stale
                for _ in 0..2 {
                    self.modify();
                }
                let index = self.w.mark(M);
                let ts = self.w.now();
                let push = updateIndexPriceCall { marketId: M, indexPrice: index, timestamp: ts };
                self.call("push", ADMIN, &push.abi_encode());
            }
            97 => {
                let call = setUserFeeRatesCall {
                    user: u, makerFeePpm: self.r.below(300) as i64, takerFeePpm: 300 + self.r.below(300),
                };
                self.call("fees", ADMIN, &call.abi_encode());
            }
            _ => self.w.block(),
        }
        if self.r.one_in(12) {
            self.w.block();
        }
    }
}

fn random_run(seed: u64, steps: usize, poor: bool) -> BTreeMap<String, usize> {
    let mut run = Run::new(seed, poor);
    for i in 0..steps {
        let step = std::panic::AssertUnwindSafe(|| run.step());
        if let Err(e) = std::panic::catch_unwind(step) {
            eprintln!("seed {seed}, step {i}, poor {poor}");
            std::panic::resume_unwind(e);
        }
    }
    run.w.no_orphans();
    run.seen
}

fn random_runs(seeds: std::ops::Range<u64>, steps: usize) -> BTreeMap<String, usize> {
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    let threads: Vec<_> = seeds
        .map(|seed| std::thread::spawn(move || random_run(seed, steps, seed % 2 == 1)))
        .collect();
    for t in threads {
        for (k, n) in t.join().unwrap() {
            *seen.entry(k).or_default() += n;
        }
    }
    seen
}

const E_RO_CAPACITY_KEY: &str =
    "modify: modifyOrder: reduce-only capacity is smaller than the order";

/// Isolated, cross and sub-accounts; modifies mixed with trades, own-order meetings, reduce-only
/// orders, TP/SL, conditionals, single and batched pushes, drains, cancels of every kind, halts,
/// stale prices and block boundaries. Every modify is judged by [`modify_and_judge`], every call by
/// [`World::attempt`].
#[test]
fn random_runs_obey_the_model() {
    let seen = random_runs(0..16, 500);
    for (k, least) in [
        ("modify unfilled: Moves", 300),
        ("modify part: Moves", 100),
        ("modify unfilled: matches", 30),
        ("modify part: matches", 10),
        ("modify part: Ends", 20),
        ("modify unfilled: InPlace", 20),
        ("modify part: InPlace", 5),
        ("triggered", 10),
        ("funding", 20),
        ("liquidated", 3),
        (E_RO_CAPACITY_KEY, 1),
        ("cancelled 4", 10),
        ("cancelled 9", 10),
        ("cancelled 13", 3),
        ("expired 9", 3),
        ("resolved 0", 20),
        ("resolved 4", 5),
    ] {
        assert!(seen.get(k).is_some_and(|&n| n >= least), "`{k}` < {least}: {seen:#?}");
    }
}

/// Longer runs over more seeds.
#[test]
#[ignore = "minutes; run it on a change of the placement, the match or the book"]
fn random_runs_obey_the_model_at_length() {
    for batch in 0..8 {
        random_runs(100 + 16 * batch..116 + 16 * batch, 2_500);
    }
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// 12 Faults (section 6): what the witness is told, and what a failure leaves
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// The refusals that decide before the order is taken out declare nothing; the ones the placement
/// decides after it declare all of its writes ([`World::no_trace`] holds every refusal of this file
/// to the exact number). Both kinds exist.
#[test]
fn a_refused_placement_declares_the_writes_of_the_take_out() {
    for d in DIRS {
        for cfg in Cfg::all(d, 0, GTC) {
            let mut s = Scene::new(cfg);
            let declared = |w: &mut World, a: Args| {
                let out = w.raw(ALICE, &a.call());
                assert!(out.reverted);
                storage::declared_rollback(&mut w.h)
            };
            let a = s.args();
            assert_eq!(declared(&mut s.w, a), 0);
            assert_eq!(declared(&mut s.w, a.tp(3)), 0);
            let n = declared(&mut s.w, a.price(d.p(1_010)).tp(d.p(1_020)));
            assert!(n >= 3, "level, list, position: {n}");
            // Forgotten at the next call.
            s.w.ok(BOB, &place(d.open(), d.p(-300), 1, GTC, 0));
            assert_eq!(storage::declared_rollback(&mut s.w.h), 0);
        }
    }
}

/// An `[INVARIANT]` (a corrupt book) is counted by the witness, whether taking the order out finds it
/// or the placement does: nothing is declared for it, and the call is rolled back. A level that does
/// not list the order is no reason to refuse (`docs/perpdex-v47-level-prune-spec.md`, section 4):
/// the order moves, and the count it leaves is right again.
#[test]
fn a_corrupt_book_is_not_declared() {
    let _lock = crate::trading::tests::lock_tripwire_counter();
    let _counted = crate::call::allow_backstop();
    for d in DIRS {
        let s = Scene::new(Cfg { spot: Spot::Queue, ..Cfg::new(d) });
        let run = |w: &mut World, a: Args| {
            w.h.commit_tx();
            let (store, (writes, sticky)) = (dump(&w.h), w.writes());
            let out = w.raw(ALICE, &a.call());
            assert!(out.reverted);
            let text = reason(&out.bytes);
            assert!(text.starts_with("[INVARIANT]"), "{text}");
            let now = w.writes();
            assert_eq!(now.1, sticky);
            assert_eq!(storage::declared_rollback(&mut w.h), 0, "{text}");
            assert!(dump(&w.h) == store, "{text}");
            now.0 - writes
        };
        let level = |w: &mut World, side: u8, price: u64, but: Id| {
            let ids: Vec<[u8; 32]> =
                w.fifo(M, side, price).into_iter().filter(|&i| i != but).map(|i| i.0).collect();
            let count = w.m.levels[&(M, side, price)].len() as u64;
            if side == BUY {
                storage::save_bid_level(&mut w.h, M, price, count, &ids).unwrap();
            } else {
                storage::save_ask_level(&mut w.h, M, price, count, &ids).unwrap();
            }
        };
        // Its own level does not list it.
        let mut w = s.w.clone();
        level(&mut w, d.open(), s.at(), s.id);
        {
            let _planted = storage::level_check::allow_faults();
            assert!(!w.raw(ALICE, &s.args().price(d.p(-150)).call()).reverted);
        }
        assert_eq!(w.fifo(M, d.open(), s.at()), s.others);
        assert_eq!(w.fifo(M, d.open(), d.p(-150)), [s.id]);
        let count = if d.open() == BUY {
            storage::load_bid_count(&mut w.h, M, s.at()).unwrap()
        } else {
            storage::load_ask_count(&mut w.h, M, s.at()).unwrap()
        };
        assert_eq!(count, s.others.len() as u64);
        let unlist = |w: &mut World, u: Address, side: u8| {
            if side == SELL {
                storage::save_sell_orders(&mut w.h, u, M, &Default::default()).unwrap();
            } else {
                storage::save_buy_orders(&mut w.h, u, M, &Default::default()).unwrap();
            }
        };
        // Its owner's list does not: found after the level was written.
        let mut w = s.w.clone();
        unlist(&mut w, ALICE, d.open());
        let written = run(&mut w, s.args().price(d.p(-150)));
        assert!(written > 0, "the level had been written");
        // A resting order it would match is not in its owner's list.
        let mut s = s;
        quote(&mut s, 20, 3);
        unlist(&mut s.w, HOUSE, d.close());
        let a = s.args().price(d.p(20));
        let written = run(&mut s.w, a);
        assert!(written > 0, "the order had been taken out");
    }
}

/// With the failpoint (`--features fault-inject`): every write of an accepted modify, and of the
/// take-out of a refused one, faulted in turn.
#[cfg(feature = "fault-inject")]
mod faults {
    use super::*;
    use crate::fault::{self, FaultKind, FAULT_REASON};
    use crate::PerpError;

    fn calls(s: &Scene) -> Vec<(&'static str, Args, bool)> {
        let (d, a) = (s.d, s.args());
        let mut v = vec![
            ("moves", a.price(d.p(-150)), true),
            ("same price", a.total(12), true),
            ("fills and rests", a.price(d.p(20)).total(12), true),
            ("fills", a.price(d.p(20)).total(6), true),
            ("fills two levels", a.price(d.p(40)).total(9), true),
            ("refused at the quote", a.price(d.p(1_010)).total(100), false),
            ("refused by its size", a.total(MAX_QTY + 1), false),
        ];
        if s.cfg.flags & RO == 0 {
            v.push(("in place", a.tp(d.p(700)), true));
            v.push(("moves with a trigger", a.price(d.p(-150)).tp(d.p(700)).sl(0), true));
        }
        if s.cfg.part {
            v.push(("ends", a.total(4), true));
        }
        v
    }

    fn scenes(d: Dir) -> Vec<Scene> {
        let mut v = Vec::new();
        for flags in [0, RO] {
            for cfg in Cfg::all(d, flags, GTC) {
                if cfg.spot == Spot::Moved {
                    continue;
                }
                let mut s = Scene::new(cfg);
                quote(&mut s, 20, 3);
                quote(&mut s, 40, 6);
                s.w.block();
                v.push(s);
            }
        }
        v
    }

    /// `Reject` after the `k`-th write: a clean revert, the state as before, and COUNTED — nothing
    /// is declared for it. `Fatal`: the transaction is discarded, the burn included.
    #[test]
    fn a_fault_after_every_write() {
        let _lock = crate::trading::tests::lock_tripwire_counter();
        let _counted = crate::call::allow_backstop();
        let mut swept = 0;
        for d in DIRS {
            for s in scenes(d) {
                for (what, a, accepted) in calls(&s) {
                    // The signed one adds its burn, whatever the scene.
                    let both = s.cfg.spot == Spot::Alone && d == Dir(BUY);
                    for signed in [false, true].into_iter().filter(|x| !x || both) {
                        let input = if signed { a.signed(ALICE, T0, 0) } else { a.call() };
                        let caller = if signed { HOUSE } else { ALICE };
                        let store = dump(&s.w.h);
                        for kind in [FaultKind::Reject, FaultKind::Fatal] {
                            let mut last = 0;
                            for k in 1.. {
                                assert!(k < 500);
                                let mut w = s.w.clone();
                                w.h.commit_tx();
                                w.h.logs.clear();
                                let (writes, sticky) = w.writes();
                                let armed = fault::arm(k, kind);
                                let got = run_perp_dex_call(
                                    &input, GAS, caller, U256::ZERO, false, &mut w.h,
                                );
                                drop(armed);
                                if !fault::take_tripped() {
                                    let out = got.unwrap();
                                    assert_eq!(out.reverted, !accepted, "{what}");
                                    last = k - 1;
                                    break;
                                }
                                let at = format!("{what}, {:?}, signed {signed}, write {k}", s.cfg);
                                if kind == FaultKind::Fatal {
                                    assert!(matches!(got, Err(PerpError::Fatal(_))), "{at}");
                                    w.h.discard_tx();
                                    assert!(dump(&w.h) == store, "{at}");
                                    let again = run_perp_dex_call(
                                        &input, GAS, caller, U256::ZERO, false, &mut w.h,
                                    );
                                    assert_eq!(again.unwrap().reverted, !accepted, "{at}");
                                    continue;
                                }
                                let out = got.unwrap();
                                if !out.reverted {
                                    // The seen log's best-effort GC, before the handler's work.
                                    assert!(signed && accepted && k <= 4, "{at}: swallowed");
                                    continue;
                                }
                                let (now, burned) = w.writes();
                                let (own, declared) = (
                                    now - writes - (burned - sticky),
                                    storage::declared_rollback(&mut w.h),
                                );
                                let text = reason(&out.bytes);
                                if text == FAULT_REASON {
                                    assert_eq!(declared, 0, "{at}");
                                    assert!(own > 0 || signed, "{at}: not counted");
                                } else {
                                    assert!(!accepted && signed && k <= 4, "{at}: {text}");
                                }
                                assert!(w.h.logs.is_empty(), "{at}");
                                assert!(dump(&w.h) == store, "{at}");
                                swept += 1;
                            }
                            assert!(last >= 1 || what == "refused by its size", "{what}");
                        }
                    }
                }
            }
        }
        assert!(swept > 1_000, "{swept}");
    }

    /// A storage error at every read is `Fatal`, never a refusal.
    #[test]
    fn a_fault_at_every_read() {
        for d in DIRS {
            for s in scenes(d) {
                for (what, a, accepted) in calls(&s) {
                    let store = dump(&s.w.h);
                    for k in 1.. {
                        let mut w = s.w.clone();
                        w.h.commit_tx();
                        let armed = fault::arm_read(k);
                        let got =
                            run_perp_dex_call(&a.call(), GAS, ALICE, U256::ZERO, false, &mut w.h);
                        drop(armed);
                        if !fault::take_read_tripped() {
                            assert_eq!(got.unwrap().reverted, !accepted, "{what}");
                            assert!(k > 3);
                            break;
                        }
                        assert!(matches!(got, Err(PerpError::Fatal(_))), "{what}, read {k}");
                        w.h.discard_tx();
                        assert!(dump(&w.h) == store, "{what}, read {k}");
                    }
                }
            }
        }
    }
}

/// Known, and what section 2 says: a reduce-only order that already fills all the room there is
/// cannot grow. Asked to, at its own price, it is cut back to the total it had, which is accepted:
/// nothing about it changes but its place in the queue.
#[test]
fn a_full_reduce_only_order_asked_to_grow_only_loses_its_place() {
    for d in DIRS {
        let mut w = World::new();
        w.open(ALICE, d.close(), 10);
        let id = w.rest_with(ALICE, d.open(), d.p(AT), 10, GTC, RO);
        let bobs = w.rest(BOB, d.open(), d.p(AT), 5);
        assert_eq!(w.fifo(M, d.open(), d.p(AT)), [id, bobs]);
        let before = w.open_order(id);
        let c = w.modify(ALICE, Args::keep(id, d.p(AT), 15));
        let row = Ev::Modified { user: ALICE, m: M, id, price: d.p(AT), qty: 10, filled: 0 };
        assert_eq!(c.flow()[0], row);
        assert_eq!(w.open_order(id), before);
        assert_eq!(w.fifo(M, d.open(), d.p(AT)), [bobs, id]);
    }
}
