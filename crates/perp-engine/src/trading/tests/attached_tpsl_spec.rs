//! **Take-profit / stop-loss attached to an entry (v47), written from the specification**
//! (`docs/perpdex-v47-attached-tpsl-spec.md`, v0.3) by a writer who had read neither the
//! implementation (`trading::attached`) nor its own tests (`trading::tests::attached_tpsl`). Only
//! the mutation pass over the finished suite looked at the code; it sharpened a few tests, added
//! four and changed no expected value. Refusal texts, event shapes and the signed layout come from the ABI
//! docs (`interface.rs`); every number asserted is worked out by hand from the spec's rules, in the
//! comment next to it.
//!
//! Every call goes through the full shell ([`Sim::ok`] / [`Sim::refused`]), so the gas table, the
//! dispatch, the write-then-revert tripwire and the event guards are in the loop.
//!
//! # What every successful call is held to
//!
//! * the event stream ([`Sim::check_stream`]): an `OrderTpslAttached` directly follows its
//!   `OrderPlaced`; each one gets exactly one `OrderTpslResolved`, in the call that ends the entry;
//!   outcome 0 is followed by one `AlgoOrderPlaced` per trigger, the take-profit first, with the
//!   leg shape of §4, and outcomes 1 to 3 carry quantity 0; no `PositionChanged` is separated
//!   from its `AccountBalanceChanged`;
//! * the stored state ([`Sim::check_state`]): an entry with TP/SL is live exactly while its
//!   `OrderTpslAttached` is unresolved, and `getOrderTpsl` answers for exactly those; every id in a
//!   user list or a trigger level has a record of the right kind, every record is listed, and no
//!   level key or price is left without ids; the caps of §4 hold:
//!   `live + reserved ≤ 32`, `book + live + reserved ≤ 200`;
//! * value: `Σ wallet + margin + vQuote` plus the insurance fund does not move by one unit (no test
//!   here charges a fee that leaves the enrolled accounts).
//!
//! A refused call writes nothing, logs nothing and leaves the same world; a refused SIGNED call
//! writes its replay burn and nothing else.
//!
//! # Map
//!
//! §1 of this file: placement refusals (spec §3) · §2: the ends of an entry (§5) · §3: the quantity
//! rule (§4) · §4: capacity (§4) · §5: one cancels the other (§6) · §6: the position's end (§7) ·
//! §7: where the rules meet (§5's sweep, §8) · §8: seeded random runs against a model written here
//! from the spec ([`Model`]).
//!
//! Most scenarios run for both directions ([`DIRS`]); [`Dir::p`] mirrors every price around the
//! mark.

use std::collections::{BTreeMap, BTreeSet};

use alloy_sol_types::{SolCall, SolEvent};
use context::{BlockEnv, CfgEnv, Context, ContextTr, Journal, JournalTr, TxEnv};
use database::InMemoryDB;
use ed25519_dalek::{Signer, SigningKey};
use perp_core::keys::{algo_down_level_key, algo_up_level_key};
use primitives::{address, hardfork::SpecId, keccak256, Address, Bytes, FixedBytes, B256, U256};

use crate::call::PerpOutput;
use crate::host::PerpHost;
use crate::interface::IPerpDex::{
    asSubAccountCall, batchCancelOrdersCall, batchPlaceOrdersCall, cancelAlgoOrderCall,
    cancelAllOrdersCall, cancelMarketOrdersCall, cancelOrderCall, createSubAccountCall,
    drainDeferredWorkCall, getAlgoOrderCall, getAlgoOrderReturn, getOpenAlgoOrdersCall,
    getOrderCall, getOrderTpslCall, internalTransferCall, modifyOrdersCall, placeAlgoOrderCall,
    placeOrderCall, placeOrderWithTpslCall, placeOrderWithTpslSignedCall, registerApiKeyCall,
    registerApiKeyWithPermissionsCall, setLeverageCall, setMarginTypeCall,
    setMarketMinNotionalCall, setMarketStatusCall, setUserFeeRatesCall,
    updateIndexPriceCall, updateMarketCall, AccountBalanceChanged, Adl, AlgoOrderCancelled,
    AlgoOrderPlaced, AlgoOrderReduced, AlgoOrderTriggered, Liquidation, OrderCancelled,
    OrderExpired, OrderPlaced, OrderRested, OrderTpslAttached, OrderTpslResolved, PlaceItem,
    PositionChanged, SweepItemSkipped, Trade,
};
use crate::types::{AccountUpdateReason, MarginTiers, Market, Order, PerpPosition};
use crate::{run_perp_dex_call, storage, PERP_DEX_ADDRESS};

type TestCtx = Context<BlockEnv, TxEnv, CfgEnv, InMemoryDB, Journal<InMemoryDB>, ()>;
type Log = primitives::Log;

/// An order or conditional id. Its own type for a readable `Debug`: the first four bytes.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Id(pub(super) [u8; 32]);

pub(super) const NO_ID: Id = Id([0; 32]);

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

// ═════════════════════════════════════════════════════════════════════════════════════════════
// Constants
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// The owner of the entry under test.
pub(super) const ALICE: Address = address!("1111111111111111111111111111111111111111");
/// Counterparties.
pub(super) const BOB: Address = address!("2222222222222222222222222222222222222222");
pub(super) const CAROL: Address = address!("3333333333333333333333333333333333333333");
pub(super) const DAVE: Address = address!("4444444444444444444444444444444444444444");
/// Admin and oracle.
pub(super) const ADMIN: Address = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");

pub(super) const M: u64 = 1;
/// $100.00 at `price_decimals` 2. The default ±10 % fill band around it is 9_000 ..= 11_000.
pub(super) const MARK: u64 = 10_000;
const TICK: u64 = 10;
pub(super) const MAX_PRICE: u64 = 1_000_000;
/// One contract at price `p` is worth `p · UNIT` quote units (base decimals 0, quote decimals 6).
const UNIT: i64 = 10_000;
/// $1e9: margin interferes only where a test sets the wallet itself.
const WALLET: i64 = 1_000_000_000_000_000;
const GAS: u64 = 30_000_000;
const INTERVAL: u64 = 15;

pub(super) const BUY: u8 = 0;
pub(super) const SELL: u8 = 1;
pub(super) const LIMIT: u8 = 0;
const MKT: u8 = 1;
pub(super) const GTC: u8 = 0;
pub(super) const IOC: u8 = 1;
pub(super) const FOK: u8 = 2;
pub(super) const PO: u8 = 3;

/// `flags`: reduce-only, and the STP modes in bits 3:2.
pub(super) const RO: u8 = 0b0001;
const EXPIRE_TAKER: u8 = 0b0100;
const EXPIRE_BOTH: u8 = 0b1000;

/// `AlgoOrderType`.
const STOP_MARKET: u8 = 1;
const TAKE_PROFIT_MARKET: u8 = 3;
const TRAILING: u8 = 4;

/// `CancelReason`.
pub(super) const R_USER: u8 = 0;
const R_COVER: u8 = 1;
const R_INSOLVENT: u8 = 2;
pub(super) const R_LIQUIDATION: u8 = 3;
const R_BAND: u8 = 4;
pub(super) const R_ADL: u8 = 8;
const R_STP: u8 = 9;
const R_REJECTED: u8 = 10;
pub(super) const R_POSITION_CLOSED: u8 = 11;
const R_FAULTED: u8 = 12;
pub(super) const R_MARKET: u8 = 13;
pub(super) const R_SIBLING: u8 = 14;

/// `OrderTpslResolved.outcome`.
pub(super) const ARMED: u8 = 0;
pub(super) const NOT_FILLED: u8 = 1;
pub(super) const NOTHING_OPEN: u8 = 2;
pub(super) const CLEARED: u8 = 3;

/// The two caps of §4.
const ALGO_CAP: usize = 32;
const OPEN_CAP: usize = 200;
/// §7: conditional ids examined per match.
pub(super) const DEAD_SCANS: usize = 128;

const E_REQUIRED: &str = "placeOrderWithTpsl: a take-profit or stop-loss trigger is required";
const E_RO: &str = "placeOrderWithTpsl: a reduce-only order cannot carry TP/SL";
const E_TP_TICK: &str = "placeOrderWithTpsl: tpTriggerPrice must be a multiple of tickSize";
const E_TP_MAX: &str = "placeOrderWithTpsl: tpTriggerPrice exceeds maxPrice";
const E_SL_TICK: &str = "placeOrderWithTpsl: slTriggerPrice must be a multiple of tickSize";
const E_SL_MAX: &str = "placeOrderWithTpsl: slTriggerPrice exceeds maxPrice";
const E_ALGO_CAP: &str =
    "placeOrderWithTpsl: too many open conditional orders in this market";
const E_OPEN_CAP: &str = "placeOrder: max open orders reached";
const E_PLACE_ALGO_CAP: &str =
    "placeAlgoOrder: too many open conditional orders in this market";
const E_PLACE_ALGO_OPEN_CAP: &str = "placeAlgoOrder: max open orders reached";
const E_PO_CROSS: &str = "placeOrder: PostOnly order would match";
const E_FOK: &str = "placeOrder: FOK order cannot be fully filled";
pub(super) const E_2023: &str = "placeOrder: -2023 User in liquidation mode now. Only reduce-only \
                                 and closePosition orders are accepted";
const E_DUP: &str = "placeOrderWithTpslSigned: duplicate signature (already submitted)";
const E_KEY_SCOPE: &str = "placeOrder: api key not permitted for this market";

// ═════════════════════════════════════════════════════════════════════════════════════════════
// Directions and entries
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// The entry's side. Everything else is mirrored from it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Dir(pub(super) u8);

pub(super) const DIRS: [Dir; 2] = [Dir(BUY), Dir(SELL)];

impl Dir {
    /// The entry's side.
    pub(super) fn open(self) -> u8 {
        self.0
    }
    /// The side that closes what the entry opened: its legs', and that of whoever fills it.
    pub(super) fn close(self) -> u8 {
        1 - self.0
    }
    pub(super) fn sign(self) -> i64 {
        if self.0 == BUY {
            1
        } else {
            -1
        }
    }
    /// The price `k` away from the mark in the entry's FAVOUR (up for a BUY, down for a SELL).
    pub(super) fn p(self, k: i64) -> u64 {
        (MARK as i64 + self.sign() * k) as u64
    }
    /// The four direction refusals of §3 rule 4.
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
}

/// The arguments of a `placeOrderWithTpsl`.
#[derive(Clone, Copy, Debug)]
pub(super) struct Entry {
    pub(super) side: u8,
    pub(super) price: u64,
    pub(super) qty: u64,
    pub(super) kind: u8,
    pub(super) tif: u8,
    pub(super) flags: u8,
    pub(super) tp: u64,
    pub(super) sl: u64,
}

/// The default entry: a GTC limit at the mark, the triggers 5 % away on either side.
pub(super) fn entry(d: Dir, qty: u64) -> Entry {
    let (tp, sl) = (d.p(500), d.p(-500));
    Entry { side: d.0, price: MARK, qty, kind: LIMIT, tif: GTC, flags: 0, tp, sl }
}

impl Entry {
    pub(super) fn at(self, price: u64) -> Self {
        Entry { price, ..self }
    }
    pub(super) fn tif(self, tif: u8) -> Self {
        Entry { tif, ..self }
    }
    pub(super) fn market(self) -> Self {
        Entry { kind: MKT, price: 0, tif: IOC, ..self }
    }
    fn flags(self, flags: u8) -> Self {
        Entry { flags, ..self }
    }
    pub(super) fn tp(self, tp: u64) -> Self {
        Entry { tp, ..self }
    }
    pub(super) fn sl(self, sl: u64) -> Self {
        Entry { sl, ..self }
    }
    fn legs(self) -> usize {
        usize::from(self.tp != 0) + usize::from(self.sl != 0)
    }
    pub(super) fn call(self) -> Vec<u8> {
        self.call_in(M)
    }
    pub(super) fn call_in(self, market: u64) -> Vec<u8> {
        placeOrderWithTpslCall {
            marketId: market,
            side: self.side,
            price: self.price,
            quantity: self.qty,
            orderType: self.kind,
            tif: self.tif,
            clientOrderId: FixedBytes::default(),
            flags: self.flags,
            tpTriggerPrice: self.tp,
            slTriggerPrice: self.sl,
        }
        .abi_encode()
    }
}

/// The leg ids of the entry `id`, from §2: `h = keccak256(id(32) ‖ 0x01)`, the take-profit's with
/// the top bit of byte 0 cleared, the stop-loss's with it set.
pub(super) fn leg_ids(id: Id) -> (Id, Id) {
    let mut pre = id.0.to_vec();
    pre.push(0x01);
    let h = keccak256(&pre).0;
    let (mut tp, mut sl) = (h, h);
    tp[0] &= 0x7f;
    sl[0] |= 0x80;
    (Id(tp), Id(sl))
}

fn sibling(leg: Id) -> Id {
    let mut s = leg.0;
    s[0] ^= 0x80;
    Id(s)
}

/// The direct-path order id: `keccak256(account(20) ‖ nonce(8 BE))`.
fn oid(user: Address, nonce: u64) -> Id {
    let mut pre = user.to_vec();
    pre.extend_from_slice(&nonce.to_be_bytes());
    Id(keccak256(&pre).0)
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// Other calldata
// ═════════════════════════════════════════════════════════════════════════════════════════════

pub(super) fn plain(side: u8, price: u64, qty: u64, kind: u8, tif: u8, flags: u8) -> Vec<u8> {
    plain_in(M, side, price, qty, kind, tif, flags)
}

pub(super) fn plain_in(
    market: u64,
    side: u8,
    price: u64,
    qty: u64,
    kind: u8,
    tif: u8,
    flags: u8,
) -> Vec<u8> {
    placeOrderCall {
        marketId: market,
        side,
        price,
        quantity: qty,
        orderType: kind,
        tif,
        clientOrderId: FixedBytes::default(),
        flags,
    }
    .abi_encode()
}

pub(super) fn item(side: u8, price: u64, qty: u64, tif: u8) -> PlaceItem {
    PlaceItem {
        marketId: M,
        side,
        price,
        quantity: qty,
        orderType: LIMIT,
        tif,
        clientOrderId: FixedBytes::default(),
        flags: 0,
    }
}

fn algo(kind: u8, side: u8, trigger: u64, price: u64, qty: u64, flags: u8) -> Vec<u8> {
    placeAlgoOrderCall {
        algoType: 0,
        marketId: M,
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

pub(super) fn cancel(id: Id) -> Vec<u8> {
    cancelOrderCall { orderId: id.into(), marketId: M }.abi_encode()
}

fn cancel_algo(id: Id) -> Vec<u8> {
    cancelAlgoOrderCall { algoId: id.into(), marketId: M }.abi_encode()
}

pub(super) fn cancel_all() -> Vec<u8> {
    cancelAllOrdersCall { marketId: M }.abi_encode()
}

fn batch_cancel(ids: &[Id]) -> Vec<u8> {
    batchCancelOrdersCall { orderIds: ids.iter().map(|&i| i.into()).collect() }.abi_encode()
}

fn modify(ids: &[Id], items: Vec<PlaceItem>) -> Vec<u8> {
    modify_in_mode(1, ids, items) // ALLOW_FAILURE
}

pub(super) fn modify_in_mode(mode: u8, ids: &[Id], items: Vec<PlaceItem>) -> Vec<u8> {
    modifyOrdersCall {
        mode,
        cancelOrderIds: ids.iter().map(|&i| i.into()).collect(),
        newOrders: items,
    }
    .abi_encode()
}

pub(super) fn status_call(status: u8) -> Vec<u8> {
    setMarketStatusCall { marketId: M, status }.abi_encode()
}

/// `updateMarket` with the fixture's values except these three.
pub(super) fn update_market(max_quantity: u64, max_price: u64, band_bps: u32) -> Vec<u8> {
    updateMarketCall {
        marketId: M,
        tickSize: TICK,
        stepSize: 1,
        minQuantity: 1,
        maxQuantity: max_quantity,
        maxPrice: max_price,
        priceUpdateInterval: INTERVAL,
        fundingInterval: 0,
        interestRate: 0,
        liquidationFeeRateBps: 0,
        priceBandBps: band_bps,
    }
    .abi_encode()
}

// ── The signed twin (the message rebuilt from the ABI doc) ───────────────────────────────────

pub(super) fn key() -> SigningKey {
    SigningKey::from_bytes(&[7u8; 32])
}

pub(super) const SIGNED_TS: u64 = 1; // the default test block's timestamp
const SIGNED_RECV: u64 = 60;

/// The 126-byte message of `placeOrderWithTpslSigned` for ALICE's key slot `key_id`.
fn signed_message(chain_id: u64, market: u64, e: Entry, client: [u8; 16], key_id: u8) -> Vec<u8> {
    let mut msg = Vec::new();
    msg.extend_from_slice(b"perpdex_v1_tpsl_order"); // 21
    msg.extend_from_slice(&chain_id.to_be_bytes()); // 8
    msg.extend_from_slice(ALICE.as_slice()); // 20
    msg.extend_from_slice(&market.to_be_bytes()); // 8
    msg.push(e.side);
    msg.extend_from_slice(&e.price.to_be_bytes());
    msg.extend_from_slice(&e.qty.to_be_bytes());
    msg.push(e.kind);
    msg.push(e.tif);
    msg.extend_from_slice(&client);
    msg.extend_from_slice(&e.tp.to_be_bytes());
    msg.extend_from_slice(&e.sl.to_be_bytes());
    msg.extend_from_slice(&SIGNED_TS.to_be_bytes());
    msg.extend_from_slice(&SIGNED_RECV.to_be_bytes());
    msg.push(key_id);
    msg.push(e.flags);
    assert_eq!(msg.len(), 126, "21+8+20+8+1+8+8+1+1+16+8+8+8+8+1+1");
    msg
}

/// `placeOrderWithTpslSigned` for ALICE with the arguments `e` and the signature `sig`.
fn signed_call(market: u64, e: Entry, client: [u8; 16], key_id: u8, sig: [u8; 64]) -> Vec<u8> {
    placeOrderWithTpslSignedCall {
        account: ALICE,
        marketId: market,
        side: e.side,
        price: e.price,
        quantity: e.qty,
        orderType: e.kind,
        tif: e.tif,
        clientOrderId: client.into(),
        tpTriggerPrice: e.tp,
        slTriggerPrice: e.sl,
        timestamp: SIGNED_TS,
        recvWindow: SIGNED_RECV,
        keyId: key_id,
        flags: e.flags,
        signature: sig.to_vec().into(),
    }
    .abi_encode()
}

/// A correctly signed `e` (`salt` makes the message unique), and its signature.
fn signed(s: &Sim, e: Entry, salt: u8) -> (Vec<u8>, [u8; 64]) {
    let mut client = [0u8; 16];
    client[15] = salt;
    let sig = key().sign(&signed_message(s.ctx.chain_id(), M, e, client, 1)).to_bytes();
    (signed_call(M, e, client, 1, sig), sig)
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// Events
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// One decoded log, reduced to what the spec speaks about.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Ev {
    Placed { user: Address, id: Id, side: u8, price: u64, qty: u64, kind: u8, tif: u8, flags: u8 },
    Attached { user: Address, id: Id, tp: u64, sl: u64, tp_id: Id, sl_id: Id },
    Rested { user: Address, id: Id, price: u64, qty: u64 },
    Cancelled { user: Address, id: Id, reason: u8 },
    Expired { user: Address, id: Id, filled: u64, expired: u64, reason: u8 },
    Trade { taker: Address, maker: Address, taker_id: Id, maker_id: Id, price: u64, qty: u64 },
    Balance(Address),
    Position { user: Address, amount: i64, closed: u64 },
    Resolved { user: Address, id: Id, qty: u64, outcome: u8 },
    AlgoPlaced {
        user: Address,
        id: Id,
        side: u8,
        kind: u8,
        trigger: u64,
        price: u64,
        qty: u64,
        tif: u8,
        client: [u8; 16],
        flags: u8,
    },
    Triggered { user: Address, id: Id, trigger: u64, mark: u64 },
    AlgoCancelled { user: Address, id: Id, reason: u8 },
    Reduced { user: Address, id: Id, qty: u64 },
    Skipped { user: Address, id: Id, kind: u8 },
    Liquidated { user: Address, amount: i64 },
    Adl { loser: Address, winner: Address, qty: u64 },
    /// An event this file has no opinion on (its topic).
    Other(B256),
}

/// The event and the market it names, 0 for one that names none or is unknown here.
fn decode(log: &Log) -> (u64, Ev) {
    let (t, d) = (log.data.topics(), &log.data.data);
    let h = t[0];
    macro_rules! on {
        ($($e:ident as $x:ident => $ev:expr),* $(,)?) => {
            $(if h == $e::SIGNATURE_HASH {
                let $x = $e::decode_raw_log(t, d).unwrap();
                return ($x.marketId, $ev);
            })*
        };
    }
    if h == AccountBalanceChanged::SIGNATURE_HASH {
        return (0, Ev::Balance(AccountBalanceChanged::decode_raw_log(t, d).unwrap().user));
    }
    on!(
        OrderPlaced as e => Ev::Placed {
            user: e.user, id: Id(e.orderId.0), side: e.side, price: e.price, qty: e.quantity,
            kind: e.orderType, tif: e.tif, flags: e.flags,
        },
        OrderTpslAttached as e => Ev::Attached {
            user: e.user, id: Id(e.orderId.0), tp: e.tpTriggerPrice, sl: e.slTriggerPrice,
            tp_id: Id(e.tpAlgoId.0), sl_id: Id(e.slAlgoId.0),
        },
        OrderRested as e => Ev::Rested {
            user: e.user, id: Id(e.orderId.0), price: e.price, qty: e.quantity,
        },
        OrderCancelled as e => Ev::Cancelled {
            user: e.user, id: Id(e.orderId.0), reason: e.reason,
        },
        OrderExpired as e => Ev::Expired {
            user: e.user, id: Id(e.orderId.0), filled: e.filledQuantity, expired: e.expiredQuantity,
            reason: e.reason,
        },
        Trade as e => Ev::Trade {
            taker: e.taker, maker: e.maker, taker_id: Id(e.takerOrderId.0),
            maker_id: Id(e.makerOrderId.0),
            price: e.price, qty: e.quantity,
        },
        PositionChanged as e => Ev::Position {
            user: e.user, amount: e.amount, closed: e.closedQuantity,
        },
        OrderTpslResolved as e => Ev::Resolved {
            user: e.user, id: Id(e.orderId.0), qty: e.quantity, outcome: e.outcome,
        },
        AlgoOrderPlaced as e => Ev::AlgoPlaced {
            user: e.user, id: Id(e.algoId.0), side: e.side, kind: e.orderType,
            trigger: e.triggerPrice,
            price: e.price, qty: e.quantity, tif: e.tif, client: e.clientAlgoId.0, flags: e.flags,
        },
        AlgoOrderTriggered as e => Ev::Triggered {
            user: e.user, id: Id(e.algoId.0), trigger: e.triggerPrice, mark: e.markPrice,
        },
        AlgoOrderCancelled as e => Ev::AlgoCancelled {
            user: e.user, id: Id(e.algoId.0), reason: e.reason,
        },
        AlgoOrderReduced as e => Ev::Reduced { user: e.user, id: Id(e.algoId.0), qty: e.quantity },
        SweepItemSkipped as e => Ev::Skipped { user: e.user, id: Id(e.itemId.0), kind: e.kind },
        Liquidation as e => Ev::Liquidated { user: e.user, amount: e.amount },
        Adl as e => Ev::Adl { loser: e.liquidatedUser, winner: e.adlUser, qty: e.qty },
    );
    (0, Ev::Other(h))
}

/// The `AlgoOrderPlaced` of an attached leg (§4 "Leg shape").
fn leg_placed(user: Address, id: Id, side: u8, kind: u8, trigger: u64, qty: u64, stp: u8) -> Ev {
    Ev::AlgoPlaced {
        user,
        id,
        side,
        kind,
        trigger,
        price: 0,
        qty,
        tif: 0,
        client: [0; 16],
        flags: RO | stp,
    }
}

/// `OrderTpslResolved` and, when armed, both legs of `e`, in order.
pub(super) fn resolved(user: Address, e: Entry, id: Id, qty: u64, outcome: u8) -> Vec<Ev> {
    let mut v = vec![Ev::Resolved { user, id, qty, outcome }];
    if outcome == ARMED {
        let (tp_id, sl_id) = leg_ids(id);
        let stp = e.flags & 0b1100;
        if e.tp != 0 {
            v.push(leg_placed(user, tp_id, 1 - e.side, TAKE_PROFIT_MARKET, e.tp, qty, stp));
        }
        if e.sl != 0 {
            v.push(leg_placed(user, sl_id, 1 - e.side, STOP_MARKET, e.sl, qty, stp));
        }
    }
    v
}

/// The `OrderPlaced` and `OrderTpslAttached` of an accepted entry.
pub(super) fn announced(user: Address, e: Entry, id: Id) -> Vec<Ev> {
    let (tp_id, sl_id) = leg_ids(id);
    vec![
        Ev::Placed {
            user,
            id,
            side: e.side,
            price: e.price,
            qty: e.qty,
            kind: e.kind,
            tif: e.tif,
            flags: e.flags,
        },
        Ev::Attached {
            user,
            id,
            tp: e.tp,
            sl: e.sl,
            tp_id: if e.tp != 0 { tp_id } else { NO_ID },
            sl_id: if e.sl != 0 { sl_id } else { NO_ID },
        },
    ]
}

/// The `AccountBalanceChanged` + `PositionChanged` of one settled user.
fn moved(user: Address, amount: i64, closed: u64) -> Vec<Ev> {
    vec![Ev::Balance(user), Ev::Position { user, amount, closed }]
}

/// One successful call: what it returned, charged and logged.
pub(super) struct Call {
    pub(super) ret: Bytes,
    gas: u64,
    pub(super) evs: Vec<Ev>,
    /// The market each of `evs` names, 0 for none.
    pub(super) markets: Vec<u64>,
}

impl Call {
    pub(super) fn id(&self) -> Id {
        Id(self.ret[..32].try_into().unwrap())
    }
    /// `(orderId, quantity, outcome)` of every `OrderTpslResolved`.
    pub(super) fn resolutions(&self) -> Vec<(Id, u64, u8)> {
        self.evs
            .iter()
            .filter_map(|e| match *e {
                Ev::Resolved { id, qty, outcome, .. } => Some((id, qty, outcome)),
                _ => None,
            })
            .collect()
    }
    /// `(algoId, reason)` of every `AlgoOrderCancelled`.
    pub(super) fn algo_cancels(&self) -> Vec<(Id, u8)> {
        self.evs
            .iter()
            .filter_map(|e| match *e {
                Ev::AlgoCancelled { id, reason, .. } => Some((id, reason)),
                _ => None,
            })
            .collect()
    }
    /// `(algoId, new quantity)` of every `AlgoOrderReduced`.
    fn reductions(&self) -> Vec<(Id, u64)> {
        self.evs
            .iter()
            .filter_map(|e| match *e {
                Ev::Reduced { id, qty, .. } => Some((id, qty)),
                _ => None,
            })
            .collect()
    }
    pub(super) fn triggered(&self) -> Vec<Id> {
        self.evs
            .iter()
            .filter_map(|e| match *e {
                Ev::Triggered { id, .. } => Some(id),
                _ => None,
            })
            .collect()
    }
    /// `(orderId, reason)` of every book `OrderCancelled`.
    pub(super) fn cancels(&self) -> Vec<(Id, u8)> {
        self.evs
            .iter()
            .filter_map(|e| match *e {
                Ev::Cancelled { id, reason, .. } => Some((id, reason)),
                _ => None,
            })
            .collect()
    }
    /// The quantity `taker_id` filled.
    pub(super) fn filled(&self, taker: Id) -> u64 {
        self.evs
            .iter()
            .filter_map(|e| match *e {
                Ev::Trade { taker_id, qty, .. } if taker_id == taker => Some(qty),
                _ => None,
            })
            .sum()
    }
    /// The position of the first event equal to `e`.
    pub(super) fn at(&self, e: Ev) -> usize {
        self.evs
            .iter()
            .position(|x| *x == e)
            .unwrap_or_else(|| panic!("{e:?} is not in {:#?}", self.evs))
    }
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// The simulation
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// What an `OrderTpslAttached` announced.
#[derive(Clone, Copy, Debug)]
pub(super) struct Announced {
    market: u64,
    pub(super) user: Address,
    side: u8,
    tp: u64,
    sl: u64,
    flags: u8,
}

pub(super) struct Sim {
    pub(super) ctx: TestCtx,
    /// The markets the checks cover, and the one of them the helpers speak about.
    pub(super) markets: Vec<u64>,
    pub(super) m: u64,
    /// Every account that can hold anything here.
    pub(super) users: Vec<Address>,
    /// Every order and conditional id the log stream ever named, and the leg ids of every entry.
    pub(super) ids: BTreeSet<Id>,
    /// Every trigger price any conditional or entry was ever placed with.
    triggers: BTreeSet<u64>,
    /// Entries whose `OrderTpslAttached` has no `OrderTpslResolved` yet.
    pub(super) open: BTreeMap<Id, Announced>,
}

fn take_logs(ctx: &mut TestCtx) -> Vec<Log> {
    JournalTr::take_logs(ctx.journal_mut())
}

fn revert_reason(out: &PerpOutput) -> String {
    use alloy_sol_types::SolError as _;
    assert!(out.reverted, "the call did not revert");
    alloy_sol_types::Revert::abi_decode(&out.bytes).unwrap().reason
}

fn enc<T: serde::Serialize>(v: &T) -> Vec<u8> {
    perp_core::codec::encode(v).unwrap()
}

impl Sim {
    /// Market 1 at a $100 mark: tick 10, step 1, no fees, no funding, the default ±10 % band and
    /// margin tier. ALICE, BOB, CAROL and DAVE hold $1e9 each; every position is isolated at 1x.
    pub(super) fn new() -> Self {
        crate::margin::margin_type::test_gate::isolated_by_default();
        let mut ctx: TestCtx = Context::new(InMemoryDB::default(), SpecId::CANCUN);
        for a in [PERP_DEX_ADDRESS, ADMIN] {
            JournalTr::load_account(ctx.journal_mut(), a).unwrap();
        }
        storage::save_admin(&mut ctx, ADMIN).unwrap();
        storage::save_oracle(&mut ctx, ADMIN).unwrap();
        crate::tests::save_live_market(
            &mut ctx,
            &Market {
                market_id: M,
                base_decimals: 0,
                price_decimals: 2,
                tick_size: TICK,
                step_size: 1,
                min_quantity: 1,
                max_quantity: 1_000_000,
                max_price: MAX_PRICE,
                price_update_interval: INTERVAL,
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
        storage::save_mark_price(&mut ctx, M, MARK).unwrap();
        let mut s = Sim {
            ctx,
            markets: vec![M],
            m: M,
            users: vec![ADMIN],
            ids: BTreeSet::new(),
            triggers: BTreeSet::new(),
            open: BTreeMap::new(),
        };
        for u in [ALICE, BOB, CAROL, DAVE] {
            s.enroll(u);
        }
        s
    }

    /// Funds `u` with $1e9 and adds it to the checks.
    pub(super) fn enroll(&mut self, u: Address) {
        JournalTr::load_account(self.ctx.journal_mut(), u).unwrap();
        self.users.push(u);
        self.set_wallet(u, WALLET);
    }

    pub(super) fn set_wallet(&mut self, u: Address, perp: i64) {
        let mut a = storage::load_account(&mut self.ctx, u).unwrap();
        a.perp_wallet_balance = i128::from(perp);
        storage::save_account(&mut self.ctx, u, a, AccountUpdateReason::Adjustment).unwrap();
        take_logs(&mut self.ctx);
    }

    /// Gives `u` a position of `amount` entered at the mark, off the book, at `leverage`.
    fn seed(&mut self, u: Address, amount: i64, leverage: u64) {
        let mark = self.mark() as i64;
        storage::save_position(
            &mut self.ctx,
            u,
            self.m,
            &PerpPosition {
                amount,
                v_quote_balance: -amount * mark * UNIT,
                margin: amount.abs() * mark * UNIT / leverage as i64,
                leverage,
                ..crate::margin::margin_type::never_set_position()
            },
            AccountUpdateReason::Adjustment,
        )
        .unwrap();
        take_logs(&mut self.ctx);
    }

    fn set_mark(&mut self, price: u64) {
        storage::save_mark_price(&mut self.ctx, self.m, price).unwrap();
    }

    // ── Calls ────────────────────────────────────────────────────────────────────────────────

    pub(super) fn raw(&mut self, caller: Address, input: &[u8]) -> PerpOutput {
        take_logs(&mut self.ctx);
        run_perp_dex_call(input, GAS, caller, U256::ZERO, false, &mut self.ctx).unwrap()
    }

    /// Books one finished successful call: decodes its logs and runs every global check.
    fn finish(&mut self, out: PerpOutput) -> Call {
        let (markets, evs): (Vec<u64>, Vec<Ev>) =
            take_logs(&mut self.ctx).iter().map(decode).unzip();
        for (m, e) in markets.iter().zip(&evs) {
            assert!(*m == 0 || self.markets.contains(m), "{e:?} of another market ({m})");
        }
        self.check_stream(&evs, &markets);
        self.check_state();
        Call { ret: out.bytes, gas: out.gas_used, evs, markets }
    }

    /// A call that must succeed.
    pub(super) fn ok(&mut self, caller: Address, input: &[u8]) -> Call {
        let before = self.value();
        let out = self.raw(caller, input);
        assert!(!out.reverted, "unexpected revert: {}", revert_reason(&out));
        assert_eq!(self.value(), before, "value not conserved");
        self.finish(out)
    }

    /// A call that must be refused with exactly `text`: no write, no log, the same world.
    pub(super) fn refused(&mut self, caller: Address, input: &[u8], text: &str) {
        self.refusal(caller, input, text, false);
    }

    /// [`Self::refused`] for a signed call, whose signature is burned: replay-guard writes only,
    /// and the same bytes sent again are a duplicate.
    fn refused_signed(&mut self, input: &[u8], text: &str) {
        self.refusal(DAVE, input, text, true);
        self.refusal(DAVE, input, E_DUP, false);
    }

    pub(super) fn refusal(&mut self, caller: Address, input: &[u8], text: &str, burns: bool) {
        let before = self.world();
        let (writes, sticky) =
            (self.ctx.perp_write_count(), self.ctx.perp_sticky_write_count());
        let out = self.raw(caller, input);
        assert!(out.reverted, "expected `{text}`, the call succeeded");
        assert_eq!(revert_reason(&out), text);
        let written = self.ctx.perp_write_count() - writes;
        let burned = self.ctx.perp_sticky_write_count() - sticky;
        assert_eq!(written, burned, "[{text}] wrote perp state outside the signature burn");
        assert_eq!(burned > 0, burns, "[{text}] {burned} signature-burn writes");
        assert!(take_logs(&mut self.ctx).is_empty(), "[{text}] logged");
        assert!(self.world() == before, "[{text}] changed the world");
    }

    fn view(&mut self, input: &[u8]) -> PerpOutput {
        run_perp_dex_call(input, GAS, DAVE, U256::ZERO, true, &mut self.ctx).unwrap()
    }

    // ── Placement shortcuts ──────────────────────────────────────────────────────────────────

    /// Places the entry `e` for `user`.
    pub(super) fn enter(&mut self, user: Address, e: Entry) -> (Id, Call) {
        let c = self.ok(user, &e.call_in(self.m));
        (c.id(), c)
    }

    /// Places `e`, which must rest untouched.
    pub(super) fn rest_entry(&mut self, user: Address, e: Entry) -> Id {
        let (id, c) = self.enter(user, e);
        let mut want = announced(user, e, id);
        want.push(Ev::Rested { user, id, price: e.price, qty: e.qty });
        assert_eq!(c.evs, want, "{e:?} did not simply rest");
        id
    }

    /// A plain GTC limit order that must rest untouched.
    pub(super) fn rest(&mut self, user: Address, side: u8, price: u64, qty: u64) -> Id {
        let c = self.ok(user, &plain_in(self.m, side, price, qty, LIMIT, GTC, 0));
        assert!(
            matches!(c.evs[..], [Ev::Placed { .. }, Ev::Rested { .. }]),
            "a plain order did not simply rest: {:?}",
            c.evs
        );
        c.id()
    }

    /// `user` takes `qty` at `price` or better (IOC).
    pub(super) fn take(&mut self, user: Address, side: u8, price: u64, qty: u64) -> Call {
        self.ok(user, &plain_in(self.m, side, price, qty, LIMIT, IOC, 0))
    }

    /// `user` trades `qty` with DAVE, one tick from the mark on the favourable side of `d`: past
    /// every entry of direction `d` resting at the mark, whichever side `user` is on.
    pub(super) fn trade(&mut self, d: Dir, user: Address, side: u8, qty: u64) -> Call {
        let price = d.p(TICK as i64);
        self.rest(DAVE, 1 - side, price, qty);
        let c = self.take(user, side, price, qty);
        assert_eq!(c.filled(c.id()), qty, "the trade did not fill: {:?}", c.evs);
        c
    }

    pub(super) fn stop(&mut self, user: Address, side: u8, trigger: u64, qty: u64) -> Id {
        self.ok(user, &algo(STOP_MARKET, side, trigger, 0, qty, RO)).id()
    }

    /// The oracle publishes `index`, one interval after the last push. The fixture has no funding
    /// and no last trade at that moment, so the mark is exactly the index.
    pub(super) fn tick(&mut self, index: u64) -> Call {
        storage::save_last_traded_price(&mut self.ctx, self.m, 0).unwrap();
        let last = storage::load_index_price_state(&mut self.ctx, self.m).unwrap().timestamp;
        let ts = last + INTERVAL;
        if U256::from(ts) > self.ctx.block.timestamp {
            self.ctx.block.timestamp = U256::from(ts);
        }
        let push = updateIndexPriceCall { marketId: self.m, indexPrice: index, timestamp: ts };
        let c = self.ok(ADMIN, &push.abi_encode());
        assert_eq!(self.mark(), index, "fixture: mark != index");
        c
    }

    pub(super) fn drain(&mut self) -> (bool, Call) {
        let c = self.ok(DAVE, &drainDeferredWorkCall { marketId: self.m }.abi_encode());
        (drainDeferredWorkCall::abi_decode_returns(&c.ret).unwrap(), c)
    }

    // ── Reads ────────────────────────────────────────────────────────────────────────────────

    fn mark(&mut self) -> u64 {
        storage::load_mark_price(&mut self.ctx, self.m).unwrap()
    }

    pub(super) fn pos(&mut self, u: Address) -> PerpPosition {
        storage::load_position(&mut self.ctx, u, self.m).unwrap()
    }

    pub(super) fn amount(&mut self, u: Address) -> i64 {
        self.pos(u).amount
    }

    fn nonce(&mut self, u: Address) -> u64 {
        storage::load_user_nonce(&mut self.ctx, u).unwrap()
    }

    pub(super) fn record(&mut self, id: Id) -> Option<Order> {
        storage::load_order(&mut self.ctx, &id.0).unwrap()
    }

    /// `getOrderTpsl(id)`.
    fn tpsl(&mut self, id: Id) -> (u64, u64, Id, Id) {
        let out = self.view(&getOrderTpslCall { orderId: id.into() }.abi_encode());
        assert!(!out.reverted, "getOrderTpsl never reverts: {}", revert_reason(&out));
        let r = getOrderTpslCall::abi_decode_returns(&out.bytes).unwrap();
        (r.tpTriggerPrice, r.slTriggerPrice, Id(r.tpAlgoId.0), Id(r.slAlgoId.0))
    }

    /// `getAlgoOrder(id)`, `None` when it reverts (not a live conditional).
    pub(super) fn algo(&mut self, id: Id) -> Option<getAlgoOrderReturn> {
        let out = self.view(&getAlgoOrderCall { algoId: id.into() }.abi_encode());
        if out.reverted {
            return None;
        }
        Some(getAlgoOrderCall::abi_decode_returns(&out.bytes).unwrap())
    }

    pub(super) fn algo_qty(&mut self, id: Id) -> Option<u64> {
        self.algo(id).map(|a| a.quantity)
    }

    /// `getOpenAlgoOrders(user)`.
    pub(super) fn algos(&mut self, user: Address) -> Vec<Id> {
        let out = self.view(&getOpenAlgoOrdersCall { user, marketId: self.m }.abi_encode());
        assert!(!out.reverted);
        let ids = getOpenAlgoOrdersCall::abi_decode_returns(&out.bytes).unwrap();
        ids.iter().map(|b| Id(b.0)).collect()
    }

    pub(super) fn book_gone(&mut self, id: Id) -> bool {
        self.view(&getOrderCall { orderId: id.into(), marketId: self.m }.abi_encode()).reverted
    }

    /// `(book orders, live conditionals, triggers attached to open entries)` of `user`.
    pub(super) fn load(&mut self, user: Address) -> (usize, usize, usize) {
        let buys = storage::load_buy_orders(&mut self.ctx, user, self.m).unwrap();
        let sells = storage::load_sell_orders(&mut self.ctx, user, self.m).unwrap();
        let live = storage::load_user_algo_orders(&mut self.ctx, user, self.m).unwrap().len();
        let mut reserved = 0;
        for a in self.open.values().filter(|a| a.user == user && a.market == self.m) {
            reserved += usize::from(a.tp != 0) + usize::from(a.sl != 0);
        }
        (buys.len() + sells.len(), live, reserved)
    }

    fn value(&mut self) -> i128 {
        let mut v = storage::load_insurance_fund(&mut self.ctx).unwrap();
        for u in self.users.clone() {
            let a = storage::load_account(&mut self.ctx, u).unwrap();
            v += a.perp_wallet_balance;
            for m in self.markets.clone() {
                let p = storage::load_position(&mut self.ctx, u, m).unwrap();
                v += i128::from(p.margin) + i128::from(p.v_quote_balance);
            }
        }
        v
    }

    /// Everything a refused call must leave as it was.
    fn world(&mut self) -> Vec<Vec<u8>> {
        let mut w = Vec::new();
        for u in self.users.clone() {
            w.push(enc(&storage::load_account(&mut self.ctx, u).unwrap()));
        }
        for m in self.markets.clone() {
            for u in self.users.clone() {
                w.push(enc(&storage::load_position(&mut self.ctx, u, m).unwrap()));
                w.push(enc(&storage::load_buy_orders(&mut self.ctx, u, m).unwrap()));
                w.push(enc(&storage::load_sell_orders(&mut self.ctx, u, m).unwrap()));
                w.push(enc(&storage::load_user_algo_orders(&mut self.ctx, u, m).unwrap()));
            }
            w.push(enc(&storage::load_bid_prices(&mut self.ctx, m).unwrap()));
            w.push(enc(&storage::load_ask_prices(&mut self.ctx, m).unwrap()));
            w.push(enc(&storage::load_algo_up_prices(&mut self.ctx, m).unwrap()));
            w.push(enc(&storage::load_algo_down_prices(&mut self.ctx, m).unwrap()));
            w.push(enc(&storage::load_market_hot(&mut self.ctx, m).unwrap()));
        }
        w
    }

    // ── The checks every successful call passes ──────────────────────────────────────────────

    /// The event rules of §2 and §5, over one call's logs; `markets` is each one's market.
    fn check_stream(&mut self, evs: &[Ev], markets: &[u64]) {
        for (i, e) in evs.iter().enumerate() {
            match *e {
                Ev::Placed { id, .. } => {
                    self.ids.insert(id);
                }
                Ev::AlgoPlaced { id, trigger, .. } => {
                    self.ids.insert(id);
                    self.triggers.insert(trigger);
                }
                Ev::Attached { user, id, tp, sl, tp_id, sl_id } => {
                    let Some(Ev::Placed { user: u, id: p, side, flags, .. }) =
                        i.checked_sub(1).map(|j| evs[j])
                    else {
                        panic!("OrderTpslAttached not directly after an OrderPlaced: {evs:#?}")
                    };
                    assert_eq!((u, p), (user, id), "attached to another order than the one placed");
                    let (t, s) = leg_ids(id);
                    assert_eq!(
                        (tp_id, sl_id),
                        (if tp != 0 { t } else { NO_ID }, if sl != 0 { s } else { NO_ID }),
                        "leg ids"
                    );
                    self.ids.extend([t, s]);
                    self.triggers.extend([tp, sl].into_iter().filter(|&p| p != 0));
                    let market = markets[i];
                    let of = Announced { market, user, side, tp, sl, flags };
                    let old = self.open.insert(id, of);
                    assert!(old.is_none(), "two OrderTpslAttached for one order");
                }
                Ev::Resolved { user, id, qty, outcome } => {
                    let a = self.open.remove(&id).unwrap_or_else(|| {
                        panic!("OrderTpslResolved without a pending OrderTpslAttached: {evs:#?}")
                    });
                    assert_eq!((a.user, a.market), (user, markets[i]));
                    assert_eq!(qty > 0, outcome == ARMED, "outcome {outcome}, quantity {qty}");
                    let e = Entry {
                        side: a.side,
                        price: 0,
                        qty: 0,
                        kind: 0,
                        tif: 0,
                        flags: a.flags,
                        tp: a.tp,
                        sl: a.sl,
                    };
                    let want = resolved(user, e, id, qty, outcome);
                    let got = &evs[i..evs.len().min(i + want.len())];
                    assert_eq!(got, &want[..], "the rows of a resolved entry");
                    assert!(markets[i..i + want.len()].iter().all(|&m| m == a.market));
                }
                Ev::Position { user, .. } => {
                    let prev = i.checked_sub(1).map(|j| evs[j]);
                    let of = match prev {
                        Some(Ev::Balance(u) | Ev::Position { user: u, .. }) => Some(u),
                        _ => None,
                    };
                    assert!(
                        of == Some(user),
                        "a PositionChanged separated from its AccountBalanceChanged: {evs:#?}"
                    );
                }
                _ => {}
            }
        }
    }

    /// The state rules in every market.
    fn check_state(&mut self) {
        let at = self.m;
        for m in self.markets.clone() {
            self.m = m;
            self.check_market();
        }
        self.m = at;
    }

    /// The state rules in the current market: records, lists, trigger levels, caps, and the view.
    fn check_market(&mut self) {
        let users = self.users.clone();
        // Lists → records.
        let (mut listed_book, mut listed_algo) = (BTreeSet::new(), BTreeSet::new());
        for &u in &users {
            let buys = storage::load_buy_orders(&mut self.ctx, u, self.m).unwrap();
            let sells = storage::load_sell_orders(&mut self.ctx, u, self.m).unwrap();
            for (side, e) in
                buys.iter().map(|e| (BUY, e)).chain(sells.iter().map(|e| (SELL, e)))
            {
                let id = Id(e.order_id);
                let r = self.record(id).expect("a book entry without a record");
                assert_eq!((r.owner, r.side as u8, r.trigger_price), (u.into_array(), side, 0));
                assert_eq!(r.market_id, self.m, "a book entry of another market");
                assert_eq!(e.amount, r.quantity - r.filled, "remaining quantity");
                let a = self.open.get(&id);
                let legs = a.map_or(0, |a| u8::from(a.tp != 0) | (u8::from(a.sl != 0) << 1));
                assert_eq!(e.attached_legs, legs, "the entry's reserved legs");
                assert!(listed_book.insert(id), "listed twice");
            }
            let algos = storage::load_user_algo_orders(&mut self.ctx, u, self.m).unwrap();
            for id in algos.iter().map(|&i| Id(i)) {
                let r = self.record(id).expect("a listed conditional without a record");
                assert_eq!(r.owner, u.into_array());
                assert_ne!(r.trigger_price, 0, "an ordinary order in the conditional list");
                assert_eq!(r.market_id, self.m, "a conditional of another market");
                assert!(listed_algo.insert(id), "listed twice");
            }
            let (book, live, reserved) = self.load(u);
            assert!(live + reserved <= ALGO_CAP, "{u}: {live} live + {reserved} reserved");
            assert!(
                book + live + reserved <= OPEN_CAP,
                "{u}: {book} book + {live} live + {reserved} reserved"
            );
            // The market is in the account's index exactly while it holds anything there.
            let active = self.amount(u) != 0 || book > 0 || live > 0;
            let member = storage::load_user_markets(&mut self.ctx, u).unwrap().contains(&self.m);
            assert_eq!(member, active, "{u}: the per-user market index");
        }
        // Records → lists, and the trigger level of each fixed conditional.
        let mut levels: BTreeMap<(bool, u64), BTreeSet<Id>> = BTreeMap::new();
        for id in self.ids.clone() {
            let Some(r) = self.record(id) else {
                assert!(!self.open.contains_key(&id), "an entry ended without OrderTpslResolved");
                continue;
            };
            if r.market_id != self.m {
                assert!(self.markets.contains(&r.market_id), "a record names an unknown market");
                continue; // judged with its own market
            }
            if r.trigger_price == 0 {
                assert!(listed_book.contains(&id), "a book order outside its owner's list");
                assert_eq!(
                    r.is_entry_with_tpsl(),
                    self.open.contains_key(&id),
                    "an entry with TP/SL is live exactly while it is unresolved"
                );
            } else {
                assert!(listed_algo.contains(&id), "a conditional outside its owner's list");
                if r.trail_bps == 0 {
                    levels.entry((r.trigger_up, r.trigger_price)).or_default().insert(id);
                }
            }
        }
        for id in listed_book.iter().chain(&listed_algo) {
            assert!(self.ids.contains(id), "a stored order no event ever named");
        }
        // The trigger index: exactly those levels, sorted, none empty.
        let up = storage::load_algo_up_prices(&mut self.ctx, self.m).unwrap();
        let down = storage::load_algo_down_prices(&mut self.ctx, self.m).unwrap();
        let want = |dir: bool| -> Vec<u64> {
            levels.keys().filter(|k| k.0 == dir).map(|k| k.1).collect()
        };
        assert_eq!(up, want(true), "the up prices, ascending");
        let mut d = want(false);
        d.reverse();
        assert_eq!(down, d, "the down prices, descending");
        for price in self.triggers.clone() {
            for dir in [true, false] {
                let ids = storage::load_algo_level(&mut self.ctx, self.m, dir, price).unwrap();
                let set: BTreeSet<Id> = ids.iter().map(|&i| Id(i)).collect();
                assert_eq!(set.len(), ids.len(), "an id twice in one level");
                assert_eq!(
                    set,
                    levels.get(&(dir, price)).cloned().unwrap_or_default(),
                    "level {price} (up: {dir})"
                );
                // Raw concatenated ids, so an emptied level is an empty value: no row.
                let key = if dir { algo_up_level_key } else { algo_down_level_key }(self.m, price);
                let blob = self.ctx.perp_load(key).unwrap();
                assert_eq!(blob, ids.concat(), "the stored level {price} (up: {dir})");
            }
        }
        // The view answers for the open entries.
        for (id, a) in self.open.clone() {
            if a.market != self.m {
                continue;
            }
            let (t, s) = leg_ids(id);
            let want = (
                a.tp,
                a.sl,
                if a.tp != 0 { t } else { NO_ID },
                if a.sl != 0 { s } else { NO_ID },
            );
            assert_eq!(self.tpsl(id), want, "getOrderTpsl of an open entry");
        }
    }

    /// Asserts the leg `id` of `user` as `getAlgoOrder` reports it (§4 "Leg shape").
    #[allow(clippy::too_many_arguments)]
    fn assert_leg(
        &mut self,
        user: Address,
        id: Id,
        side: u8,
        kind: u8,
        trigger: u64,
        qty: u64,
        stp: u8,
    ) {
        let a = self.algo(id).expect("the leg is a live conditional order");
        assert_eq!((a.owner, a.marketId, a.side, a.orderType), (user, self.m, side, kind));
        assert_eq!((a.triggerPrice, a.price, a.quantity, a.tif), (trigger, 0, qty, 0));
        assert_eq!((a.status, a.reduceOnly, a.closePosition), (0, true, false));
        assert_eq!(a.selfTradePreventionMode, stp);
        assert_eq!((a.callbackRateBps, a.activated, a.peakPrice, a.currentStop), (0, false, 0, 0));
        assert_eq!(self.tpsl(id), NO_TPSL, "a leg is not an entry");
    }

    /// Both legs of `e` for `qty`.
    pub(super) fn assert_legs(&mut self, user: Address, e: Entry, id: Id, qty: u64) {
        let (tp_id, sl_id) = leg_ids(id);
        let (side, stp) = (1 - e.side, e.flags >> 2);
        if e.tp != 0 {
            self.assert_leg(user, tp_id, side, TAKE_PROFIT_MARKET, e.tp, qty, stp);
        }
        if e.sl != 0 {
            self.assert_leg(user, sl_id, side, STOP_MARKET, e.sl, qty, stp);
        }
        assert_eq!(self.tpsl(id), NO_TPSL, "the ended entry has no TP/SL any more");
    }
}

const NO_TPSL: (u64, u64, Id, Id) = (0, 0, NO_ID, NO_ID);

pub(super) fn extra(k: u64) -> Address {
    let mut b = [0u8; 20];
    b[0] = 0x5e;
    b[12..].copy_from_slice(&k.to_be_bytes());
    Address::from(b)
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// §1 Placement (spec §3)
// ═════════════════════════════════════════════════════════════════════════════════════════════

impl Sim {
    /// [`Sim::new`] with `key()` registered in ALICE's slot 1.
    pub(super) fn with_key() -> Self {
        let mut s = Sim::new();
        s.ok(
            ALICE,
            &registerApiKeyCall {
                keyId: 1,
                pubkey: key().verifying_key().to_bytes().into(),
                expiry: 0,
            }
            .abi_encode(),
        );
        s
    }

    /// `e` refused with `text` by both selectors.
    fn refused_both(&mut self, e: Entry, text: &str) {
        self.refused(ALICE, &e.call(), text);
        // The message must be new each time: the same payload in the same second is one signature.
        let salt = self.ctx.perp_sticky_write_count() as u8;
        let (input, _) = signed(self, e, salt);
        self.refused_signed(&input, text);
    }

    /// `e` accepted by both selectors (each on a copy of this state).
    fn accepted_both(&mut self, e: Entry) {
        let (input, _) = signed(self, e, 0);
        for (caller, input) in [(ALICE, e.call()), (DAVE, input)] {
            let mut s = self.fork();
            let c = s.ok(caller, &input);
            assert_eq!(c.evs[..2], announced(ALICE, e, c.id())[..], "{e:?}");
        }
    }

    fn fork(&mut self) -> Sim {
        Sim {
            ctx: self.ctx.clone(),
            markets: self.markets.clone(),
            m: self.m,
            users: self.users.clone(),
            ids: self.ids.clone(),
            triggers: self.triggers.clone(),
            open: self.open.clone(),
        }
    }
}

/// An accepted resting entry: the id of `placeOrder`'s nonce chain, `OrderPlaced` →
/// `OrderTpslAttached` → `OrderRested`, 600,000 gas, the two triggers and the future leg ids in the
/// view — and no conditional order.
#[test]
fn an_accepted_entry_is_only_data_until_it_ends() {
    for d in DIRS {
        let b = entry(d, 10);
        for e in [b, b.sl(0), b.tp(0)] {
            let mut s = Sim::new();
            let id = s.rest_entry(ALICE, e);
            assert_eq!(id, oid(ALICE, 0));
            assert_eq!(s.nonce(ALICE), 1);
            let (tp_id, sl_id) = leg_ids(id);
            assert_ne!(tp_id, sl_id);
            assert_eq!(sibling(tp_id), sl_id);
            assert!(s.algos(ALICE).is_empty());
            assert!(s.algo(tp_id).is_none() && s.algo(sl_id).is_none());
            assert!(!s.book_gone(id), "getOrder reads it like any order");
        }
        let c = Sim::new().ok(ALICE, &b.call());
        assert_eq!(c.gas, 600_000, "entry + two conditionals, flat");
        let c = Sim::new().ok(ALICE, &b.sl(0).call());
        assert_eq!(c.gas, 600_000, "flat with one trigger too");
    }
}

/// `getOrderTpsl` is zeros, never a revert, for everything that is not a live entry with TP/SL.
#[test]
fn the_view_is_zeros_for_anything_but_a_live_entry_with_tpsl() {
    let d = Dir(BUY);
    let mut s = Sim::new();
    s.seed(ALICE, 5, 1);
    let plain = s.rest(ALICE, BUY, 9_900, 1);
    let conditional = s.stop(ALICE, SELL, 9_000, 1);
    let ended = s.rest_entry(ALICE, entry(d, 3));
    s.ok(ALICE, &cancel(ended));
    let armed = s.rest_entry(ALICE, entry(d, 3));
    s.take(BOB, SELL, MARK, 3);
    let (tp_id, sl_id) = leg_ids(armed);
    assert!(s.algo(tp_id).is_some() && s.algo(sl_id).is_some());
    for id in [NO_ID, Id([0xff; 32]), plain, conditional, ended, armed, tp_id, sl_id] {
        assert_eq!(s.tpsl(id), NO_TPSL);
    }
    let out = s.view(&getOrderTpslCall { orderId: plain.into() }.abi_encode());
    assert_eq!(out.gas_used, 5_000);
}

/// Every refusal of §3, through both selectors and for both sides. A refusal writes nothing and
/// logs nothing; the signed one burns its signature ([`Sim::refused_signed`]).
#[test]
fn every_placement_refusal_through_both_selectors() {
    for d in DIRS {
        let mut s = Sim::with_key();
        let b = entry(d, 10);
        // 1, 2.
        s.refused_both(b.tp(0).sl(0), E_REQUIRED);
        s.refused_both(b.flags(RO), E_RO);
        // 3. The tick grid is 10, maxPrice 1_000_000 (allowed itself).
        s.refused_both(b.tp(d.p(505)), E_TP_TICK);
        s.refused_both(b.tp(MAX_PRICE + TICK), E_TP_MAX);
        s.refused_both(b.sl(d.p(-505)), E_SL_TICK);
        s.refused_both(b.sl(MAX_PRICE + TICK), E_SL_MAX);
        // 4. Each trigger alone and next to a good one.
        for bad in [d.p(0), d.p(-100)] {
            s.refused_both(b.tp(bad), &d.e_tp_price());
            s.refused_both(b.tp(bad).sl(0), &d.e_tp_price());
        }
        for bad in [d.p(0), d.p(100)] {
            s.refused_both(b.sl(bad), &d.e_sl_price());
            s.refused_both(b.sl(bad).tp(0), &d.e_sl_price());
        }
        // A limit 3 % past the mark: the stop is on the right side of the price, not of the mark.
        let past = b.at(d.p(300));
        for bad in [d.p(0), d.p(100)] {
            s.refused_both(past.sl(bad), &d.e_sl_mark());
            s.refused_both(past.sl(bad).tp(0), &d.e_sl_mark());
        }
        // Market orders have no price to compare with, only the mark.
        for bad in [d.p(0), d.p(-100)] {
            s.refused_both(b.market().tp(bad), &d.e_tp_mark());
            s.refused_both(b.market().tp(bad).sl(0), &d.e_tp_mark());
        }
        for bad in [d.p(0), d.p(100)] {
            s.refused_both(b.market().sl(bad), &d.e_sl_mark());
            s.refused_both(b.market().sl(bad).tp(0), &d.e_sl_mark());
        }
        assert_eq!(s.nonce(ALICE), 0, "no refusal consumed an id");
    }
}

/// The direction tests are strict and the grid tests are not: one tick past equality is accepted,
/// and so is a trigger at `maxPrice`.
#[test]
fn one_tick_past_equality_is_accepted() {
    for d in DIRS {
        let mut s = Sim::with_key();
        let b = entry(d, 10);
        // One tick from the order price, which is the mark too.
        s.accepted_both(b.tp(d.p(10)));
        s.accepted_both(b.sl(d.p(-10)));
        s.accepted_both(b.tp(d.p(10)).sl(d.p(-10)));
        // One tick from the mark, with the price 3 % past it.
        s.accepted_both(b.at(d.p(300)).sl(d.p(-10)));
        s.accepted_both(b.market().tp(d.p(10)));
        s.accepted_both(b.market().sl(d.p(-10)));
        // maxPrice itself, for the trigger that is above the price.
        if d.0 == BUY {
            s.accepted_both(b.tp(MAX_PRICE));
        } else {
            s.accepted_both(b.sl(MAX_PRICE));
        }
    }
}

/// When two refusals apply, the earlier rule of §3 is the one reported.
#[test]
fn the_earlier_rule_is_reported_first() {
    for d in DIRS {
        let mut s = Sim::with_key();
        let b = entry(d, 10);
        let off = d.p(505);
        s.refused_both(b.tp(0).sl(0).flags(RO), E_REQUIRED); // 1 before 2
        s.refused_both(b.flags(RO).tp(off), E_RO); // 2 before 3
        s.refused_both(b.tp(MAX_PRICE + 5), E_TP_TICK); // the tick before maxPrice
        s.refused_both(b.tp(MAX_PRICE + TICK).sl(off), E_TP_MAX); // the take-profit first
        s.refused_both(b.sl(MAX_PRICE + 5), E_SL_TICK);
        s.refused_both(b.tp(MARK).sl(off), E_SL_TICK); // 3 for both before 4
        s.refused_both(b.tp(MARK).sl(MAX_PRICE + TICK), E_SL_MAX);
        s.refused_both(b.tp(MARK).sl(MARK), &d.e_tp_price()); // the take-profit first
        // Price before mark for the stop: 1 % past the mark, the limit 1 % before it.
        s.refused_both(b.at(d.p(-100)).sl(d.p(100)), &d.e_sl_price());
        s.refused_both(b.market().tp(MARK).sl(MARK), &d.e_tp_mark());
        // An order that can fill at once (BOB quotes 2 % before the mark).
        s.rest(BOB, d.close(), d.p(-200), 50);
        let m = b.at(d.p(-100));
        s.refused_both(m.tp(d.p(-100)), &d.e_tp_price()); // not past the price nor the mark
        s.refused_both(m.tp(d.p(-50)).sl(d.p(-100)), &d.e_tp_mark()); // before the stop's price
    }
}

/// The take-profit's mark test is for orders that can fill at once. With BOB's best quote 2 % on
/// the cheap side of the mark, a limit that REACHES it (at the quote exactly, or past it) needs a
/// take-profit past the mark, whatever its time in force; one tick short of the quote, or PostOnly,
/// the take-profit may lie between the price and the mark.
#[test]
fn a_take_profit_between_price_and_mark_is_for_orders_that_rest() {
    for d in DIRS {
        let mut s = Sim::with_key();
        s.rest(BOB, d.close(), d.p(-200), 50);
        let between = d.p(-50);
        for tif in [GTC, IOC, FOK] {
            for price in [d.p(-200), d.p(-190), d.p(-60)] {
                let e = entry(d, 10).at(price).tif(tif).sl(d.p(-900));
                s.refused_both(e.tp(between), &d.e_tp_mark());
                s.refused_both(e.tp(MARK), &d.e_tp_mark());
                s.accepted_both(e.tp(d.p(10)));
            }
        }
        // One tick short of the quote it rests (GTC) or expires unfilled (IOC).
        let short = entry(d, 10).at(d.p(-210)).sl(d.p(-900)).tp(between);
        s.accepted_both(short);
        s.accepted_both(short.tif(IOC));
        s.accepted_both(short.tif(PO));
        // A FOK there is refused by the book, not by its triggers.
        s.refused_both(short.tif(FOK), E_FOK);
        // PostOnly at the quote: the triggers pass, the match refuses it.
        s.refused_both(short.at(d.p(-200)).tif(PO), E_PO_CROSS);
        // No opposite quote at all: any limit rests.
        let mut empty = Sim::with_key();
        empty.accepted_both(entry(d, 10).at(d.p(-60)).tp(between));
    }
}

/// The direction rules come before the match: a stop on the wrong side is reported even where the
/// book would refuse the order.
#[test]
fn the_triggers_are_judged_before_the_book() {
    for d in DIRS {
        let mut s = Sim::with_key();
        s.rest(BOB, d.close(), MARK, 5);
        let bad = entry(d, 10).sl(d.p(0));
        s.refused_both(bad.tif(PO), &d.e_sl_price());
        s.refused_both(bad.tif(FOK), &d.e_sl_price());
        s.refused_both(entry(d, 10).tif(PO), E_PO_CROSS);
        s.refused_both(entry(d, 10).tif(FOK), E_FOK); // 10 against 5
    }
}

/// Mark 0 skips the mark tests and nothing else.
#[test]
fn a_zero_mark_skips_the_mark_tests_only() {
    for d in DIRS {
        let mut s = Sim::with_key();
        s.set_mark(0);
        let b = entry(d, 10);
        s.accepted_both(b);
        s.accepted_both(b.market());
        s.rest(BOB, d.close(), MARK, 50);
        s.accepted_both(b.tp(d.p(10)).sl(d.p(-10))); // marketable
        s.refused_both(b.tp(MARK), &d.e_tp_price());
        s.refused_both(b.sl(MARK), &d.e_sl_price());
    }
}

/// `placeOrder`'s own checks come before the rules of §3, with `placeOrder`'s texts, and so does
/// `-2023`: with no trigger at all (rule 1), the same bad order gets the text `placeOrder` gives
/// it.
#[test]
fn place_orders_checks_and_2023_come_first() {
    let d = Dir(BUY);
    let mut s = Sim::with_key();
    let none = entry(d, 10).tp(0).sl(0);
    for bad in [
        Entry { qty: 0, ..none },
        Entry { qty: 1_000_001, ..none },
        Entry { price: MARK + 5, ..none },
        Entry { price: MAX_PRICE + TICK, ..none },
        Entry { side: 2, ..none },
        Entry { kind: 7, ..none },
        Entry { tif: 9, ..none },
        Entry { flags: 0x40, ..none },
        Entry { flags: 0b1100, ..none },
    ] {
        let out = s.raw(ALICE, &plain(bad.side, bad.price, bad.qty, bad.kind, bad.tif, bad.flags));
        let text = revert_reason(&out);
        assert!(text.starts_with("placeOrder: "), "{text}");
        s.refused_both(bad, &text);
    }
    storage::set_in_liquidation_for_test(&mut s.ctx, ALICE, true).unwrap();
    s.refused_both(none, E_2023);
    s.refused_both(entry(d, 10), E_2023);
}

/// Trading status, a stale price and the minimum notional: an entry with good triggers is refused
/// with the text `placeOrder` gives the same order (§8).
#[test]
fn market_state_refusals_are_place_orders() {
    let d = Dir(BUY);
    for what in ["reduce-only", "halted", "stale", "minimum notional"] {
        let mut s = Sim::with_key();
        match what {
            "reduce-only" => drop(s.ok(ADMIN, &status_call(1))),
            "halted" => drop(s.ok(ADMIN, &status_call(2))),
            "stale" => {
                // More than 3 push intervals without a price. The signature expires with the
                // clock, so only the direct selector is compared here.
                s.ctx.block.timestamp += U256::from(10 * INTERVAL);
            }
            _ => {
                let min = setMarketMinNotionalCall { marketId: M, minNotional: 1_000_000_001 };
                s.ok(ADMIN, &min.abi_encode()); // 10 at $100 is $1,000
            }
        }
        let e = entry(d, 10);
        let out = s.raw(ALICE, &plain(e.side, e.price, e.qty, e.kind, e.tif, e.flags));
        let text = revert_reason(&out);
        assert!(text.starts_with("placeOrder: "), "{what}: {text}");
        if what == "stale" {
            s.refused(ALICE, &e.call(), &text);
        } else {
            s.refused_both(e, &text);
        }
    }
}

/// The signed twin: the id is `keccak256(signature)`, no nonce moves, it logs what the direct one
/// does and costs the same; the signature is spent by success as well.
#[test]
fn the_signed_twin_places_the_same_entry() {
    for d in DIRS {
        let mut s = Sim::with_key();
        let e = entry(d, 10).flags(EXPIRE_TAKER);
        let (input, sig) = signed(&s, e, 1);
        let c = s.ok(BOB, &input); // anyone may relay
        let id = Id(keccak256(sig).0);
        assert_eq!((c.id(), c.gas), (id, 600_000));
        let mut want = announced(ALICE, e, id);
        want.push(Ev::Rested { user: ALICE, id, price: MARK, qty: 10 });
        assert_eq!(c.evs, want);
        assert_eq!(s.nonce(ALICE), 0);
        s.refused(BOB, &input, E_DUP);
        // Its legs follow the same rule as any entry's.
        let c = s.take(BOB, d.close(), MARK, 10);
        assert_eq!(c.resolutions(), vec![(id, 10, ARMED)]);
        s.assert_legs(ALICE, e, id, 10);
    }
}

/// Both triggers (and everything else) are signed: a relayer that changes or drops one invalidates
/// the signature, and nothing is burned.
#[test]
fn the_triggers_are_covered_by_the_signature() {
    let d = Dir(BUY);
    let mut s = Sim::with_key();
    let e = entry(d, 10);
    let (_, sig) = signed(&s, e, 0);
    for t in [
        e.tp(0),
        e.sl(0),
        e.tp(d.p(510)),
        e.sl(d.p(-510)),
        Entry { tp: e.sl, sl: e.tp, ..e },
        e.at(MARK - TICK),
        e.flags(EXPIRE_BOTH),
        Entry { qty: 11, ..e },
    ] {
        s.refused(
            DAVE,
            &signed_call(M, t, [0; 16], 1, sig),
            "placeOrderWithTpslSigned: signature verification failed",
        );
    }
    s.ok(DAVE, &signed_call(M, e, [0; 16], 1, sig));
}

/// Burn order and key scope as `placeOrderSigned` (TS-3b): the scope refusal keeps
/// `placeOrder`'s text, comes after the burn and before every rule of the placement.
#[test]
fn a_scoped_key_is_refused_after_the_burn_and_before_the_triggers() {
    let d = Dir(BUY);
    let mut s = Sim::new();
    // The key may trade market 2 (a copy of market 1) only.
    let mut other = storage::load_market(&mut s.ctx, M).unwrap().unwrap();
    other.market_id = 2;
    crate::tests::save_live_market(&mut s.ctx, &other).unwrap();
    s.ok(
        ALICE,
        &registerApiKeyWithPermissionsCall {
            keyId: 1,
            pubkey: key().verifying_key().to_bytes().into(),
            expiry: 0,
            permissions: 0,
            marketIds: vec![2],
        }
        .abi_encode(),
    );
    for (salt, e) in [entry(d, 10), entry(d, 10).tp(0).sl(0), entry(d, 0)].into_iter().enumerate()
    {
        let (input, _) = signed(&s, e, salt as u8);
        s.refused_signed(&input, E_KEY_SCOPE);
    }
}

/// The two selectors' own calldata texts, and the view's.
#[test]
fn truncated_calldata_is_refused_by_name() {
    let mut s = Sim::with_key();
    let e = entry(Dir(BUY), 10);
    let direct = e.call();
    s.refused(ALICE, &direct[..direct.len() - 32], "placeOrderWithTpsl: invalid calldata");
    let (sg, _) = signed(&s, e, 0);
    s.refused(DAVE, &sg[..4 + 32 * 10], "placeOrderWithTpslSigned: invalid calldata");
    let out = s.view(&getOrderTpslCall::SELECTOR);
    assert_eq!(revert_reason(&out), "getOrderTpsl: invalid calldata");
}

/// `asSubAccount(sub, placeOrderWithTpsl)`: the entry, its events and later its legs are the
/// sub-account's.
#[test]
fn a_sub_account_places_an_entry_with_tpsl() {
    let d = Dir(BUY);
    let mut s = Sim::new();
    let c = s.ok(ALICE, &createSubAccountCall { name: "s0".into() }.abi_encode());
    let sub = createSubAccountCall::abi_decode_returns(&c.ret).unwrap();
    JournalTr::load_account(s.ctx.journal_mut(), sub).unwrap();
    s.users.push(sub);
    s.ok(
        ALICE,
        &internalTransferCall { to: sub, fromWallet: 1, toWallet: 1, amount: 100_000_000_000 }
            .abi_encode(),
    );
    let e = entry(d, 10);
    let c = s.ok(ALICE, &asSubAccountCall { subAccount: sub, data: e.call().into() }.abi_encode());
    let id = oid(sub, 0);
    let mut want = announced(sub, e, id);
    want.push(Ev::Rested { user: sub, id, price: MARK, qty: 10 });
    assert_eq!(c.evs, want);
    s.take(BOB, SELL, MARK, 10);
    s.assert_legs(sub, e, id, 10);
    assert_eq!((s.algos(sub).len(), s.algos(ALICE).len()), (2, 0));
    // Only the unsigned selector is on the whitelist.
    let (input, _) = signed(&s, e, 0);
    let wrapped = asSubAccountCall { subAccount: sub, data: input.into() }.abi_encode();
    let out = s.raw(ALICE, &wrapped);
    assert!(revert_reason(&out).starts_with("asSubAccount: "), "{}", revert_reason(&out));
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// §2 The ends of an entry (spec §5)
// ═════════════════════════════════════════════════════════════════════════════════════════════

impl Sim {
    /// A call's events without `AccountBalanceChanged` (whose place [`Sim::check_stream`] holds on
    /// every call) and without those this file has no opinion on.
    fn flow(c: &Call) -> Vec<Ev> {
        c.evs
            .iter()
            .copied()
            .filter(|e| !matches!(e, Ev::Balance(_) | Ev::Other(_)))
            .collect()
    }
}

// ── A. The taker ends in its own placement ───────────────────────────────────────────────────

/// A taker that fills in full, whatever its kind: no terminal event, `OrderTpslResolved` and the
/// legs after its own `PositionChanged`, as the call's last rows.
#[test]
fn a_taker_filled_in_full_arms_its_legs_after_its_position_row() {
    for d in DIRS {
        let b = entry(d, 10);
        for e in [b, b.tif(IOC), b.tif(FOK), b.market(), b.sl(0), b.tp(0), b.flags(EXPIRE_BOTH)] {
            let mut s = Sim::new();
            let maker = s.rest(BOB, d.close(), MARK, 10);
            let (id, c) = s.enter(ALICE, e);
            let mut want = announced(ALICE, e, id);
            want.push(Ev::Trade {
                taker: ALICE,
                maker: BOB,
                taker_id: id,
                maker_id: maker,
                price: MARK,
                qty: 10,
            });
            want.extend(moved(BOB, -10 * d.sign(), 0));
            want.extend(moved(ALICE, 10 * d.sign(), 0));
            want.extend(resolved(ALICE, e, id, 10, ARMED));
            assert_eq!(c.evs, want, "{e:?}");
            assert!(s.book_gone(id));
            s.assert_legs(ALICE, e, id, 10);
            // The owner's list holds the legs, the take-profit first.
            let (tp_id, sl_id) = leg_ids(id);
            let mut legs = vec![tp_id, sl_id];
            legs.retain(|&l| s.algo(l).is_some());
            assert_eq!(legs.len(), e.legs());
            assert_eq!(s.algos(ALICE), legs);
        }
    }
}

/// A taker that fills in part and expires: `OrderExpired`, then the legs for the filled part.
#[test]
fn a_taker_filled_in_part_arms_the_filled_part_after_order_expired() {
    for d in DIRS {
        for e in [entry(d, 10).tif(IOC), entry(d, 10).market()] {
            let mut s = Sim::new();
            s.rest(BOB, d.close(), MARK, 4);
            let (id, c) = s.enter(ALICE, e);
            let tail = &c.evs[c.evs.len() - 4..];
            let mut want = vec![Ev::Expired { user: ALICE, id, filled: 4, expired: 6, reason: 0 }];
            want.extend(resolved(ALICE, e, id, 4, ARMED));
            assert_eq!(tail, want);
            assert_eq!(c.evs[c.evs.len() - 5], Ev::Position {
                user: ALICE,
                amount: 4 * d.sign(),
                closed: 0
            });
            s.assert_legs(ALICE, e, id, 4);
        }
    }
}

/// A taker that fills nothing: `NotFilled`, no conditional.
#[test]
fn a_taker_that_fills_nothing_drops_its_triggers() {
    for d in DIRS {
        for e in [entry(d, 10).tif(IOC), entry(d, 10).market()] {
            let mut s = Sim::new();
            let (id, c) = s.enter(ALICE, e);
            let mut want = announced(ALICE, e, id);
            want.push(Ev::Expired { user: ALICE, id, filled: 0, expired: 10, reason: 0 });
            want.extend(resolved(ALICE, e, id, 0, NOT_FILLED));
            assert_eq!(c.evs, want);
            assert!(s.algos(ALICE).is_empty());
            assert_eq!(s.tpsl(id), NO_TPSL);
        }
    }
}

/// A GTC that self-trade prevention stops at its owner's own order (EXPIRE_TAKER) ends there,
/// `OrderExpired` reason 9 — after 4 fills or none.
#[test]
fn a_taker_stopped_by_stp_resolves_after_its_expiry() {
    for d in DIRS {
        for filled in [0, 4] {
            let mut s = Sim::new();
            if filled > 0 {
                s.rest(BOB, d.close(), MARK, filled);
            }
            let own = s.rest(ALICE, d.close(), d.p(10), 5);
            let e = entry(d, 10).at(d.p(20)).flags(EXPIRE_TAKER);
            let (id, c) = s.enter(ALICE, e);
            let expired =
                Ev::Expired { user: ALICE, id, filled, expired: 10 - filled, reason: R_STP };
            let outcome = if filled > 0 { ARMED } else { NOT_FILLED };
            let mut want = vec![expired];
            want.extend(resolved(ALICE, e, id, filled, outcome));
            assert_eq!(c.evs[c.at(expired)..], want);
            assert!(!s.book_gone(own), "EXPIRE_TAKER leaves the resting order");
        }
    }
}

/// A marketable GTC that fills in part and RESTS has not ended: nothing is resolved, and the
/// remainder keeps its triggers.
#[test]
fn a_taker_whose_remainder_rests_keeps_its_triggers() {
    for d in DIRS {
        let mut s = Sim::new();
        s.rest(BOB, d.close(), MARK, 4);
        let e = entry(d, 10);
        let (id, c) = s.enter(ALICE, e);
        assert_eq!(*c.evs.last().unwrap(), Ev::Rested { user: ALICE, id, price: MARK, qty: 6 });
        assert!(c.resolutions().is_empty());
        assert!(s.algos(ALICE).is_empty(), "the filled 4 have no TP/SL while the rest is open");
        // The remaining 6 fill in BOB's call: legs for all 10, the taker's 4 included.
        let c = s.take(BOB, d.close(), MARK, 6);
        assert_eq!(c.resolutions(), vec![(id, 10, ARMED)]);
        s.assert_legs(ALICE, e, id, 10);
    }
}

// ── B. A maker, inside somebody else's call ──────────────────────────────────────────────────

/// A partial fill of a resting entry says nothing about its TP/SL; the fill that completes it
/// resolves it at the end of the match: after the maker's own rows, before the taker's.
#[test]
fn a_maker_filled_in_full_arms_its_legs_in_the_takers_call() {
    for d in DIRS {
        let mut s = Sim::new();
        let e = entry(d, 10);
        let id = s.rest_entry(ALICE, e);
        for (fill, left) in [(3, 7), (3, 4)] {
            let c = s.take(BOB, d.close(), MARK, fill);
            assert!(c.resolutions().is_empty());
            assert!(s.algos(ALICE).is_empty());
            assert_eq!(s.tpsl(id).0, e.tp, "still attached with {left} left");
        }
        let c = s.take(CAROL, d.close(), MARK, 4);
        let taker = c.id();
        let sign = d.sign();
        let mut want = vec![
            Ev::Placed {
                user: CAROL,
                id: taker,
                side: d.close(),
                price: MARK,
                qty: 4,
                kind: LIMIT,
                tif: IOC,
                flags: 0,
            },
            Ev::Trade {
                taker: CAROL,
                maker: ALICE,
                taker_id: taker,
                maker_id: id,
                price: MARK,
                qty: 4,
            },
        ];
        want.extend(moved(ALICE, 10 * sign, 0));
        want.extend(resolved(ALICE, e, id, 10, ARMED));
        want.extend(moved(CAROL, -4 * sign, 0));
        assert_eq!(c.evs, want);
        s.assert_legs(ALICE, e, id, 10);
    }
}

/// Several entries completed by one taker resolve in the order the walk met them — price, then
/// time — whoever owns them.
#[test]
fn makers_resolve_in_walk_order() {
    for d in DIRS {
        let mut s = Sim::new();
        // The second-best price first, so that arrival order and walk order differ.
        let a2 = s.rest_entry(ALICE, entry(d, 2).at(d.p(-10)));
        let c1 = s.rest_entry(CAROL, entry(d, 3));
        let a1 = s.rest_entry(ALICE, entry(d, 4));
        let c = s.take(BOB, d.close(), d.p(-10), 9);
        // ALICE's position is 4 + 2 = 6 at the end of the match; each entry opened its own part.
        assert_eq!(c.resolutions(), vec![(c1, 3, ARMED), (a1, 4, ARMED), (a2, 2, ARMED)]);
        assert_eq!(s.algos(ALICE), [leg_ids(a1), leg_ids(a2)].map(|(t, l)| [t, l]).concat());
        // All of it after the last maker row and before the taker's.
        let last_maker = c.at(Ev::Position { user: ALICE, amount: 6 * d.sign(), closed: 0 });
        let taker = c.at(Ev::Balance(BOB));
        let first = c.at(Ev::Resolved { user: CAROL, id: c1, qty: 3, outcome: ARMED });
        let last = c.at(Ev::Resolved { user: ALICE, id: a2, qty: 2, outcome: ARMED });
        assert!(last_maker < first && last < taker, "{:#?}", c.evs);
    }
}

// ── B, C, D: a resting entry removed ─────────────────────────────────────────────────────────

/// Every way a resting entry is removed before it fills in full.
#[derive(Clone, Copy, Debug, PartialEq)]
enum End {
    /// `cancelOrder`, `batchCancelOrders`, `modifyOrders`.
    Cancel,
    BatchCancel,
    Modify,
    /// The owner's own taker needs the margin the entry holds.
    Cover,
    /// The mark moves the band past the entry's price.
    Band,
    /// The owner's own taker meets it (EXPIRE_MAKER).
    Stp,
    /// A taker meets it while its owner cannot carry the fill (K9).
    Insolvent,
    /// A taker meets it while its owner is in liquidation.
    Frozen,
    MarketCancel,
    CancelAll,
    Liquidation,
    Adl,
}

/// Removes ALICE's resting entry (10 at the mark, `filled` of them filled) by `end`. ALICE also
/// holds a far stop of her own, which tells the paths that clear her conditionals from the others.
/// Returns the simulation, the entry, its id, the far stop's id and the call that ended it.
fn end_by(d: Dir, end: End, filled: u64) -> (Sim, Entry, Id, Id, Call) {
    let mut s = Sim::new();
    let mut e = entry(d, 10);
    // Ends that move the mark: triggers far enough not to fire first, and a ±50 % band where the
    // entry must stay in it.
    if matches!(end, End::Band | End::Liquidation | End::Adl) {
        e = e.tp(d.p(4_000)).sl(d.p(-4_000));
    }
    if matches!(end, End::Liquidation | End::Adl) {
        s.ok(ADMIN, &update_market(1_000_000, MAX_PRICE, 5_000));
    }
    // The liquidated side trades at 3x, everybody else at 1x.
    match end {
        End::Liquidation | End::Insolvent => s.leverage(ALICE, 3),
        End::Adl => s.leverage(CAROL, 3),
        _ => {}
    }
    let id = s.rest_entry(ALICE, e);
    if filled > 0 {
        let c = s.take(CAROL, d.close(), MARK, filled);
        assert_eq!(c.filled(c.id()), filled);
    } else if matches!(end, End::Liquidation | End::Adl) {
        // These two need a position; it is not one the entry opened.
        let lev = if end == End::Liquidation { 3 } else { 1 };
        s.seed_with_book(ALICE, 4 * d.sign(), lev);
        s.seed_with_book(CAROL, -4 * d.sign(), 4 - lev);
    }
    let far = s.stop(ALICE, d.close(), d.p(-4_900), 1);
    let c = match end {
        End::Cancel => s.ok(ALICE, &cancel(id)),
        End::BatchCancel => s.ok(ALICE, &batch_cancel(&[id])),
        End::Modify => s.ok(ALICE, &modify(&[id], vec![item(d.open(), d.p(-20), 6, GTC)])),
        End::Cover => {
            // CAROL quotes 5; ALICE takes them for 5 · $100.10 (or $99.90) of margin at 1x. Her
            // entry holds (10 − filled) · $100 ≥ $600, so $700 covers one of the two.
            s.rest(CAROL, d.close(), d.p(10), 5);
            s.set_wallet(ALICE, 700_000_000);
            s.ok(ALICE, &plain(d.open(), d.p(10), 5, LIMIT, IOC, 0))
        }
        // BUY: 10_000 is above 8_800 · 1.1 = 9_680. SELL: below 11_200 · 0.9 = 10_080.
        End::Band => s.tick(d.p(-1_200)),
        End::Stp => s.ok(ALICE, &plain(d.close(), MARK, 1, LIMIT, IOC, 0)),
        End::Insolvent => {
            // 4 at 3x hold $133.33 of margin; 10 would need $166.67 of maintenance.
            s.set_wallet(ALICE, 0);
            s.take(BOB, d.close(), MARK, 6)
        }
        End::Frozen => {
            storage::set_in_liquidation_for_test(&mut s.ctx, ALICE, true).unwrap();
            s.take(BOB, d.close(), MARK, 6)
        }
        End::MarketCancel => {
            s.ok(ADMIN, &status_call(2));
            s.ok(ADMIN, &cancelMarketOrdersCall { marketId: M }.abi_encode())
        }
        End::CancelAll => s.ok(ALICE, &cancel_all()),
        // At 3x, 22 % against her: $33.33 − $22 < (100 ∓ 22) / 6.
        End::Liquidation => s.tick(d.p(-2_200)),
        // CAROL is the 3x loser, ALICE the only opposite holder: the empty book leaves it to ADL.
        End::Adl => s.tick(d.p(2_200)),
    };
    (s, e, id, far, c)
}

impl Sim {
    pub(super) fn leverage(&mut self, u: Address, leverage: u64) {
        self.ok(u, &setLeverageCall { marketId: self.m, leverage }.abi_encode());
    }

    /// [`Sim::seed`] for an account that already has resting orders: its book aggregates stay.
    fn seed_with_book(&mut self, u: Address, amount: i64, leverage: u64) {
        let old = self.pos(u);
        self.seed(u, amount, leverage);
        let mut p = self.pos(u);
        p.total_buy_qty = old.total_buy_qty;
        p.total_buy_notional = old.total_buy_notional;
        p.total_sell_qty = old.total_sell_qty;
        p.total_sell_notional = old.total_sell_notional;
        let why = AccountUpdateReason::Adjustment;
        storage::save_position(&mut self.ctx, u, self.m, &p, why).unwrap();
        take_logs(&mut self.ctx);
    }
}

/// Ends the entry by `end` with nothing and with 4 of 10 filled, and checks: the `OrderCancelled`
/// reason; the outcome and quantity; where the resolution comes; the legs; what became of ALICE's
/// own stop; that the entry is gone and its view is zeros.
fn ends(end: End, reason: u8, clears: bool, in_match: bool) {
    for d in DIRS {
        for filled in [0, 4] {
            let tag = format!("{end:?} {d:?} filled {filled}");
            let (mut s, e, id, far, c) = end_by(d, end, filled);
            let (outcome, qty) = match filled {
                _ if clears => (CLEARED, 0),
                0 => (NOT_FILLED, 0),
                f => (ARMED, f),
            };
            assert_eq!(c.resolutions(), vec![(id, qty, outcome)], "{tag}");
            let cancelled = Ev::Cancelled { user: ALICE, id, reason };
            let at = c.at(cancelled);
            assert_eq!(c.cancels().iter().filter(|x| x.0 == id).count(), 1, "{tag}");
            let resolution = c.at(Ev::Resolved { user: ALICE, id, qty, outcome });
            if in_match {
                assert!(resolution > at, "{tag}: later in the same call");
            } else {
                assert_eq!(resolution, at + 1, "{tag}: directly after its OrderCancelled");
            }
            assert!(s.book_gone(id), "{tag}");
            let (tp_id, sl_id) = leg_ids(id);
            let own = c.algo_cancels();
            if outcome == ARMED {
                s.assert_legs(ALICE, e, id, qty);
            } else {
                assert!(s.algo(tp_id).is_none() && s.algo(sl_id).is_none(), "{tag}");
                assert_eq!(s.tpsl(id), NO_TPSL, "{tag}");
            }
            // The far stop goes only where the account's conditionals are cleared as well.
            if clears {
                assert_eq!(own, vec![(far, reason)], "{tag}");
                assert!(c.at(Ev::AlgoCancelled { user: ALICE, id: far, reason }) > resolution);
            } else {
                assert!(own.is_empty(), "{tag}");
                assert!(s.algo(far).is_some(), "{tag}");
            }
        }
    }
}

#[test]
fn end_cancel_order() {
    ends(End::Cancel, R_USER, false, false);
}

#[test]
fn end_batch_cancel() {
    ends(End::BatchCancel, R_USER, false, false);
}

#[test]
fn end_modify_orders() {
    ends(End::Modify, R_USER, false, false);
}

#[test]
fn end_taker_margin_cover() {
    ends(End::Cover, R_COVER, false, false);
}

#[test]
fn end_price_band_expiry() {
    ends(End::Band, R_BAND, false, false);
}

#[test]
fn end_self_trade_prevention() {
    ends(End::Stp, R_STP, false, true);
}

#[test]
fn end_maker_insolvent() {
    ends(End::Insolvent, R_INSOLVENT, false, true);
}

/// v0.3: a maker cancelled in a match because its owner is in liquidation (reason 3) arms like
/// any other. That cancel does not clear the account's conditionals.
#[test]
fn end_maker_in_liquidation() {
    ends(End::Frozen, R_LIQUIDATION, false, true);
}

#[test]
fn end_cancel_market_orders() {
    ends(End::MarketCancel, R_MARKET, true, false);
}

#[test]
fn end_cancel_all_orders() {
    ends(End::CancelAll, R_USER, true, false);
}

#[test]
fn end_liquidation() {
    ends(End::Liquidation, R_LIQUIDATION, true, false);
}

#[test]
fn end_adl_winner() {
    ends(End::Adl, R_ADL, true, false);
}

/// The exact stream of a cancel: `OrderCancelled`, `OrderTpslResolved`, the legs. Nothing else.
#[test]
fn the_rows_of_a_cancelled_entry() {
    for d in DIRS {
        for filled in [0, 4] {
            let (_, e, id, _, c) = end_by(d, End::Cancel, filled);
            let mut want = vec![Ev::Cancelled { user: ALICE, id, reason: R_USER }];
            let outcome = if filled > 0 { ARMED } else { NOT_FILLED };
            want.extend(resolved(ALICE, e, id, filled, outcome));
            assert_eq!(c.evs, want);
        }
    }
}

/// A maker cancelled inside a match: its `OrderTpslResolved` comes at the end of the match, after
/// the last maker row and before the taker's own rows.
#[test]
fn an_entry_cancelled_in_a_match_resolves_at_the_end_of_it() {
    for d in DIRS {
        let mut s = Sim::new();
        let e = entry(d, 10);
        let id = s.rest_entry(ALICE, e);
        s.take(CAROL, d.close(), MARK, 4);
        s.rest(BOB, d.open(), d.p(-10), 1);
        // ALICE's own order closes 1: it meets her entry first (cancelled, reason 9), then BOB.
        let c = s.ok(ALICE, &plain(d.close(), d.p(-10), 1, LIMIT, IOC, 0));
        let sign = d.sign();
        let cancelled = c.at(Ev::Cancelled { user: ALICE, id, reason: R_STP });
        let bob = c.at(Ev::Position { user: BOB, amount: sign, closed: 0 });
        // min(opened 4, |position| 3) = 3: the position is the one the match saved.
        let r = c.at(Ev::Resolved { user: ALICE, id, qty: 3, outcome: ARMED });
        let own = c.at(Ev::Position { user: ALICE, amount: 3 * sign, closed: 1 });
        assert!(cancelled < bob && bob < r && r < own, "{:#?}", c.evs);
        s.assert_legs(ALICE, e, id, 3);
    }
}

/// The taker's margin cover cancels an entry between its own fills and its own rows, and the
/// entry's rows never split them.
#[test]
fn the_rows_of_a_covered_entry() {
    for d in DIRS {
        let (_, e, id, _, c) = end_by(d, End::Cover, 4);
        let sign = d.sign();
        let mut want = vec![Ev::Cancelled { user: ALICE, id, reason: R_COVER }];
        want.extend(resolved(ALICE, e, id, 4, ARMED));
        want.extend(moved(ALICE, 9 * sign, 0));
        let at = c.at(want[0]);
        assert_eq!(c.evs[at..], want);
    }
}

/// `modifyOrders` on an entry is a cancel: the filled part gets its legs, the replacement carries
/// no TP/SL.
#[test]
fn a_modify_arms_the_filled_part_and_the_replacement_is_plain() {
    for d in DIRS {
        let (mut s, _, id, far, c) = end_by(d, End::Modify, 4);
        let (tp_id, sl_id) = leg_ids(id);
        let placed: Vec<Id> = c
            .evs
            .iter()
            .filter_map(|e| if let Ev::Placed { id, .. } = e { Some(*id) } else { None })
            .collect();
        assert_eq!(placed.len(), 1);
        assert_eq!(s.tpsl(placed[0]), NO_TPSL);
        assert!(!s.book_gone(placed[0]));
        assert_eq!(s.algos(ALICE), vec![far, tp_id, sl_id]);
        // Filling the replacement creates nothing.
        let c = s.take(BOB, d.close(), d.p(-20), 6);
        assert!(c.resolutions().is_empty());
        assert_eq!(s.algos(ALICE).len(), 3);
    }
}

/// `cancelAllOrders` over two entries, a plain order and the legs of a third entry: each entry's
/// `OrderTpslResolved` directly follows its own `OrderCancelled`, then come the conditionals, all
/// with reason 0. The counts are the orders', and nothing is left.
#[test]
fn cancel_all_clears_entries_and_legs() {
    let d = Dir(BUY);
    let mut s = Sim::new();
    let done = s.rest_entry(ALICE, entry(d, 5));
    s.take(BOB, SELL, MARK, 5);
    let (tp_id, sl_id) = leg_ids(done);
    let part = s.rest_entry(ALICE, entry(d, 10));
    s.take(BOB, SELL, MARK, 4);
    let plain_id = s.rest(ALICE, BUY, 9_990, 1);
    let deep = s.rest_entry(ALICE, entry(d, 3).at(9_980).tp(0));
    let sell = s.rest_entry(ALICE, entry(Dir(SELL), 2).at(10_200).tp(9_600).sl(10_700));
    let c = s.ok(ALICE, &cancel_all());
    let off = |id| Ev::Cancelled { user: ALICE, id, reason: R_USER };
    let gone = |id| Ev::Resolved { user: ALICE, id, qty: 0, outcome: CLEARED };
    let leg = |id| Ev::AlgoCancelled { user: ALICE, id, reason: R_USER };
    assert_eq!(
        c.evs,
        vec![
            off(part), gone(part), off(plain_id), off(deep), gone(deep), // buys, best first
            off(sell), gone(sell),
            leg(tp_id), leg(sl_id),
        ]
    );
    let r = cancelAllOrdersCall::abi_decode_returns(&c.ret).unwrap();
    assert_eq!((r.cancelledOrders, r.cancelledAlgoOrders), (4, 2));
    assert_eq!(s.amount(ALICE), 9, "the position stays, without any TP/SL");
}

/// A liquidation clears the loser's entries (3) and the ADL winner's (8) in one tick, armed legs
/// included, and creates no leg for either.
#[test]
fn liquidation_and_adl_clear_entries_and_legs_of_both_sides() {
    for d in DIRS {
        let other = Dir(d.close());
        let mut s = Sim::new();
        s.ok(ADMIN, &update_market(1_000_000, MAX_PRICE, 5_000));
        s.leverage(ALICE, 3);
        let wide = |x: Dir, q| entry(x, q).tp(x.p(4_000)).sl(x.p(-4_000));
        // ALICE and BOB trade 6: both have armed legs (she as a maker, he as a taker).
        let a1 = s.rest_entry(ALICE, wide(d, 6));
        let (b1, _) = s.enter(BOB, wide(other, 6).tif(IOC));
        // Both rest another entry: hers part filled by BOB's IOC, his untouched.
        let a2 = s.rest_entry(ALICE, wide(d, 5));
        s.take(BOB, d.close(), MARK, 2);
        let b2 = s.rest_entry(BOB, wide(other, 5).at(d.p(100)));
        assert_eq!((s.amount(ALICE), s.amount(BOB)), (8 * d.sign(), -8 * d.sign()));

        let c = s.tick(d.p(-2_200));
        assert_eq!((s.amount(ALICE), s.amount(BOB)), (0, 0), "ADL closed both");
        assert!(c.evs.contains(&Ev::Adl { loser: ALICE, winner: BOB, qty: 8 }));
        assert_eq!(c.cancels(), vec![(a2, R_LIQUIDATION), (b2, R_ADL)]);
        assert_eq!(c.resolutions(), vec![(a2, 0, CLEARED), (b2, 0, CLEARED)]);
        let ((a_tp, a_sl), (b_tp, b_sl)) = (leg_ids(a1), leg_ids(b1));
        assert_eq!(
            c.algo_cancels(),
            vec![(a_tp, R_LIQUIDATION), (a_sl, R_LIQUIDATION), (b_tp, R_ADL), (b_sl, R_ADL)]
        );
        assert!(s.algos(ALICE).is_empty() && s.algos(BOB).is_empty());
    }
}

// ── Creation is never refused ────────────────────────────────────────────────────────────────

/// Legs are created on a halted market, and after an `updateMarket` that would refuse the same
/// conditional at placement (quantity above `maxQuantity`, trigger above `maxPrice`).
#[test]
fn legs_are_created_whatever_the_market_became() {
    let d = Dir(BUY);
    let e = entry(d, 20);
    let setups: [(Vec<u8>, &str); 3] = [
        (status_call(2), "placeAlgoOrder: market halted"),
        (update_market(5, MAX_PRICE, 0), "placeAlgoOrder: quantity exceeds maxQuantity"),
        (update_market(1_000_000, 10_100, 0), "placeAlgoOrder: triggerPrice exceeds maxPrice"),
    ];
    for (change, text) in setups {
        let mut s = Sim::new();
        let id = s.rest_entry(ALICE, e);
        s.take(BOB, SELL, MARK, 8);
        s.ok(ADMIN, &change);
        // The same take-profit by hand is refused…
        s.refused(ALICE, &algo(TAKE_PROFIT_MARKET, SELL, e.tp, 0, 8, RO), text);
        // …the engine's is not.
        let c = s.ok(ALICE, &cancel(id));
        assert_eq!(c.resolutions(), vec![(id, 8, ARMED)], "{text}");
        s.assert_legs(ALICE, e, id, 8);
    }
}

/// A trigger the mark already satisfies when the entry ends is created all the same
/// (`placeAlgoOrder` would refuse it), and the next sweep fires it. The entry is a bid 1 % under
/// the mark with its take-profit half-way: legitimate while it rests (§3).
#[test]
fn a_leg_whose_trigger_is_already_met_is_created_and_fires_on_the_next_push() {
    for d in DIRS {
        let mut s = Sim::new();
        let e = entry(d, 6).at(d.p(-100)).tp(d.p(-50));
        let id = s.rest_entry(ALICE, e);
        let c = s.take(BOB, d.close(), d.p(-100), 6);
        assert_eq!(c.resolutions(), vec![(id, 6, ARMED)]);
        assert!(c.triggered().is_empty());
        s.assert_legs(ALICE, e, id, 6);
        let (tp_id, _) = leg_ids(id);
        s.rest(CAROL, d.open(), d.p(-20), 6);
        let c = s.tick(MARK);
        assert_eq!(c.triggered(), vec![tp_id]);
        assert_eq!((c.filled(tp_id), s.amount(ALICE)), (6, 0));
        assert!(s.algos(ALICE).is_empty());
    }
}

/// A price push that expires a part-filled entry out of band creates its legs in the same call,
/// in the band-expiry step; the stop it already passed closes the position in this push or the
/// next one, never leaving the entry unresolved.
#[test]
fn a_band_expiry_past_the_stop_arms_it_and_it_fires_by_the_next_push() {
    for d in DIRS {
        let mut s = Sim::new();
        // The stop is 5 % away; the push goes 12 %, past it and past the band.
        let id = s.rest_entry(ALICE, entry(d, 10));
        s.take(BOB, d.close(), MARK, 4);
        s.rest(CAROL, d.open(), d.p(-1_250), 4);
        let (_, sl_id) = leg_ids(id);
        let c = s.tick(d.p(-1_200));
        assert_eq!(c.cancels(), vec![(id, R_BAND)]);
        assert_eq!(c.resolutions(), vec![(id, 4, ARMED)]);
        let c = if c.triggered().is_empty() { s.tick(d.p(-1_200)) } else { c };
        assert_eq!(c.triggered(), vec![sl_id]);
        assert_eq!(s.amount(ALICE), 0);
    }
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// §3 The quantity rule (spec §4)
// ═════════════════════════════════════════════════════════════════════════════════════════════
//
// Maker: each fill adds `fill − closed`. Taker: `|saved| − |stored|` in one direction, `|saved|`
// after a flip or from flat. A fill in a new position life starts the count again. At the end:
// `min(opened, |position|)`, or nothing if the position is another one.

/// `(stored position, entry quantity, legs' quantity)`: what a TAKER opened, with 10 to trade.
#[test]
fn a_taker_counts_what_it_added_to_the_position() {
    for d in DIRS {
        for (stored, qty, opened) in [
            (0, 10, 10),
            (5, 10, 10),  // 5 → 15: the 5 held before are not this entry's
            (-4, 10, 6),  // −4 → 6: a flip, |saved|
            (-1, 10, 9),  // −1 → 9
            (-10, 10, 0), // −10 → 0: closed exactly
            (-15, 10, 0), // −15 → −5: closed in part
        ] {
            let mut s = Sim::new();
            let e = entry(d, qty).tif(IOC);
            if stored != 0 {
                s.seed(ALICE, stored * d.sign(), 1);
            }
            s.rest(BOB, d.close(), MARK, 10);
            let (id, c) = s.enter(ALICE, e);
            assert_eq!(s.amount(ALICE), (stored + 10) * d.sign());
            let outcome = if opened > 0 { ARMED } else { NOTHING_OPEN };
            assert_eq!(c.resolutions(), vec![(id, opened, outcome)], "stored {stored}");
            assert_eq!(s.algos(ALICE).len(), if opened > 0 { 2 } else { 0 });
        }
    }
}

/// The same table for a MAKER completed by one fill of 10.
#[test]
fn a_maker_counts_its_fill_less_what_that_fill_closed() {
    for d in DIRS {
        for (stored, opened) in [(0, 10), (5, 10), (-4, 6), (-1, 9), (-10, 0), (-15, 0)] {
            let mut s = Sim::new();
            if stored != 0 {
                s.seed(ALICE, stored * d.sign(), 1);
            }
            let id = s.rest_entry(ALICE, entry(d, 10));
            let c = s.take(BOB, d.close(), MARK, 10);
            assert_eq!(s.amount(ALICE), (stored + 10) * d.sign());
            let outcome = if opened > 0 { ARMED } else { NOTHING_OPEN };
            assert_eq!(c.resolutions(), vec![(id, opened, outcome)], "stored {stored}");
        }
    }
}

/// A maker entry that closes an opposite 4 over two fills, then opens: 3 (closes 3), 3 (closes 1,
/// opens 2), 4 (opens 4). Legs for 6, not for the 10 it filled — also when the position is larger
/// than both by then (ALICE added 20 by another order), so that `|position|` caps nothing.
#[test]
fn an_entry_filled_across_a_flip_counts_only_the_new_side() {
    for d in DIRS {
        let mut s = Sim::new();
        s.seed(ALICE, -4 * d.sign(), 1);
        let e = entry(d, 10);
        let id = s.rest_entry(ALICE, e);
        for (fill, position) in [(3, -1), (3, 2)] {
            assert!(s.take(BOB, d.close(), MARK, fill).resolutions().is_empty());
            assert_eq!(s.amount(ALICE), position * d.sign());
        }
        s.trade(d, ALICE, d.open(), 20);
        let c = s.take(BOB, d.close(), MARK, 4);
        assert_eq!(s.amount(ALICE), 26 * d.sign());
        assert_eq!(c.resolutions(), vec![(id, 6, ARMED)]);
        s.assert_legs(ALICE, e, id, 6);
    }
}

/// Cancelled between the closing fills, the same entry has filled something but opened nothing.
#[test]
fn an_entry_that_only_closed_opened_nothing() {
    for d in DIRS {
        let mut s = Sim::new();
        s.seed(ALICE, -4 * d.sign(), 1);
        let id = s.rest_entry(ALICE, entry(d, 10));
        s.take(BOB, d.close(), MARK, 3);
        let c = s.ok(ALICE, &cancel(id));
        assert_eq!(c.resolutions(), vec![(id, 0, NOTHING_OPEN)]);
    }
}

/// Two entries of one maker filled by ONE taker over an opposite 4: the first (5) closes 4 and
/// opens 1, the second (5) opens 5. The position is 6, and each has its own part.
#[test]
fn two_entries_in_one_match_share_the_closing_leg_in_walk_order() {
    for d in DIRS {
        let mut s = Sim::new();
        s.seed(ALICE, -4 * d.sign(), 1);
        let first = s.rest_entry(ALICE, entry(d, 5));
        let second = s.rest_entry(ALICE, entry(d, 5).at(d.p(-10)));
        let c = s.take(BOB, d.close(), d.p(-10), 10);
        assert_eq!(s.amount(ALICE), 6 * d.sign());
        assert_eq!(c.resolutions(), vec![(first, 1, ARMED), (second, 5, ARMED)]);
    }
}

/// The position ends between two fills of one entry, and a new one is opened by other means: what
/// the entry opened into the first life no longer counts. 4 opened, all closed, 10 opened by a
/// plain order, 3 more filled by the entry, cancelled: legs for 3 — `min(4 + 3, 13)` would be 7.
#[test]
fn a_life_that_ends_between_two_fills_restarts_the_count() {
    for d in DIRS {
        let mut s = Sim::new();
        let e = entry(d, 20);
        let id = s.rest_entry(ALICE, e);
        s.take(BOB, d.close(), MARK, 4);
        s.trade(d, ALICE, d.close(), 4);
        assert_eq!(s.amount(ALICE), 0);
        s.trade(d, ALICE, d.open(), 10);
        s.take(BOB, d.close(), MARK, 3);
        assert_eq!(s.amount(ALICE), 13 * d.sign());
        let c = s.ok(ALICE, &cancel(id));
        assert_eq!(c.resolutions(), vec![(id, 3, ARMED)]);
        s.assert_legs(ALICE, e, id, 3);
    }
}

/// The same without the later fill: the entry opened nothing of the position that is open now, so
/// it puts no stop on it — although both are on its side and it had filled 4.
#[test]
fn an_entry_puts_no_stop_on_a_position_it_did_not_open() {
    for d in DIRS {
        let mut s = Sim::new();
        let id = s.rest_entry(ALICE, entry(d, 20));
        s.take(BOB, d.close(), MARK, 4);
        s.trade(d, ALICE, d.close(), 4);
        s.trade(d, ALICE, d.open(), 10);
        let c = s.ok(ALICE, &cancel(id));
        assert_eq!(c.resolutions(), vec![(id, 0, NOTHING_OPEN)]);
        assert!(s.algos(ALICE).is_empty());
    }
}

/// A position that was flipped away, and flipped back by the entry itself: 4 opened, 10 closed by
/// hand (position −6), then the entry fills 11: 6 close, 5 open. Legs for 5.
#[test]
fn an_entry_that_flips_the_position_back_counts_from_the_flip() {
    for d in DIRS {
        let mut s = Sim::new();
        let e = entry(d, 20);
        let id = s.rest_entry(ALICE, e);
        s.take(BOB, d.close(), MARK, 4);
        s.trade(d, ALICE, d.close(), 10);
        assert_eq!(s.amount(ALICE), -6 * d.sign());
        s.take(BOB, d.close(), MARK, 11);
        assert_eq!(s.amount(ALICE), 5 * d.sign());
        let c = s.ok(ALICE, &cancel(id));
        assert_eq!(c.resolutions(), vec![(id, 5, ARMED)]);
        s.assert_legs(ALICE, e, id, 5);
    }
}

/// Ended while the position is on the other side: nothing the entry opened is open.
#[test]
fn an_entry_ended_on_an_opposite_position_opens_nothing() {
    for d in DIRS {
        let mut s = Sim::new();
        let id = s.rest_entry(ALICE, entry(d, 20));
        s.take(BOB, d.close(), MARK, 4);
        s.trade(d, ALICE, d.close(), 10);
        let c = s.ok(ALICE, &cancel(id));
        assert_eq!(s.amount(ALICE), -6 * d.sign());
        assert_eq!(c.resolutions(), vec![(id, 0, NOTHING_OPEN)]);
    }
}

/// A manual reduction before the entry ends does not end the life: 10 opened, 7 sold, legs for
/// `min(10, 3)`.
#[test]
fn a_manual_reduction_caps_the_legs_at_the_position() {
    for d in DIRS {
        let mut s = Sim::new();
        let e = entry(d, 20);
        let id = s.rest_entry(ALICE, e);
        s.take(BOB, d.close(), MARK, 10);
        s.trade(d, ALICE, d.close(), 7);
        let c = s.ok(ALICE, &cancel(id));
        assert_eq!(c.resolutions(), vec![(id, 3, ARMED)]);
        s.assert_legs(ALICE, e, id, 3);
    }
}

/// Reduced and then grown again by other orders, within one life: 10 opened, 7 sold, 20 bought.
/// The rule is `min(opened, |position|)` = 10; the reduction is not attributed to anybody.
#[test]
fn a_reduction_that_is_made_good_does_not_lower_the_count() {
    for d in DIRS {
        let mut s = Sim::new();
        let id = s.rest_entry(ALICE, entry(d, 20));
        s.take(BOB, d.close(), MARK, 10);
        s.trade(d, ALICE, d.close(), 7);
        s.trade(d, ALICE, d.open(), 20);
        let c = s.ok(ALICE, &cancel(id));
        assert_eq!(c.resolutions(), vec![(id, 10, ARMED)]);
    }
}

/// Two entries on one position of 10 (4 and 6 opened), 5 sold by hand: each is capped at the
/// position alone, `min(4, 5)` and `min(6, 5)`.
#[test]
fn two_entries_on_one_position_are_capped_separately() {
    for d in DIRS {
        let mut s = Sim::new();
        let a = s.rest_entry(ALICE, entry(d, 20));
        let b = s.rest_entry(ALICE, entry(d, 20).at(d.p(-20)));
        s.take(BOB, d.close(), MARK, 4);
        s.ok(ALICE, &cancel(a)); // legs for 4 at once
        s.take(BOB, d.close(), d.p(-20), 6);
        s.trade(d, ALICE, d.close(), 5);
        let c = s.ok(ALICE, &cancel(b));
        assert_eq!(c.resolutions(), vec![(b, 5, ARMED)]);
        assert_eq!(s.algo_qty(leg_ids(a).0), Some(4), "the first pair is not touched");
    }
}

/// §10's self-FOK: position +5 with a pair of legs, ALICE's own ask of 10, BOB's ask of 10, a FOK
/// buy of 20 with TP/SL. Self-trade prevention does not apply to a FOK, so she fills herself:
/// +5 → −5 → +15. The call added |15| − |5| = 10 to the position, so its legs are for 10; the
/// position held before and after is one life, so the older pair stays.
///
/// Her ask carries TP/SL too. Whole (10, met first), the FOK completes it; part of a larger one
/// (15, met after BOB's better quote), 5 stay open and are cancelled later. Filled against
/// herself, it has opened nothing either way.
#[test]
fn a_self_filling_fok_counts_the_net_change() {
    for d in DIRS {
        for own_qty in [10, 15] {
            let mut s = Sim::new();
            s.rest(CAROL, d.close(), MARK, 5);
            let (old, _) = s.enter(ALICE, entry(d, 5));
            let own = s.rest_entry(ALICE, entry(Dir(d.close()), own_qty));
            s.rest(BOB, d.close(), if own_qty == 10 { d.p(10) } else { d.p(-10) }, 10);
            let e = entry(d, 20).at(d.p(10)).tif(FOK);
            let (id, c) = s.enter(ALICE, e);
            assert_eq!(s.amount(ALICE), 15 * d.sign());
            let mut want = vec![(id, 10, ARMED)];
            if own_qty == 10 {
                want.insert(0, (own, 0, NOTHING_OPEN));
            }
            assert_eq!(c.resolutions(), want);
            s.assert_legs(ALICE, e, id, 10);
            assert!(c.algo_cancels().is_empty());
            assert_eq!(s.algo_qty(leg_ids(old).0), Some(5));
            if own_qty == 15 {
                let c = s.ok(ALICE, &cancel(own));
                assert_eq!(c.resolutions(), vec![(own, 0, NOTHING_OPEN)]);
            }
        }
    }
}

/// The other half of the self-FOK: the owner's ask is only partly eaten. ALICE's ask of 30 (with
/// TP/SL) gives 10 to her own FOK of 10; nothing moved, so the FOK opened nothing, and the ask, on
/// a flat position, has opened nothing either. A later plain buy of 4 and the ask's cancel must not
/// put a stop on anything (finding E2 of the spec review).
#[test]
fn a_self_fill_adds_nothing_to_the_resting_entry() {
    for d in DIRS {
        let mut s = Sim::new();
        // The resting entry is on side `d`; the FOK is on the other one.
        let own = s.rest_entry(ALICE, entry(d, 30));
        let other = Dir(d.close());
        let (fok, c) = s.enter(ALICE, entry(other, 10).tif(FOK));
        assert_eq!(c.filled(fok), 10);
        assert_eq!((s.amount(ALICE), c.resolutions()), (0, vec![(fok, 0, NOTHING_OPEN)]));
        s.trade(d, ALICE, d.open(), 4);
        let c = s.ok(ALICE, &cancel(own));
        assert_eq!(c.resolutions(), vec![(own, 0, NOTHING_OPEN)]);
        assert!(s.algos(ALICE).is_empty());
    }
}

/// A resting entry filled in part by its owner's FOK and in part by others counts the others only.
#[test]
fn a_self_fill_next_to_real_fills_counts_the_real_ones() {
    for d in DIRS {
        let mut s = Sim::new();
        let e = entry(d, 30);
        let own = s.rest_entry(ALICE, e);
        s.take(BOB, d.close(), MARK, 6);
        // +6; the FOK of 10 against her own order nets to zero.
        s.ok(ALICE, &plain(d.close(), MARK, 10, LIMIT, FOK, 0));
        assert_eq!(s.amount(ALICE), 6 * d.sign());
        s.take(BOB, d.close(), MARK, 2);
        let c = s.ok(ALICE, &cancel(own));
        assert_eq!(c.resolutions(), vec![(own, 8, ARMED)]);
        s.assert_legs(ALICE, e, own, 8);
    }
}

/// An account's later positions are protected like its first: after a full round trip the next
/// entry's pair is bound to the new life. It survives an increase, fires, and closes.
#[test]
fn the_legs_of_a_second_position_work_like_the_first() {
    for d in DIRS {
        let (mut s, first) = protected(d, 0, entry(d, 5));
        let c = s.trade(d, ALICE, d.close(), 5);
        assert_eq!(c.algo_cancels().len(), 2);
        s.rest(BOB, d.close(), MARK, 8);
        let e = entry(d, 8);
        let (id, _) = s.enter(ALICE, e);
        assert_ne!(id, first);
        s.trade(d, ALICE, d.open(), 2);
        s.assert_legs(ALICE, e, id, 8);
        s.rest(CAROL, d.open(), d.p(-520), 50);
        let (tp_id, sl_id) = leg_ids(id);
        let c = s.tick(d.p(-500));
        assert_eq!((c.triggered(), c.filled(sl_id)), (vec![sl_id], 8));
        assert_eq!(c.algo_cancels(), vec![(tp_id, R_SIBLING)]);
        assert_eq!(s.amount(ALICE), 2 * d.sign());
    }
}

/// Opening from flat does not start a new life, a close does: legs of a first entry survive a
/// second one's fill, and the second is counted into the same life.
#[test]
fn entries_of_one_life_keep_each_others_legs() {
    for d in DIRS {
        let mut s = Sim::new();
        let (a, _) = {
            s.rest(BOB, d.close(), MARK, 5);
            s.enter(ALICE, entry(d, 5))
        };
        s.rest(BOB, d.close(), MARK, 7);
        let (b, c) = s.enter(ALICE, entry(d, 7));
        assert!(c.algo_cancels().is_empty());
        assert_eq!(c.resolutions(), vec![(b, 7, ARMED)]);
        assert_eq!(s.algo_qty(leg_ids(a).0), Some(5));
        assert_eq!(s.algos(ALICE).len(), 4);
    }
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// §4 Capacity (spec §4 "reserved at placement")
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// A price 1 % before the mark, where nothing in this section crosses or leaves the band.
fn deep(d: Dir) -> u64 {
    d.p(-100)
}

impl Sim {
    fn rest_many(&mut self, user: Address, d: Dir, n: usize) -> Vec<Id> {
        (0..n).map(|_| self.rest(user, d.open(), deep(d), 1)).collect()
    }

    fn enter_many(&mut self, user: Address, e: Entry, n: usize) -> Vec<Id> {
        (0..n).map(|_| self.rest_entry(user, e)).collect()
    }
}

/// 16 open entries with both triggers fill the 32 conditional places. A 17th is refused, with one
/// trigger as with two, and so is `placeAlgoOrder`; a plain order still rests. An entry that ends
/// with nothing filled gives its two places back.
#[test]
fn sixteen_two_leg_entries_fill_the_conditional_cap() {
    for d in DIRS {
        let mut s = Sim::with_key();
        let e = entry(d, 2).at(deep(d));
        let ids = s.enter_many(ALICE, e, 16);
        assert_eq!(s.load(ALICE), (16, 0, 32));
        let stop = algo(STOP_MARKET, d.close(), d.p(-900), 0, 1, RO);
        for more in [e, e.tp(0), e.sl(0)] {
            s.refused_both(more, E_ALGO_CAP);
        }
        s.refused(ALICE, &stop, E_PLACE_ALGO_CAP);
        s.rest(ALICE, d.open(), deep(d), 1);
        // The cap is per account.
        s.rest_entry(BOB, e);

        s.ok(ALICE, &cancel(ids[3]));
        s.ok(ALICE, &stop); // 31
        s.refused_both(e, E_ALGO_CAP);
        s.rest_entry(ALICE, e.sl(0)); // 32
        s.refused_both(e.sl(0), E_ALGO_CAP);
        s.refused(ALICE, &stop, E_PLACE_ALGO_CAP);
    }
}

/// An entry that ends armed keeps its places: what was reserved is now live. The two caps never
/// see the difference, whoever completes it.
#[test]
fn an_armed_entry_turns_reserved_places_into_live_ones() {
    let d = Dir(BUY);
    let mut s = Sim::new();
    let e = entry(d, 2).at(deep(d));
    s.enter_many(ALICE, e, 16);
    for k in 1..=16 {
        // BOB completes them one by one: the 32 places stay taken throughout.
        s.take(BOB, SELL, deep(d), 2);
        assert_eq!(s.load(ALICE), (16 - k, 2 * k, 32 - 2 * k));
        s.refused(ALICE, &e.sl(0).call(), E_ALGO_CAP);
    }
    // A leg cancelled by hand frees one.
    let leg = s.algos(ALICE)[0];
    s.ok(ALICE, &cancel_algo(leg));
    s.refused(ALICE, &e.call(), E_ALGO_CAP);
    s.rest_entry(ALICE, e.sl(0));
}

/// 32 entries with one trigger each.
#[test]
fn thirty_two_single_leg_entries_fill_it_too() {
    let d = Dir(SELL);
    let mut s = Sim::new();
    let e = entry(d, 2).at(deep(d));
    for k in 0..32 {
        s.rest_entry(ALICE, if k % 2 == 0 { e.tp(0) } else { e.sl(0) });
    }
    s.refused(ALICE, &e.sl(0).call(), E_ALGO_CAP);
    s.refused(ALICE, &e.tp(0).call(), E_ALGO_CAP);
    assert_eq!(s.load(ALICE), (32, 0, 32));
}

/// Live conditionals and reserved triggers add up: 30 live ones leave room for a pair, 31 for one
/// trigger. The rule holds for EVERY order kind, also for those that never rest.
#[test]
fn live_and_reserved_places_add_up_for_every_order_kind() {
    for d in DIRS {
        let mut s = Sim::with_key();
        let b = entry(d, 2).at(deep(d));
        for _ in 0..30 {
            s.stop(ALICE, d.close(), d.p(-900), 1);
        }
        for e in [b, b.tif(PO), b.tif(IOC), b.market()] {
            s.accepted_both(e);
        }
        s.stop(ALICE, d.close(), d.p(-900), 1); // 31
        for e in [b, b.tif(PO), b.tif(IOC), b.tif(FOK), b.market()] {
            s.refused_both(e, E_ALGO_CAP);
        }
        for e in [b, b.tif(PO), b.tif(IOC), b.market()] {
            s.accepted_both(e.tp(0));
            s.accepted_both(e.sl(0));
        }
        s.stop(ALICE, d.close(), d.p(-900), 1); // 32
        for e in [b, b.tif(PO), b.tif(IOC), b.tif(FOK), b.market()] {
            s.refused_both(e.tp(0), E_ALGO_CAP);
        }
    }
}

/// The 200: `book + live + reserved + k`, plus 1 for an order that can rest. With 197 plain orders
/// a pair on a resting order fits exactly (197 + 2 + 1); with 198 it does not, though one that
/// cannot rest does (198 + 2); with 199 only a single trigger on such an order does (199 + 1).
#[test]
fn the_open_order_cap_counts_the_order_and_its_triggers() {
    let d = Dir(BUY);
    let mut s = Sim::with_key();
    let b = entry(d, 2).at(deep(d));
    s.rest_many(ALICE, d, 197);
    for e in [b, b.tif(PO), b.tif(IOC), b.market()] {
        s.accepted_both(e);
    }
    s.rest_many(ALICE, d, 1); // 198
    for e in [b, b.tif(PO)] {
        s.refused_both(e, E_OPEN_CAP);
        s.accepted_both(e.sl(0)); // 198 + 1 + 1
    }
    for e in [b.tif(IOC), b.market()] {
        s.accepted_both(e);
    }
    s.rest_many(ALICE, d, 1); // 199
    for e in [b.sl(0), b.tif(PO).tp(0), b.tif(IOC), b.market()] {
        s.refused_both(e, E_OPEN_CAP);
    }
    for e in [b.tif(IOC), b.market()] {
        s.accepted_both(e.sl(0));
        s.accepted_both(e.tp(0));
    }
    s.rest_many(ALICE, d, 1); // 200
    for e in [b.tif(IOC), b.tif(FOK), b.market()] {
        s.refused_both(e.sl(0), E_OPEN_CAP);
    }
}

/// `placeOrder`, its batch items and `placeAlgoOrder` count reserved triggers too: one entry with
/// both (3 of the 200) and 196 plain orders leave room for one more of either.
#[test]
fn ordinary_orders_and_conditionals_count_reserved_triggers() {
    let d = Dir(BUY);
    let mut s = Sim::new();
    let entry_id = s.rest_entry(ALICE, entry(d, 2).at(deep(d)));
    s.rest_many(ALICE, d, 196); // 199
    let gtc = plain(BUY, deep(d), 1, LIMIT, GTC, 0);
    let stop = algo(STOP_MARKET, SELL, d.p(-900), 0, 1, RO);
    let last = s.ok(ALICE, &gtc).id(); // 200
    s.refused(ALICE, &gtc, E_OPEN_CAP);
    s.refused(ALICE, &stop, E_PLACE_ALGO_OPEN_CAP);
    // A batch: the item that can rest is rejected with reason 33, the IOC goes through.
    let c = s.ok(
        ALICE,
        &batchPlaceOrdersCall {
            orders: vec![item(BUY, deep(d), 1, GTC), item(BUY, deep(d), 1, IOC)],
        }
        .abi_encode(),
    );
    let st = batchPlaceOrdersCall::abi_decode_returns(&c.ret).unwrap();
    assert_eq!((st[0], st[33], st[34]), (0, 33, 2), "rejected / max open orders, then terminal");
    // Replaced by a conditional: the same count.
    s.ok(ALICE, &cancel(last));
    s.ok(ALICE, &stop);
    s.refused(ALICE, &gtc, E_OPEN_CAP);
    // The entry gives all three places back.
    s.ok(ALICE, &cancel(entry_id));
    s.rest_many(ALICE, d, 3);
    s.refused(ALICE, &gtc, E_OPEN_CAP);
}

/// The two caps in their order: with both full, the 32 is reported; the direction rules come
/// before both.
#[test]
fn the_conditional_cap_is_reported_before_the_open_order_cap() {
    let d = Dir(BUY);
    let mut s = Sim::with_key();
    let e = entry(d, 2).at(deep(d));
    s.enter_many(ALICE, e, 16); // 48 of 200, 32 of 32
    s.rest_many(ALICE, d, 152); // 200
    s.refused_both(e, E_ALGO_CAP);
    s.refused_both(e.sl(e.price), &d.e_sl_price());
    s.refused(ALICE, &plain(BUY, deep(d), 1, LIMIT, GTC, 0), E_OPEN_CAP);
}

/// Filled by one taker at the very caps, 16 entries become 32 legs: nothing is refused, dropped or
/// over the cap. (The global checks hold the 32 and the 200 after the call.)
#[test]
fn one_taker_completing_sixteen_entries_at_the_cap_creates_all_the_legs() {
    for d in DIRS {
        let mut s = Sim::new();
        let e = entry(d, 2).at(deep(d));
        s.rest_many(BOB, d, 1);
        let ids = s.enter_many(ALICE, e, 16);
        // 152 plain orders deeper in the book bring the account to 200.
        for _ in 0..152 {
            s.rest(ALICE, d.open(), d.p(-110), 1);
        }
        let c = s.take(CAROL, d.close(), deep(d), 33);
        assert_eq!(
            c.resolutions(),
            ids.iter().map(|&i| (i, 2, ARMED)).collect::<Vec<_>>()
        );
        assert_eq!(s.load(ALICE), (152, 32, 0));
        assert_eq!(s.amount(ALICE), 32 * d.sign());
    }
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// §5 One cancels the other (spec §6)
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// Which leg fires in a scenario.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Fires {
    Tp,
    Sl,
}

const FIRES: [Fires; 2] = [Fires::Tp, Fires::Sl];

impl Fires {
    /// Its trigger's distance from $100 in the entry's favour.
    fn k(self) -> i64 {
        match self {
            Fires::Tp => 500,
            Fires::Sl => -500,
        }
    }
    /// `(the leg that fires, the other one)`.
    fn pick(self, id: Id) -> (Id, Id) {
        let (tp_id, sl_id) = leg_ids(id);
        match self {
            Fires::Tp => (tp_id, sl_id),
            Fires::Sl => (sl_id, tp_id),
        }
    }
    /// Where the liquidity for its child rests: 0.2 % worse for ALICE than the trigger.
    fn quote(self, d: Dir) -> u64 {
        d.p(self.k() - 20)
    }
}

/// ALICE holds `held` contracts of her own plus `qty` from an entry whose legs are armed.
fn protected(d: Dir, held: u64, e: Entry) -> (Sim, Id) {
    let mut s = Sim::new();
    if held > 0 {
        s.seed(ALICE, held as i64 * d.sign(), 1);
    }
    s.rest(BOB, d.close(), MARK, e.qty);
    let (id, c) = s.enter(ALICE, e);
    assert_eq!(c.resolutions(), vec![(id, e.qty, ARMED)]);
    assert_eq!(s.amount(ALICE), (held + e.qty) as i64 * d.sign());
    (s, id)
}

/// The leg closes all of its quantity and the position holds more: the other leg is cancelled with
/// 14, after the child's rows. The exact stream of the fire.
#[test]
fn a_leg_filled_in_full_cancels_the_other_with_14() {
    for d in DIRS {
        for f in FIRES {
            let e = entry(d, 10);
            let (mut s, id) = protected(d, 20, e);
            let maker = s.rest(CAROL, d.open(), f.quote(d), 10);
            let (fired, other) = f.pick(id);
            let mark = d.p(f.k());
            let c = s.tick(mark);
            assert_eq!(
                Sim::flow(&c),
                vec![
                    Ev::Triggered { user: ALICE, id: fired, trigger: mark, mark },
                    Ev::Placed {
                        user: ALICE,
                        id: fired,
                        side: d.close(),
                        price: 0,
                        qty: 10,
                        kind: MKT,
                        tif: IOC,
                        flags: RO,
                    },
                    Ev::Trade {
                        taker: ALICE,
                        maker: CAROL,
                        taker_id: fired,
                        maker_id: maker,
                        price: f.quote(d),
                        qty: 10,
                    },
                    Ev::Position { user: CAROL, amount: 10 * d.sign(), closed: 0 },
                    Ev::Position { user: ALICE, amount: 20 * d.sign(), closed: 10 },
                    Ev::AlgoCancelled { user: ALICE, id: other, reason: R_SIBLING },
                ],
                "{d:?} {f:?}"
            );
            assert!(s.algos(ALICE).is_empty());
        }
    }
}

/// The book holds 4 of 10: the child fills 4 and expires, the fired leg is spent, and the other
/// one is cut to the 6 still unprotected. It then does its own job for 6.
#[test]
fn a_leg_filled_in_part_cuts_the_other_to_the_rest() {
    for d in DIRS {
        for (f, back) in [(Fires::Tp, Fires::Sl), (Fires::Sl, Fires::Tp)] {
            let e = entry(d, 10);
            let (mut s, id) = protected(d, 20, e);
            s.rest(CAROL, d.open(), f.quote(d), 4);
            let (fired, other) = f.pick(id);
            let c = s.tick(d.p(f.k()));
            let tail = [
                Ev::Expired { user: ALICE, id: fired, filled: 4, expired: 6, reason: 0 },
                Ev::Reduced { user: ALICE, id: other, qty: 6 },
            ];
            let flow = Sim::flow(&c);
            assert_eq!(flow[flow.len() - 2..], tail);
            assert!(c.algo_cancels().is_empty());
            assert!(s.algo(fired).is_none(), "a thin book spends the leg");
            assert_eq!(s.algos(ALICE), vec![other]);
            assert_eq!(s.algo_qty(other), Some(6));

            // The other one fires later for 6; its pair is gone, so there is nobody to tell.
            assert!(s.tick(MARK).triggered().is_empty());
            s.rest(CAROL, d.open(), back.quote(d), 50);
            let c = s.tick(d.p(back.k()));
            assert_eq!((c.triggered(), c.filled(other)), (vec![other], 6));
            assert!(c.algo_cancels().is_empty() && c.reductions().is_empty());
            assert_eq!(s.amount(ALICE), 20 * d.sign());
        }
    }
}

/// The fill band stops the child, not the book's end: CAROL's 4 are inside it, her other 6 more
/// than 10 % from the new mark.
#[test]
fn a_leg_stopped_at_the_price_band_cuts_the_other_too() {
    for d in DIRS {
        let (mut s, id) = protected(d, 20, entry(d, 10));
        s.rest(CAROL, d.open(), d.p(480), 4);
        // BUY: 10_500 · 0.9 = 9_450; SELL: 9_500 · 1.1 = 10_450.
        s.rest(CAROL, d.open(), d.p(-560), 6);
        let (tp_id, sl_id) = leg_ids(id);
        let c = s.tick(d.p(500));
        assert_eq!((c.filled(tp_id), c.reductions()), (4, vec![(sl_id, 6)]));
        assert_eq!(s.amount(ALICE), 26 * d.sign());
    }
}

/// Nothing to trade with: the fired leg is spent, the other keeps its whole quantity and says
/// nothing.
#[test]
fn a_leg_that_fills_nothing_leaves_the_other_alone() {
    for d in DIRS {
        for f in FIRES {
            let (mut s, id) = protected(d, 20, entry(d, 10));
            let (fired, other) = f.pick(id);
            let c = s.tick(d.p(f.k()));
            let flow = Sim::flow(&c);
            assert_eq!(
                *flow.last().unwrap(),
                Ev::Expired { user: ALICE, id: fired, filled: 0, expired: 10, reason: 0 }
            );
            assert!(c.algo_cancels().is_empty() && c.reductions().is_empty());
            assert_eq!(s.algos(ALICE), vec![other]);
            assert_eq!(s.algo_qty(other), Some(10));
        }
    }
}

/// The legs inherit the entry's STP mode. Under EXPIRE_TAKER the child stops at ALICE's own quote
/// (`OrderExpired` reason 9) with 4 filled: the other leg is cut like after any partial fill.
#[test]
fn a_leg_stopped_by_stp_cuts_the_other() {
    for d in DIRS {
        let (mut s, id) = protected(d, 20, entry(d, 10).flags(EXPIRE_TAKER));
        s.rest(CAROL, d.open(), d.p(490), 4);
        let own = s.rest(ALICE, d.open(), d.p(480), 1);
        s.rest(CAROL, d.open(), d.p(470), 50);
        let (tp_id, sl_id) = leg_ids(id);
        let c = s.tick(d.p(500));
        c.at(Ev::Expired { user: ALICE, id: tp_id, filled: 4, expired: 6, reason: R_STP });
        assert_eq!(c.reductions(), vec![(sl_id, 6)]);
        assert!(!s.book_gone(own));
    }
}

/// The 64-touch cap stops the child after 64 of 100 single-lot quotes: the leg is re-armed for 36
/// and the other cut to 36, both still live. The drain closes the 36, and the other goes with 14.
#[test]
fn a_touch_capped_leg_is_re_armed_and_the_pair_stays_equal() {
    for d in DIRS {
        for f in FIRES {
            let (mut s, id) = protected(d, 20, entry(d, 100));
            for _ in 0..150 {
                s.rest(CAROL, d.open(), f.quote(d), 1);
            }
            let (fired, other) = f.pick(id);
            let c = s.tick(d.p(f.k()));
            assert_eq!(c.filled(fired), 64);
            assert_eq!(c.reductions(), vec![(other, 36)]);
            assert!(c.algo_cancels().is_empty());
            assert_eq!((s.algo_qty(fired), s.algo_qty(other)), (Some(36), Some(36)));

            let (more, c) = s.drain();
            assert!(!more);
            assert_eq!((c.triggered(), c.filled(fired)), (vec![fired], 36));
            assert_eq!(c.algo_cancels(), vec![(other, R_SIBLING)]);
            assert_eq!(s.amount(ALICE), 20 * d.sign());
            assert!(s.algos(ALICE).is_empty());
        }
    }
}

/// Re-armed by the touch cap, and then the mark turns before anybody drains it: the other leg
/// fires for the 36 that are left and takes the re-armed one with it.
#[test]
fn the_other_leg_can_finish_what_a_re_armed_one_began() {
    for d in DIRS {
        let (mut s, id) = protected(d, 20, entry(d, 100));
        for _ in 0..70 {
            s.rest(CAROL, d.open(), d.p(480), 1);
        }
        let (tp_id, sl_id) = leg_ids(id);
        s.tick(d.p(500));
        assert_eq!((s.algo_qty(tp_id), s.algo_qty(sl_id)), (Some(36), Some(36)));
        s.ok(CAROL, &cancel_all());
        s.rest(CAROL, d.open(), d.p(-520), 50);
        let c = s.tick(d.p(-500));
        assert_eq!((c.triggered(), c.filled(sl_id)), (vec![sl_id], 36));
        assert_eq!(c.algo_cancels(), vec![(tp_id, R_SIBLING)]);
        assert!(s.algos(ALICE).is_empty());
    }
}

/// A re-armed leg is still one of a pair and still bound to the position: ALICE closes everything
/// by hand, and both go with 11.
#[test]
fn a_re_armed_leg_still_ends_with_the_position() {
    for d in DIRS {
        let (mut s, id) = protected(d, 20, entry(d, 100));
        for _ in 0..70 {
            s.rest(CAROL, d.open(), d.p(480), 1);
        }
        s.tick(d.p(500));
        let (tp_id, sl_id) = leg_ids(id);
        assert_eq!((s.algo_qty(tp_id), s.algo_qty(sl_id)), (Some(36), Some(36)));
        s.rest(CAROL, d.open(), d.p(480), 50); // behind the 6 that are left
        let c = s.take(ALICE, d.close(), d.p(480), 56);
        assert_eq!(s.amount(ALICE), 0);
        let mut gone = c.algo_cancels();
        gone.sort();
        assert_eq!(gone, vec![(tp_id, R_POSITION_CLOSED), (sl_id, R_POSITION_CLOSED)]);
    }
}

/// `left` is the LEG's quantity less what it filled, not the child's: 10 opened, 7 sold by hand,
/// so the take-profit places a child for the 3 that are left; 2 of them fill. The stop is cut to
/// 10 − 2 = 8 — it is capped at the position when it fires.
#[test]
fn the_rest_is_counted_from_the_legs_own_quantity() {
    for d in DIRS {
        let (mut s, id) = protected(d, 0, entry(d, 10));
        s.trade(d, ALICE, d.close(), 7);
        let (tp_id, sl_id) = leg_ids(id);
        s.rest(CAROL, d.open(), d.p(480), 2);
        let c = s.tick(d.p(500));
        c.at(Ev::Expired { user: ALICE, id: tp_id, filled: 2, expired: 1, reason: 0 });
        assert_eq!(c.reductions(), vec![(sl_id, 8)]);
        assert_eq!((s.amount(ALICE), s.algo_qty(sl_id)), (d.sign(), Some(8)));
        s.rest(CAROL, d.open(), d.p(-440), 50);
        let c = s.tick(d.p(-500));
        assert_eq!((c.filled(sl_id), s.amount(ALICE)), (1, 0));
    }
}

/// `maxQuantity` lowered to 30 under a pair for 100: the leg closes in tranches of 30, 30, 30 and
/// 10, re-armed in between, and the other follows it down: 70, 40, 10, gone.
#[test]
fn a_leg_that_closes_in_tranches_takes_the_other_down_with_it() {
    for d in DIRS {
        for f in FIRES {
            let (mut s, id) = protected(d, 20, entry(d, 100));
            s.ok(ADMIN, &update_market(30, MAX_PRICE, 0));
            for _ in 0..4 {
                s.rest(CAROL, d.open(), f.quote(d), 30);
            }
            let (fired, other) = f.pick(id);
            let mut c = s.tick(d.p(f.k()));
            for left in [70, 40, 10] {
                assert_eq!(c.filled(fired), 30);
                assert_eq!(c.reductions(), vec![(other, left)]);
                assert_eq!((s.algo_qty(fired), s.algo_qty(other)), (Some(left), Some(left)));
                c = s.drain().1;
            }
            assert_eq!((c.filled(fired), c.algo_cancels()), (10, vec![(other, R_SIBLING)]));
            assert_eq!(s.amount(ALICE), 20 * d.sign());
        }
    }
}

/// The placement of the fired leg fails after it has filled (the engine's test-only failpoint): the
/// fire is rolled back and spent with 12, and the other leg keeps protecting all 10.
#[test]
fn a_faulted_fire_leaves_the_other_leg_whole() {
    let _lock = super::lock_tripwire_counter();
    let _allow = crate::sweep_skip::allow_sweep_skip();
    for d in DIRS {
        for f in FIRES {
            let (mut s, id) = protected(d, 20, entry(d, 10));
            s.rest(CAROL, d.open(), f.quote(d), 10);
            let (fired, other) = f.pick(id);
            let mark = d.p(f.k());
            let c = {
                let _fault = crate::trading::post_flush_fault::arm(ALICE);
                s.tick(mark)
            };
            assert_eq!(
                Sim::flow(&c),
                vec![
                    Ev::Triggered { user: ALICE, id: fired, trigger: mark, mark },
                    Ev::AlgoCancelled { user: ALICE, id: fired, reason: R_FAULTED },
                    Ev::Skipped { user: ALICE, id: fired, kind: 2 },
                ]
            );
            assert_eq!(s.amount(ALICE), 30 * d.sign());
            assert_eq!(s.algos(ALICE), vec![other]);
            assert_eq!(s.algo_qty(other), Some(10));
        }
    }
}

/// The matcher refuses the fired leg before writing anything (reason 10): here its 10 % fee cannot
/// be paid out of a wallet deep below zero. The other leg is untouched.
#[test]
fn a_refused_fire_leaves_the_other_leg_whole() {
    for d in DIRS {
        for f in FIRES {
            let (mut s, id) = protected(d, 20, entry(d, 10));
            s.rest(CAROL, d.open(), f.quote(d), 10);
            s.ok(
                ADMIN,
                &setUserFeeRatesCall { user: ALICE, makerFeePpm: 0, takerFeePpm: 100_000 }
                    .abi_encode(),
            );
            s.set_wallet(ALICE, -WALLET);
            let (fired, other) = f.pick(id);
            let mark = d.p(f.k());
            let c = s.tick(mark);
            assert_eq!(
                Sim::flow(&c),
                vec![
                    Ev::Triggered { user: ALICE, id: fired, trigger: mark, mark },
                    Ev::AlgoCancelled { user: ALICE, id: fired, reason: R_REJECTED },
                ]
            );
            assert_eq!(s.algos(ALICE), vec![other]);
            assert_eq!(s.algo_qty(other), Some(10));
        }
    }
}

/// Cancelling one leg by hand leaves the other: no event, no change of its quantity, and when it
/// fires it has nobody to cancel.
#[test]
fn a_leg_cancelled_by_hand_leaves_the_other() {
    for d in DIRS {
        for f in FIRES {
            let (mut s, id) = protected(d, 20, entry(d, 10));
            let (fired, other) = f.pick(id);
            let c = s.ok(ALICE, &cancel_algo(other));
            assert_eq!(c.evs, vec![Ev::AlgoCancelled { user: ALICE, id: other, reason: R_USER }]);
            assert_eq!(s.algos(ALICE), vec![fired]);
            assert_eq!(s.algo_qty(fired), Some(10));
            s.rest(CAROL, d.open(), f.quote(d), 10);
            let c = s.tick(d.p(f.k()));
            assert_eq!(c.filled(fired), 10);
            assert!(c.algo_cancels().is_empty() && c.reductions().is_empty());
        }
    }
}

/// A single leg behaves as one: fired in full or in part, it names no sibling.
#[test]
fn a_single_leg_has_no_pair() {
    for d in DIRS {
        for (f, e) in [(Fires::Tp, entry(d, 10).sl(0)), (Fires::Sl, entry(d, 10).tp(0))] {
            for book in [4, 10] {
                let (mut s, id) = protected(d, 20, e);
                s.rest(CAROL, d.open(), f.quote(d), book);
                let (fired, _) = f.pick(id);
                assert_eq!(s.algos(ALICE), vec![fired]);
                let c = s.tick(d.p(f.k()));
                assert_eq!(c.filled(fired), book);
                assert!(c.algo_cancels().is_empty() && c.reductions().is_empty());
                assert!(s.algos(ALICE).is_empty());
            }
        }
    }
}

/// Two pairs on one position do not touch each other: the first entry's take-profit fires, only its
/// own stop goes.
#[test]
fn a_pair_is_the_two_legs_of_one_entry() {
    for d in DIRS {
        let (mut s, a) = protected(d, 0, entry(d, 10));
        s.rest(BOB, d.close(), MARK, 7);
        let (b, _) = s.enter(ALICE, entry(d, 7).tp(d.p(700)));
        s.rest(CAROL, d.open(), d.p(480), 50);
        let ((a_tp, a_sl), (b_tp, b_sl)) = (leg_ids(a), leg_ids(b));
        let c = s.tick(d.p(500));
        assert_eq!((c.triggered(), c.filled(a_tp)), (vec![a_tp], 10));
        assert_eq!(c.algo_cancels(), vec![(a_sl, R_SIBLING)]);
        assert_eq!(s.algos(ALICE), vec![b_tp, b_sl]);
        assert_eq!((s.algo_qty(b_tp), s.algo_qty(b_sl)), (Some(7), Some(7)));
    }
}

/// When the fired leg closes the whole POSITION, the pair ends by §7 before §6 looks: reason 11,
/// not 14. Once with the position exactly the entry's, once reduced by hand below the legs'
/// quantity (the child is then for the 3 that are left).
#[test]
fn a_leg_that_closes_the_position_ends_the_other_with_11() {
    for d in DIRS {
        for f in FIRES {
            for sold in [0, 7] {
                let (mut s, id) = protected(d, 0, entry(d, 10));
                if sold > 0 {
                    s.trade(d, ALICE, d.close(), sold);
                }
                s.rest(CAROL, d.open(), f.quote(d), 50);
                let (fired, other) = f.pick(id);
                let c = s.tick(d.p(f.k()));
                assert_eq!((c.filled(fired), s.amount(ALICE)), (10 - sold, 0));
                assert_eq!(c.algo_cancels(), vec![(other, R_POSITION_CLOSED)]);
                assert!(c.reductions().is_empty());
                assert!(s.algos(ALICE).is_empty());
            }
        }
    }
}

/// The legs live at their triggers inclusively: the mark one tick short fires neither.
#[test]
fn the_legs_fire_at_their_trigger_and_not_before() {
    for d in DIRS {
        let (mut s, id) = protected(d, 20, entry(d, 10));
        let (tp_id, sl_id) = leg_ids(id);
        for k in [490, -490, 0] {
            assert!(s.tick(d.p(k)).triggered().is_empty());
        }
        assert_eq!(s.algos(ALICE), vec![tp_id, sl_id]);
        assert_eq!(s.tick(d.p(500)).triggered(), vec![tp_id]);
        assert_eq!(s.tick(d.p(-500)).triggered(), vec![sl_id]);
    }
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// §6 The position ends (spec §7)
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// ALICE closes (10) or flips (15) by her own order: both legs go with 11 in that call, without an
/// `AlgoOrderTriggered`, before her own position row. A partial close (4) leaves them as they are.
#[test]
fn the_owners_own_order_ends_the_legs_with_the_position() {
    for d in DIRS {
        for (sold, ended) in [(4, false), (10, true), (15, true)] {
            let (mut s, id) = protected(d, 0, entry(d, 10));
            let (tp_id, sl_id) = leg_ids(id);
            let c = s.trade(d, ALICE, d.close(), sold);
            let left = (10 - sold as i64) * d.sign();
            assert_eq!(s.amount(ALICE), left);
            if ended {
                let gone = [tp_id, sl_id]
                    .map(|id| Ev::AlgoCancelled { user: ALICE, id, reason: R_POSITION_CLOSED });
                let at = c.at(gone[0]);
                assert_eq!(c.evs[at..at + 2], gone);
                assert_eq!(c.evs[at + 2..], moved(ALICE, left, sold.min(10)));
                assert!(s.algos(ALICE).is_empty());
            } else {
                assert!(c.algo_cancels().is_empty() && c.reductions().is_empty());
                assert_eq!((s.algo_qty(tp_id), s.algo_qty(sl_id)), (Some(10), Some(10)));
            }
        }
    }
}

/// ALICE's resting order is what closes the position, in BOB's call: her legs are cancelled there,
/// under her name.
#[test]
fn a_maker_fill_in_somebody_elses_call_ends_the_legs() {
    for d in DIRS {
        for (qty, position) in [(10, 0), (13, -3)] {
            let (mut s, id) = protected(d, 0, entry(d, 10));
            let (tp_id, sl_id) = leg_ids(id);
            s.rest(ALICE, d.close(), d.p(50), qty);
            let c = s.take(BOB, d.open(), d.p(50), qty);
            assert_eq!(s.amount(ALICE), position * d.sign());
            assert_eq!(
                c.algo_cancels(),
                vec![(tp_id, R_POSITION_CLOSED), (sl_id, R_POSITION_CLOSED)]
            );
            let at = c.at(Ev::AlgoCancelled { user: ALICE, id: tp_id, reason: R_POSITION_CLOSED });
            let own = Ev::Position { user: ALICE, amount: position * d.sign(), closed: 10 };
            assert!(c.at(own) < at);
            assert!(at < c.at(Ev::Balance(BOB)), "in the match, before the taker's rows");
        }
    }
}

/// Another conditional of ALICE's closes the position: the pair goes with 11 inside the push.
#[test]
fn a_fired_stop_ends_the_legs_with_the_position() {
    for d in DIRS {
        let (mut s, id) = protected(d, 0, entry(d, 10));
        let (tp_id, sl_id) = leg_ids(id);
        let own = s.stop(ALICE, d.close(), d.p(-300), 10);
        s.rest(CAROL, d.open(), d.p(-310), 10);
        let c = s.tick(d.p(-300));
        assert_eq!(c.triggered(), vec![own]);
        assert_eq!(s.amount(ALICE), 0);
        assert_eq!(c.algo_cancels(), vec![(tp_id, R_POSITION_CLOSED), (sl_id, R_POSITION_CLOSED)]);
    }
}

/// §7 (v0.5, owner decision on Q1) covers every conditional bound to the position: a closePosition
/// stop and a trailing stop go with the legs, in the order of the account's list. A fixed-quantity
/// stop belongs to no position and stays. (Every other end and state:
/// `trading::algo::trailing::tests::position_end`.)
#[test]
fn every_conditional_bound_to_the_position_ends_with_it() {
    const CLOSE_POSITION: u8 = 0b10;
    for d in DIRS {
        let (mut s, id) = protected(d, 0, entry(d, 10));
        let (tp_id, sl_id) = leg_ids(id);
        let plain_stop = s.stop(ALICE, d.close(), d.p(-900), 10);
        let whole =
            s.ok(ALICE, &algo(STOP_MARKET, d.close(), d.p(-800), 0, 0, CLOSE_POSITION)).id();
        // Trailing: activation price 0 = now, callback 10 %.
        let trail = s.ok(ALICE, &algo(TRAILING, d.close(), 0, 1_000, 10, RO)).id();
        assert_eq!(s.algos(ALICE), vec![tp_id, sl_id, plain_stop, whole, trail]);
        let c = s.trade(d, ALICE, d.close(), 10);
        assert_eq!(
            c.algo_cancels(),
            [tp_id, sl_id, whole, trail].map(|id| (id, R_POSITION_CLOSED)).to_vec()
        );
        assert!(c.triggered().is_empty());
        assert_eq!(s.algos(ALICE), vec![plain_stop]);
    }
}

/// An entry that flips the position ends the older pair (it protected the other side) and arms its
/// own: first the 11s, then its resolution. As a maker and as a taker.
#[test]
fn an_entry_that_flips_ends_the_old_pair_before_it_arms_its_own() {
    for d in DIRS {
        let other = Dir(d.close());
        for maker in [true, false] {
            // An opposite position of 4 with its own pair.
            let (mut s, old) = protected(other, 0, entry(other, 4));
            let (o_tp, o_sl) = leg_ids(old);
            let e = entry(d, 10);
            let (id, c) = if maker {
                let id = s.rest_entry(ALICE, e);
                (id, s.take(BOB, d.close(), MARK, 10))
            } else {
                s.rest(BOB, d.close(), MARK, 10);
                s.enter(ALICE, e)
            };
            assert_eq!(s.amount(ALICE), 6 * d.sign());
            assert_eq!(
                c.algo_cancels(),
                vec![(o_tp, R_POSITION_CLOSED), (o_sl, R_POSITION_CLOSED)]
            );
            assert_eq!(c.resolutions(), vec![(id, 6, ARMED)]);
            let last = c.at(Ev::AlgoCancelled { user: ALICE, id: o_sl, reason: R_POSITION_CLOSED });
            assert!(last < c.at(Ev::Resolved { user: ALICE, id, qty: 6, outcome: ARMED }));
            s.assert_legs(ALICE, e, id, 6);
            assert_eq!(s.algos(ALICE).len(), 2);
        }
    }
}

/// The full order of §5 at a flip by one's own entry: the resting reduce-only order goes (6, it
/// would open now), then the old pair (11), then the taker's own rows, then the entry's resolution.
#[test]
fn a_flip_evicts_then_ends_the_old_pair_then_resolves() {
    for d in DIRS {
        let other = Dir(d.close());
        let (mut s, old) = protected(other, 0, entry(other, 4));
        let (o_tp, o_sl) = leg_ids(old);
        let ro = s.ok(ALICE, &plain(d.open(), d.p(-300), 4, LIMIT, GTC, RO)).id();
        s.rest(BOB, d.close(), MARK, 10);
        let e = entry(d, 10);
        let (id, c) = s.enter(ALICE, e);
        let mut want = vec![Ev::Cancelled { user: ALICE, id: ro, reason: 6 }];
        want.extend(
            [o_tp, o_sl].map(|id| Ev::AlgoCancelled { user: ALICE, id, reason: R_POSITION_CLOSED }),
        );
        want.extend(moved(ALICE, 6 * d.sign(), 4));
        want.extend(resolved(ALICE, e, id, 6, ARMED));
        assert_eq!(c.evs[c.at(want[0])..], want);
    }
}

/// One taker ends its own position and two makers': the taker's legs go first, then the makers' in
/// the order the match met them.
#[test]
fn the_takers_legs_go_first_then_the_makers_in_walk_order() {
    for d in DIRS {
        let other = Dir(d.close());
        let mut s = Sim::new();
        // DAVE long 6 (as `d` reads it) against ALICE 2 and CAROL 4 short, everybody with a pair.
        let a = s.rest_entry(ALICE, entry(other, 2));
        let b = s.rest_entry(CAROL, entry(other, 4));
        let (t, _) = s.enter(DAVE, entry(d, 6).tif(IOC));
        // CAROL quotes first in price, ALICE second.
        s.rest(ALICE, d.open(), d.p(-20), 2);
        s.rest(CAROL, d.open(), d.p(-10), 4);
        let c = s.take(DAVE, d.close(), d.p(-20), 6);
        assert_eq!([DAVE, ALICE, CAROL].map(|u| s.amount(u)), [0; 3]);
        let want: Vec<(Id, u8)> = [t, b, a]
            .iter()
            .flat_map(|&e| [leg_ids(e).0, leg_ids(e).1])
            .map(|id| (id, R_POSITION_CLOSED))
            .collect();
        assert_eq!(c.algo_cancels(), want);
    }
}

// ── The budget: 128 conditional ids per match ────────────────────────────────────────────────

/// Accounts `0..lists.len()`, each short 1 against DAVE through an entry whose pair is armed, each
/// with `lists[k] − 2` plain stops besides, and each bidding for 1 to close, in this order. Returns
/// their addresses and entry ids. (Everything is mirrored by `d`, the makers' closing side.)
pub(super) fn crowd(s: &mut Sim, d: Dir, lists: &[usize]) -> Vec<(Address, Id)> {
    let short = Dir(d.close());
    let mut out = Vec::new();
    for (k, &n) in lists.iter().enumerate() {
        let u = extra(k as u64);
        s.enroll(u);
        let id = s.rest_entry(u, entry(short, 1));
        let c = s.take(DAVE, d.open(), MARK, 1);
        assert_eq!(c.resolutions(), vec![(id, 1, ARMED)]);
        for _ in 0..n - 2 {
            s.stop(u, d.open(), d.p(900), 1);
        }
        assert_eq!(s.algos(u).len(), n);
        out.push((u, id));
    }
    for &(u, _) in &out {
        s.rest(u, d.open(), d.p(-10), 1);
    }
    out
}

/// §7's budget, the taker charged first. With a taker list of 32, three makers of 32 make
/// 32 · 4 = 128 exactly and are all served. With 20, the three leave 128 − 116 = 12: the fourth
/// (32) does not fit and STOPS the pass, so the fifth is not reached although its 2 would fit.
#[test]
fn the_pass_stops_at_the_first_list_that_does_not_fit() {
    assert_eq!(4 * ALGO_CAP, DEAD_SCANS);
    for d in DIRS {
        for taker_list in [32, 20] {
            let mut s = Sim::new();
            let makers = crowd(&mut s, d, &[32, 32, 32, 32, 2]);
            // DAVE took 5 through plain orders; one more 1-lot entry gives him a pair, plain stops
            // the rest of his list.
            s.rest(BOB, d.close(), MARK, 1);
            let (t, _) = s.enter(DAVE, entry(d, 1));
            for _ in 0..taker_list - 2 {
                s.stop(DAVE, d.close(), d.p(-900), 1);
            }
            s.rest(BOB, d.open(), d.p(-20), 1);
            let c = s.take(DAVE, d.close(), d.p(-20), 6);
            assert_eq!(s.amount(DAVE), 0);
            let pair = |id: Id| [leg_ids(id).0, leg_ids(id).1];
            let gone: Vec<Id> = [t, makers[0].1, makers[1].1, makers[2].1]
                .into_iter()
                .flat_map(pair)
                .collect();
            assert_eq!(
                c.algo_cancels(),
                gone.into_iter().map(|id| (id, R_POSITION_CLOSED)).collect::<Vec<_>>()
            );
            // The plain stops of those served stay; so does everything of the two that were not.
            for (k, &(u, id)) in makers.iter().enumerate() {
                assert_eq!(s.amount(u), 0);
                assert_eq!(s.algos(u).len(), [30, 30, 30, 32, 2][k], "maker {k}");
                let dead = k >= 3;
                assert!(pair(id).iter().all(|&l| s.algo(l).is_some() == dead), "maker {k}");
            }
        }
    }
}

/// Only an account whose position ends is charged, and only for the ids it has: an account that
/// closes without conditionals and one that merely shrinks (with 32 of them) cost nothing, so four
/// makers of 32 behind them are all served and the fifth is not.
#[test]
fn only_ended_positions_are_charged() {
    let d = Dir(BUY);
    let mut s = Sim::new();
    let (bare, shrinks) = (extra(90), extra(91));
    for (u, held) in [(bare, -1), (shrinks, -2)] {
        s.enroll(u);
        s.seed(u, held, 1);
    }
    for _ in 0..32 {
        s.stop(shrinks, BUY, d.p(900), 1);
    }
    for u in [bare, shrinks] {
        s.rest(u, BUY, d.p(-10), 1);
    }
    let makers = crowd(&mut s, d, &[32, 32, 32, 32, 2]);
    // DAVE is long 5 through plain orders and holds no conditional.
    assert!(s.algos(DAVE).is_empty());
    let c = s.take(DAVE, SELL, d.p(-10), 7);
    assert_eq!((s.amount(bare), s.amount(shrinks)), (0, -1));
    let served: Vec<Id> = makers[..4].iter().map(|m| leg_ids(m.1).0).collect();
    let got: Vec<Id> = c.algo_cancels().iter().map(|x| x.0).filter(|id| id.0[0] < 0x80).collect();
    assert_eq!(got, served);
    assert_eq!(s.algos(makers[4].0).len(), 2);
}

/// The legs beyond the budget stay dead. Their account opens again on the same side, with a new
/// pair: a trigger of the old one closes nothing (`AlgoOrderTriggered`, then 11) and does not touch
/// the new pair, although it is the old one's size and side.
#[test]
fn a_missed_leg_is_spent_with_11_when_its_trigger_fires() {
    for d in DIRS {
        let short = Dir(d.close());
        let mut s = Sim::new();
        let makers = crowd(&mut s, d, &[32, 32, 32, 32, 2]);
        s.take(DAVE, d.close(), d.p(-10), 5);
        let (u, old) = makers[4];
        let (old_tp, old_sl) = leg_ids(old);
        assert_eq!(s.algos(u), vec![old_tp, old_sl], "fixture: beyond the budget");
        // A new position on the old side, its triggers further out.
        let e = entry(short, 3).tp(short.p(700)).sl(short.p(-700));
        let new = s.rest_entry(u, e);
        s.take(DAVE, d.open(), MARK, 3);
        s.rest(CAROL, d.close(), short.p(480), 50);
        let c = s.tick(short.p(500));
        assert_eq!(c.triggered(), vec![old_tp]);
        assert_eq!(c.algo_cancels(), vec![(old_tp, R_POSITION_CLOSED)]);
        assert!(c.reductions().is_empty());
        assert_eq!(s.amount(u), 3 * short.sign());
        // The other dead leg is still there, whole, and the new pair as well.
        assert_eq!(s.algo_qty(old_sl), Some(1));
        s.assert_legs(u, e, new, 3);
    }
}

/// … or the next match that ends a position of that account cancels it, with the newer pair, in
/// the order of the account's list: every order bound to a life that is not the current one.
#[test]
fn a_missed_leg_goes_with_the_next_position_that_ends() {
    for d in DIRS {
        let short = Dir(d.close());
        let mut s = Sim::new();
        let makers = crowd(&mut s, d, &[32, 32, 32, 32, 2]);
        s.take(DAVE, d.close(), d.p(-10), 5);
        let (u, old) = makers[4];
        let new = s.rest_entry(u, entry(short, 3));
        s.take(DAVE, d.open(), MARK, 3);
        let c = s.trade(short, u, d.open(), 3);
        let ids = [leg_ids(old).0, leg_ids(old).1, leg_ids(new).0, leg_ids(new).1];
        assert_eq!(c.algo_cancels(), ids.map(|id| (id, R_POSITION_CLOSED)).to_vec());
        assert!(s.algos(u).is_empty());
    }
}

/// Dead legs count like live ones, and the owner can cancel them by hand.
#[test]
fn a_missed_leg_still_counts_and_can_be_cancelled() {
    let d = Dir(BUY);
    let mut s = Sim::new();
    let makers = crowd(&mut s, d, &[32, 32, 32, 32, 32, 2]);
    s.take(DAVE, SELL, d.p(-10), 6);
    let (u, id) = makers[4];
    assert_eq!(s.algos(u).len(), 32);
    s.refused(u, &algo(STOP_MARKET, BUY, d.p(900), 0, 1, RO), E_PLACE_ALGO_CAP);
    let (tp_id, sl_id) = leg_ids(id);
    s.ok(u, &cancel_algo(tp_id));
    s.ok(u, &cancel_algo(sl_id));
    s.ok(u, &algo(STOP_MARKET, BUY, d.p(900), 0, 1, RO));
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// §7 Where the rules meet
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// A resting entry is completed by whatever takes it: a batch item, somebody's fired stop inside
/// the oracle's push, a liquidation close inside the push. Its legs are created there each time.
#[test]
fn an_entry_is_completed_by_any_kind_of_taker() {
    for d in DIRS {
        for how in ["batch", "stop", "liquidation"] {
            let mut s = Sim::new();
            // The triggers far away: none of the pushes below reaches them.
            let e = entry(d, 4).at(d.p(-310)).tp(d.p(2_000)).sl(d.p(-2_000));
            // The taker holds 4 on ALICE's side, at 1x or (to be liquidated) with 3.2 % of margin.
            s.seed(BOB, 4 * d.sign(), 1);
            if how == "liquidation" {
                let mut p = s.pos(BOB);
                p.margin = 4 * 320 * UNIT;
                p.leverage = 3;
                storage::save_position(&mut s.ctx, BOB, M, &p, AccountUpdateReason::Adjustment)
                    .unwrap();
                take_logs(&mut s.ctx);
                s.seed(CAROL, -4 * d.sign(), 1);
            }
            let id = s.rest_entry(ALICE, e);
            let c = match how {
                "batch" => s.ok(
                    BOB,
                    &batchPlaceOrdersCall { orders: vec![item(d.close(), d.p(-310), 4, IOC)] }
                        .abi_encode(),
                ),
                "stop" => {
                    s.stop(BOB, d.close(), d.p(-300), 4);
                    s.tick(d.p(-300))
                }
                _ => {
                    let c = s.tick(d.p(-300));
                    assert!(c.evs.iter().any(|e| matches!(e, Ev::Liquidated { user: BOB, .. })));
                    c
                }
            };
            assert_eq!(s.amount(BOB), 0, "{how}");
            assert_eq!(c.resolutions(), vec![(id, 4, ARMED)], "{how}");
            s.assert_legs(ALICE, e, id, 4);
        }
    }
}

/// Legs armed by one match at one trigger price fire in the order they were created, the match's
/// walk order.
#[test]
fn legs_at_one_trigger_fire_in_creation_order() {
    for d in DIRS {
        let mut s = Sim::new();
        let ids = [ALICE, CAROL, ALICE, DAVE]
            .map(|u| s.rest_entry(u, entry(d, 3)));
        let c = s.take(BOB, d.close(), MARK, 12);
        assert_eq!(c.resolutions(), ids.map(|i| (i, 3, ARMED)).to_vec());
        let c = s.tick(d.p(-500));
        assert_eq!(c.triggered(), ids.map(|i| leg_ids(i).1).to_vec());
    }
}

/// §5, the sweep: ALICE's plain stop and her stop-loss leg share one trigger level. The plain one
/// fires first and closes her position, which cancels the leg (11) while the sweep still holds the
/// level. The leg is passed over: no trigger, no error, and the next id of the level fires.
#[test]
fn a_leg_cancelled_under_the_sweep_is_skipped() {
    for d in DIRS {
        let mut s = Sim::new();
        // Her stop is older than the leg, so it is ahead in the level. It needs no position yet.
        let own = s.stop(ALICE, d.close(), d.p(-500), 10);
        s.rest(BOB, d.close(), MARK, 10);
        let (id, _) = s.enter(ALICE, entry(d, 10));
        let (tp_id, sl_id) = leg_ids(id);
        s.seed(CAROL, 2 * d.sign(), 1);
        let behind = s.stop(CAROL, d.close(), d.p(-500), 2);
        s.rest(DAVE, d.open(), d.p(-520), 50);
        let c = s.tick(d.p(-500));
        assert_eq!(c.triggered(), vec![own, behind]);
        assert_eq!(c.algo_cancels(), vec![(tp_id, R_POSITION_CLOSED), (sl_id, R_POSITION_CLOSED)]);
        assert_eq!((s.amount(ALICE), s.amount(CAROL)), (0, 0));
    }
}

/// The same across accounts: ALICE's stop and BOB's take-profit are in one level (they are on
/// opposite sides). Her stop fills BOB's resting close, which ends his position and cancels his leg
/// before the sweep reaches it.
#[test]
fn a_fired_leg_that_ends_a_makers_position_cancels_the_makers_leg_in_the_level() {
    for d in DIRS {
        let other = Dir(d.close());
        let mut s = Sim::new();
        // One trade of 5: ALICE's stop-loss and BOB's take-profit are both 5 % below (for a BUY).
        let a = s.rest_entry(ALICE, entry(d, 5));
        let (b, _) = s.enter(BOB, entry(other, 5).tif(IOC));
        s.rest(BOB, d.open(), d.p(-510), 5);
        let ((a_tp, a_sl), (b_tp, b_sl)) = (leg_ids(a), leg_ids(b));
        let c = s.tick(d.p(-500));
        assert_eq!(c.triggered(), vec![a_sl]);
        assert_eq!((s.amount(ALICE), s.amount(BOB)), (0, 0));
        // ALICE is the taker: her pair first.
        assert_eq!(c.algo_cancels(), [a_tp, b_tp, b_sl].map(|i| (i, R_POSITION_CLOSED)).to_vec());
    }
}

/// The existing budget of a push — 30 fires that place an order — counts legs like any other
/// conditional. 40 accounts hold 2 with a pair for 1: one push fires 30 take-profits and leaves the
/// other 10 pairs whole, the drain fires the 10. Every fired leg takes its own sibling and no
/// other.
#[test]
fn a_push_fires_thirty_legs_and_the_drain_the_rest() {
    for d in DIRS {
        let mut s = Sim::new();
        let mut pairs = Vec::new();
        for k in 0..40 {
            let u = extra(k);
            s.enroll(u);
            s.seed(u, d.sign(), 1);
            pairs.push(leg_ids(s.rest_entry(u, entry(d, 1))));
        }
        let c = s.take(BOB, d.close(), MARK, 40);
        assert_eq!(c.resolutions().len(), 40);
        s.rest(CAROL, d.open(), d.p(480), 40);
        let c = s.tick(d.p(500));
        let fired = |p: &[(Id, Id)]| p.iter().map(|x| x.0).collect::<Vec<_>>();
        let gone = |p: &[(Id, Id)]| p.iter().map(|x| (x.1, R_SIBLING)).collect::<Vec<_>>();
        assert_eq!((c.triggered(), c.algo_cancels()), (fired(&pairs[..30]), gone(&pairs[..30])));
        assert!(pairs[30..].iter().all(|p| s.algo(p.0).is_some() && s.algo(p.1).is_some()));
        let (more, c) = s.drain();
        assert!(!more);
        assert_eq!((c.triggered(), c.algo_cancels()), (fired(&pairs[30..]), gone(&pairs[30..])));
    }
}

/// What is left to protect may be below the market's minimum order: the pair is created and its
/// child closes it all the same. ALICE's entry of 20 closes 9 and opens 1 on a market whose minimum
/// is raised to 5 contracts and $500.
#[test]
fn a_leg_below_the_minimum_order_still_closes() {
    for d in DIRS {
        let mut s = Sim::new();
        s.seed(ALICE, -9 * d.sign(), 1);
        let id = s.rest_entry(ALICE, entry(d, 20));
        let mut m = storage::load_market(&mut s.ctx, M).unwrap().unwrap();
        (m.min_quantity, m.min_notional) = (5, 500_000_000);
        storage::save_market(&mut s.ctx, &m).unwrap();
        s.take(BOB, d.close(), MARK, 10);
        let c = s.ok(ALICE, &cancel(id));
        assert_eq!(c.resolutions(), vec![(id, 1, ARMED)]);
        s.rest(CAROL, d.open(), d.p(-510), 10);
        let (_, sl_id) = leg_ids(id);
        let c = s.tick(d.p(-500));
        assert_eq!((c.triggered(), c.filled(sl_id), s.amount(ALICE)), (vec![sl_id], 1, 0));
    }
}

/// An entry and a leg are different kinds of order to the two cancel selectors: a leg is refused by
/// `cancelOrder`, an entry by `cancelAlgoOrder`, and neither attempt changes anything.
#[test]
fn entries_and_legs_are_cancelled_by_their_own_selectors() {
    let d = Dir(BUY);
    let (mut s, id) = protected(d, 0, entry(d, 5));
    let open = s.rest_entry(ALICE, entry(d, 5));
    let (tp_id, _) = leg_ids(id);
    s.refused(
        ALICE,
        &cancel(tp_id),
        "cancelOrder: order not cancellable (an untriggered conditional order — use \
         cancelAlgoOrder)",
    );
    s.refused(
        ALICE,
        &cancel_algo(open),
        "cancelAlgoOrder: not a conditional order (already triggered — use cancelOrder)",
    );
    s.refused(ALICE, &cancel_algo(leg_ids(open).0), "cancelAlgoOrder: not found");
    s.refused(BOB, &cancel_algo(tp_id), "cancelAlgoOrder: not the owner");
    s.ok(ALICE, &cancel_algo(tp_id));
    s.ok(ALICE, &cancel(open));
}

/// A CROSSED account follows the same rules: its part-filled entry arms, its leg cuts the pair,
/// closing the position ends it — and its liquidation clears entry and legs with 3.
#[test]
fn a_crossed_account_follows_the_same_rules() {
    for d in DIRS {
        let mut s = Sim::new();
        s.ok(
            ALICE,
            &setMarginTypeCall { marketId: M, marginType: 0 }.abi_encode(),
        );
        let e = entry(d, 20);
        let id = s.rest_entry(ALICE, e);
        s.take(BOB, d.close(), MARK, 12);
        let c = s.ok(ALICE, &cancel(id));
        assert_eq!(c.resolutions(), vec![(id, 12, ARMED)]);
        s.rest(CAROL, d.open(), d.p(480), 5);
        let (_, sl_id) = leg_ids(id);
        let c = s.tick(d.p(500));
        assert_eq!(c.reductions(), vec![(sl_id, 7)]);
        s.tick(MARK);
        let c = s.trade(d, ALICE, d.close(), 7);
        assert_eq!((s.amount(ALICE), c.algo_cancels()), (0, vec![(sl_id, R_POSITION_CLOSED)]));

        // Liquidated: 10 held with a pair, 10 more resting (4 of them filled), $200 in the wallet.
        s.ok(ADMIN, &update_market(1_000_000, MAX_PRICE, 5_000));
        let far = |q| entry(d, q).tp(d.p(4_000)).sl(d.p(-4_000));
        let held = s.rest_entry(ALICE, far(10));
        s.take(BOB, d.close(), MARK, 10);
        let part = s.rest_entry(ALICE, far(10));
        s.take(BOB, d.close(), MARK, 4);
        s.set_wallet(ALICE, 0);
        // 14 contracts, 10 % against her: −$140 on nothing.
        let c = s.tick(d.p(-1_000));
        assert_eq!(c.cancels(), vec![(part, R_LIQUIDATION)]);
        assert_eq!(c.resolutions(), vec![(part, 0, CLEARED)]);
        let (tp_id, sl_id) = leg_ids(held);
        assert_eq!(c.algo_cancels()[..2], [(tp_id, R_LIQUIDATION), (sl_id, R_LIQUIDATION)]);
        assert!(s.algos(ALICE).is_empty());
    }
}

/// §8, the v45 flip fee. ALICE holds 10 at 1x and trades 12 the other way at $100 with a 1 % taker
/// fee: $1,000 closed, $200 opened, fee $12. With headroom the new margin pays the opening leg's
/// share, $12 · 200 / 1200 = $2, and keeps $198; without it pays all $12 and keeps $188. A taker
/// that carries TP/SL, or an open entry with TP/SL anywhere, takes the headroom away like an armed
/// conditional; a plain resting order does not.
#[test]
fn an_attached_trigger_takes_away_the_flip_headroom() {
    const WITH_HEADROOM: i64 = 198_000_000;
    const WITHOUT: i64 = 188_000_000;
    for d in DIRS {
        // `d`: the side the flip opens.
        let e = entry(d, 12).tif(IOC);
        let bare = plain(d.open(), MARK, 12, LIMIT, IOC, 0);
        let resting = entry(d, 1).at(d.p(-200)).sl(d.p(-900));
        for (what, taker, margin) in [
            ("nothing", bare.clone(), WITH_HEADROOM),
            ("a plain order", bare.clone(), WITH_HEADROOM),
            ("an entry here", bare.clone(), WITHOUT),
            ("an entry on the other side", bare.clone(), WITHOUT),
            ("an entry in another market", bare.clone(), WITHOUT),
            ("an ended entry", bare.clone(), WITH_HEADROOM),
            ("an armed stop", bare.clone(), WITHOUT),
            ("the taker itself", e.call(), WITHOUT),
        ] {
            let mut s = Sim::new();
            s.seed(ALICE, -10 * d.sign(), 1);
            s.ok(
                ADMIN,
                &setUserFeeRatesCall { user: ALICE, makerFeePpm: 0, takerFeePpm: 10_000 }
                    .abi_encode(),
            );
            match what {
                "a plain order" => {
                    s.rest(ALICE, d.open(), d.p(-200), 1);
                }
                "an entry here" => {
                    s.rest_entry(ALICE, resting);
                }
                "an entry on the other side" => {
                    let o = Dir(d.close());
                    s.rest_entry(ALICE, entry(o, 1).at(o.p(-200)).tp(0).sl(o.p(-900)));
                }
                "an entry in another market" => {
                    let mut m2 = storage::load_market(&mut s.ctx, M).unwrap().unwrap();
                    m2.market_id = 2;
                    crate::tests::save_live_market(&mut s.ctx, &m2).unwrap();
                    storage::save_mark_price(&mut s.ctx, 2, MARK).unwrap();
                    let mut call = placeOrderWithTpslCall::abi_decode(&resting.call()).unwrap();
                    call.marketId = 2;
                    assert!(!s.raw(ALICE, &call.abi_encode()).reverted);
                }
                "an ended entry" => {
                    let id = s.rest_entry(ALICE, resting);
                    s.ok(ALICE, &cancel(id));
                }
                "an armed stop" => {
                    s.stop(ALICE, d.open(), d.p(900), 1);
                }
                _ => {}
            }
            s.rest(BOB, d.close(), MARK, 12);
            s.ok(ALICE, &taker);
            let p = s.pos(ALICE);
            assert_eq!((p.amount, p.margin), (2 * d.sign(), margin), "{d:?} {what}");
        }
    }
}

/// `setMarginType` is refused (-4047) while an entry with TP/SL rests, as for any open order, and
/// free once the entry is gone.
#[test]
fn set_margin_type_is_blocked_while_an_entry_rests() {
    let mut s = Sim::new();
    let to_cross = setMarginTypeCall { marketId: M, marginType: 0 }.abi_encode();
    let id = s.rest_entry(ALICE, entry(Dir(BUY), 2));
    let out = s.raw(ALICE, &to_cross);
    assert!(revert_reason(&out).contains("-4047"), "{}", revert_reason(&out));
    s.ok(ALICE, &cancel(id));
    s.ok(ALICE, &to_cross);
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// §8 Seeded random runs
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// splitmix64.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    /// Uniform in `lo..=hi`.
    fn range(&mut self, lo: i64, hi: i64) -> i64 {
        lo + (self.next() % (hi - lo + 1) as u64) as i64
    }
    fn one_in(&mut self, n: u64) -> bool {
        self.next() % n == 0
    }
    fn pick<T: Copy>(&mut self, v: &[T]) -> Option<T> {
        if v.is_empty() {
            return None;
        }
        Some(v[(self.next() % v.len() as u64) as usize])
    }
}

/// An open entry, as §4 counts it.
#[derive(Clone, Copy, Debug)]
struct Held {
    user: Address,
    side: u8,
    legs: [bool; 2],
    filled: u64,
    /// What it opened in the position life `life`.
    opened: u64,
    life: u64,
}

/// A live leg.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Leg {
    user: Address,
    qty: u64,
    life: u64,
}

/// The leg whose trigger fired, until the next trigger or placement.
#[derive(Clone, Copy, Debug)]
struct Fire {
    id: Id,
    leg: Leg,
    filled: u64,
    /// The other leg was live when this one fired.
    paired: bool,
    /// … and an event has said what became of it.
    told: bool,
}

/// What the spec says each call does to every entry and leg, computed from the plain trading events
/// alone (`OrderPlaced`, `Trade`, `PositionChanged`, `OrderCancelled`, `AlgoOrderTriggered`,
/// `Adl`). It then checks the TP/SL events and the stored state against that.
#[derive(Default)]
struct Model {
    amount: BTreeMap<Address, i64>,
    /// The position generation: one more each time a save finds a non-zero amount and leaves zero
    /// or the other sign.
    life: BTreeMap<Address, u64>,
    entries: BTreeMap<Id, Held>,
    legs: BTreeMap<Id, Leg>,
    /// The last `OrderCancelled` reason of each id.
    reasons: BTreeMap<Id, u8>,
    fire: Option<Fire>,
    /// How often each thing happened (coverage).
    seen: BTreeMap<String, u32>,
    /// Every event so far.
    evs: Vec<Ev>,
}

impl Model {
    fn note(&mut self, what: impl Into<String>) {
        *self.seen.entry(what.into()).or_default() += 1;
    }

    fn save(&mut self, user: Address, amount: i64) {
        let old = self.amount.insert(user, amount).unwrap_or(0);
        if old != 0 && (amount == 0 || (old > 0) != (amount > 0)) {
            *self.life.entry(user).or_default() += 1;
        }
    }

    fn life_of(&self, user: Address) -> u64 {
        self.life.get(&user).copied().unwrap_or(0)
    }

    /// `opened_now` of one entry, in the life its owner's position has after the match.
    fn count(&mut self, id: Id, opened_now: u64) {
        let Some(e) = self.entries.get(&id) else { return };
        let life = self.life_of(e.user);
        let e = self.entries.get_mut(&id).unwrap();
        if opened_now > 0 {
            if e.life != life {
                (e.life, e.opened) = (life, 0);
            }
            e.opened += opened_now;
        }
    }

    /// One match, from its taker's `OrderPlaced` to the next thing that is not part of it.
    fn matched(&mut self, taker: Address, taker_id: Id, rest: &[Ev]) {
        let end = rest
            .iter()
            .position(|e| {
                matches!(
                    e,
                    Ev::Placed { .. }
                        | Ev::Triggered { .. }
                        | Ev::Adl { .. }
                        | Ev::Liquidated { .. }
                )
            })
            .unwrap_or(rest.len());
        let (mut last, mut maker_opened, mut finals) = (None, Vec::new(), BTreeMap::new());
        for e in &rest[..end] {
            match *e {
                Ev::Trade { maker, maker_id, qty, .. } => {
                    for id in [maker_id, taker_id] {
                        if let Some(e) = self.entries.get_mut(&id) {
                            e.filled += qty;
                        }
                    }
                    if let Some(f) = self.fire.as_mut().filter(|f| f.id == taker_id) {
                        f.filled += qty;
                    }
                    last = Some((maker, maker_id, qty));
                }
                Ev::Position { user, amount, closed } => {
                    // A FOK's fill against its own owner nets to zero: nothing opened.
                    if let Some((_, id, qty)) = last.take_if(|l| l.0 == user) {
                        if user != taker {
                            maker_opened.push((id, qty - closed));
                        } else {
                            self.note("self-fill");
                        }
                    }
                    finals.insert(user, amount);
                }
                _ => {}
            }
        }
        let stored = self.amount.get(&taker).copied().unwrap_or(0);
        for (&u, &a) in &finals {
            self.save(u, a);
        }
        for (id, opened_now) in maker_opened {
            self.count(id, opened_now);
        }
        if let Some(&saved) = finals.get(&taker) {
            let (old, new) = (stored.unsigned_abs(), saved.unsigned_abs());
            let same = stored != 0 && (stored > 0) == (saved > 0);
            self.count(taker_id, if same { new.saturating_sub(old) } else { new });
        }
    }

    fn end_fire(&mut self) {
        let Some(f) = self.fire.take() else { return };
        if !f.paired {
            return;
        }
        let ended = self.life_of(f.leg.user) != f.leg.life;
        assert_eq!(f.told, ended || f.filled > 0, "the pair of a fired leg: {f:?}");
        if f.filled == 0 {
            self.note("fire: nothing filled");
        }
    }

    /// Follows one call. `clearing`: it was `cancelAllOrders`.
    fn follow(&mut self, evs: &[Ev], clearing: bool) {
        self.evs.extend_from_slice(evs);
        let mut adl = false;
        for (i, e) in evs.iter().enumerate() {
            match *e {
                Ev::Placed { user, id, side, .. } => {
                    adl = false;
                    if self.fire.is_some_and(|f| f.id != id) {
                        self.end_fire();
                    }
                    if let Some(Ev::Attached { tp, sl, .. }) = evs.get(i + 1) {
                        let legs = [*tp != 0, *sl != 0];
                        let life = 0;
                        self.entries
                            .insert(id, Held { user, side, legs, filled: 0, opened: 0, life });
                    }
                    self.matched(user, id, &evs[i + 1..]);
                }
                Ev::Adl { .. } => adl = true,
                Ev::Position { user, amount, .. } if adl => self.save(user, amount),
                Ev::Cancelled { id, reason, .. } => {
                    self.reasons.insert(id, reason);
                }
                Ev::Resolved { user, id, qty, outcome } => {
                    self.resolve(user, id, qty, outcome, clearing)
                }
                Ev::Triggered { user, id, .. } => {
                    adl = false;
                    self.end_fire();
                    if let Some(leg) = self.legs.remove(&id) {
                        assert_eq!(leg.life, self.life_of(user), "a dead leg fired");
                        let paired = self.legs.contains_key(&sibling(id));
                        self.fire = Some(Fire { id, leg, filled: 0, paired, told: false });
                    }
                }
                Ev::AlgoCancelled { user, id, reason } => self.leg_cancelled(user, id, reason),
                Ev::Reduced { id, qty, .. } => {
                    let f = self.fire.as_mut().expect("AlgoOrderReduced outside a fire");
                    assert_eq!(id, sibling(f.id));
                    let left = f.leg.qty - f.filled;
                    assert!(f.filled > 0 && left > 0 && qty == left, "{f:?} reduced to {qty}");
                    f.told = true;
                    self.legs.get_mut(&id).expect("a live pair").qty = qty;
                    self.note("reduced");
                }
                _ => {}
            }
        }
        self.end_fire();
    }

    fn leg_cancelled(&mut self, user: Address, id: Id, reason: u8) {
        if matches!(reason, R_LIQUIDATION | R_ADL) {
            self.end_fire(); // the sweep has gone on to the liquidations
        }
        if self.fire.is_some_and(|f| f.id == id) {
            // Only its fee can be refused here; the pair must then stay as it is.
            assert_eq!(reason, R_REJECTED, "the fired leg {id:?} was spent");
            self.note("fired leg refused");
            return;
        }
        let Some(leg) = self.legs.remove(&id) else {
            assert_ne!(reason, R_SIBLING, "14 is for legs");
            return; // a plain conditional
        };
        assert_eq!(leg.user, user);
        self.note(format!("leg cancelled: {reason}"));
        let pair = self.fire.filter(|f| sibling(f.id) == id);
        match reason {
            R_POSITION_CLOSED => {
                assert_ne!(leg.life, self.life_of(user), "11 with the position still open")
            }
            R_SIBLING => {
                let f = pair.expect("14 outside the pair's fire");
                assert_eq!(f.filled, f.leg.qty, "14 although {f:?} left something");
                assert_eq!(leg.life, self.life_of(user), "14 although the position ended");
            }
            R_USER | R_LIQUIDATION | R_ADL => {}
            _ => panic!("leg {id:?} cancelled with {reason}"),
        }
        if pair.is_some() {
            self.fire.as_mut().unwrap().told = true;
        }
    }

    fn resolve(&mut self, user: Address, id: Id, qty: u64, outcome: u8, clearing: bool) {
        let e = self.entries.remove(&id).expect("an entry the model knows");
        let reason = self.reasons.get(&id).copied();
        // In these runs reason 3 comes from a liquidation only (nobody is in a cross episode).
        let cleared = clearing || matches!(reason, Some(R_LIQUIDATION | R_ADL | R_MARKET));
        let amount = self.amount.get(&user).copied().unwrap_or(0);
        let ours = amount != 0 && (amount > 0) == (e.side == BUY) && e.life == self.life_of(user);
        let open = if ours { e.opened.min(amount.unsigned_abs()) } else { 0 };
        let want = match (cleared, e.filled, open) {
            (true, ..) => (0, CLEARED),
            (_, 0, _) => (0, NOT_FILLED),
            (_, _, 0) => (0, NOTHING_OPEN),
            (_, _, q) => (q, ARMED),
        };
        assert_eq!((qty, outcome), want, "{id:?} {e:?}, position {amount}, reason {reason:?}");
        let how = reason.map_or("filled or expired".into(), |r| format!("cancelled with {r}"));
        self.note(format!("outcome {outcome}"));
        self.note(format!("entry {how}"));
        if outcome == ARMED {
            let (tp_id, sl_id) = leg_ids(id);
            for (leg, there) in [(tp_id, e.legs[0]), (sl_id, e.legs[1])] {
                if there {
                    self.legs.insert(leg, Leg { user, qty, life: e.life });
                }
            }
        }
    }

    /// The stored state is the model's.
    fn compare(&self, s: &mut Sim) {
        let open: Vec<Id> = s.open.keys().copied().collect();
        assert_eq!(open, self.entries.keys().copied().collect::<Vec<_>>());
        for (&id, e) in &self.entries {
            let r = s.record(id).unwrap();
            assert_eq!((r.filled, r.attached.opened), (e.filled, e.opened), "{id:?} {e:?}");
            if e.opened > 0 {
                assert_eq!(r.position_generation, e.life, "{id:?} {e:?}");
            }
        }
        let mut stored = BTreeMap::new();
        for id in s.ids.clone() {
            if let Some(r) = s.record(id).filter(|r| r.is_attached_leg()) {
                let user = Address::from(r.owner);
                stored.insert(id, Leg { user, qty: r.quantity, life: r.position_generation });
            }
        }
        assert_eq!(stored, self.legs, "the live legs");
        // The pass of §7 always reaches everybody here (4 accounts of at most 32), so no leg
        // outlives its position.
        for (id, leg) in &self.legs {
            assert_eq!(leg.life, self.life_of(leg.user), "{id:?} is dead");
        }
        for u in [ALICE, BOB, CAROL, DAVE] {
            let p = s.pos(u);
            assert_eq!(
                (p.amount, p.generation),
                (self.amount.get(&u).copied().unwrap_or(0), self.life_of(u)),
                "the position of {u}"
            );
        }
    }
}

/// The refusal §3 and §4 give `e` in this state, `None` when they accept it.
fn predicted(s: &mut Sim, user: Address, e: Entry) -> Option<String> {
    let d = Dir(e.side);
    let past = |a: u64, b: u64| if e.side == BUY { a > b } else { a < b };
    let mark = s.mark();
    let hot = storage::load_market_hot(&mut s.ctx, M).unwrap();
    let quote = if e.side == BUY { hot.best_ask } else { hot.best_bid };
    let limit = e.kind == LIMIT;
    let now = !limit || (e.tif != PO && quote != 0 && !past(quote, e.price));
    if e.tp == 0 && e.sl == 0 {
        return Some(E_REQUIRED.into());
    }
    if e.tp != 0 {
        if limit && !past(e.tp, e.price) {
            return Some(d.e_tp_price());
        }
        if now && !past(e.tp, mark) {
            return Some(d.e_tp_mark());
        }
    }
    if e.sl != 0 {
        if limit && !past(e.price, e.sl) {
            return Some(d.e_sl_price());
        }
        if !past(mark, e.sl) {
            return Some(d.e_sl_mark());
        }
    }
    let (book, live, reserved) = s.load(user);
    if live + reserved + e.legs() > ALGO_CAP {
        return Some(E_ALGO_CAP.into());
    }
    let rests = usize::from(limit && matches!(e.tif, GTC | PO));
    if book + live + reserved + e.legs() + rests > OPEN_CAP {
        return Some(E_OPEN_CAP.into());
    }
    None
}

/// A random entry around the current mark; roughly one in eight breaks a direction rule.
fn random_entry(s: &mut Sim, r: &mut Rng, spread: i64) -> Entry {
    let side = r.range(0, 1) as u8;
    let mark = s.mark() as i64;
    let sign = Dir(side).sign();
    let t = TICK as i64;
    let (kind, tif) = match r.range(0, 9) {
        0..=6 => (LIMIT, GTC),
        7 => (LIMIT, PO),
        8 => (LIMIT, IOC),
        _ => (MKT, IOC),
    };
    let tif = if tif == IOC && kind == LIMIT && r.one_in(2) { FOK } else { tif };
    let price = if kind == MKT { 0 } else { mark - sign * t * r.range(-spread / 4, spread) };
    let base = if kind == MKT { mark } else { price };
    let flags = [0, 0, 0, EXPIRE_TAKER, EXPIRE_BOTH][r.range(0, 4) as usize];
    // A third are large: they rest part filled while the position moves under them.
    let qty = if r.one_in(3) { r.range(15, 60) } else { r.range(1, 12) } as u64;
    let mut e = Entry { side, price: price as u64, qty, kind, tif, flags, tp: 0, sl: 0 };
    let legs = r.range(0, 4);
    if legs != 1 {
        e.tp = (base + sign * t * r.range(-1, 60)) as u64;
    }
    if legs != 2 {
        // Beyond the worse of the price and the mark.
        let worse = if side == BUY { base.min(mark) } else { base.max(mark) };
        e.sl = (worse - sign * t * r.range(-1, 60)) as u64;
    }
    e
}

/// `steps` random calls by four accounts, each followed by the global checks and compared with
/// the [`Model`]. ALICE and BOB trade at 3x, CAROL on cross margin when `seed` is a multiple of 3.
/// Odd seeds are TIGHT: small wallets and a 2 % taker fee for ALICE, so that margin covers,
/// insolvent makers and refused fires happen too.
fn random_run(seed: u64, steps: usize) -> Run {
    let tight = seed % 2 == 1;
    let users = [ALICE, BOB, CAROL, DAVE];
    let (mut s, mut r, mut m) = (Sim::new(), Rng(seed), Model::default());
    s.leverage(ALICE, 3);
    s.leverage(BOB, 3);
    if seed % 3 == 0 {
        s.ok(CAROL, &setMarginTypeCall { marketId: M, marginType: 0 }.abi_encode());
    }
    if tight {
        for u in users {
            s.set_wallet(u, r.range(1_500, 4_000) * 1_000_000);
        }
        s.ok(
            ADMIN,
            &setUserFeeRatesCall { user: ALICE, makerFeePpm: 0, takerFeePpm: 20_000 }.abi_encode(),
        );
    }
    for _ in 0..steps {
        let u = r.pick(&users).unwrap();
        let mine: Vec<Id> = {
            let buys = storage::load_buy_orders(&mut s.ctx, u, M).unwrap();
            let sells = storage::load_sell_orders(&mut s.ctx, u, M).unwrap();
            buys.iter().chain(sells.iter()).map(|e| Id(e.order_id)).collect()
        };
        if tight && r.one_in(30) {
            // Broke for a while: a maker that cannot carry its next fill is cancelled (2), and a
            // leg whose fee cannot be paid is refused (10).
            let w = [0, -5_000, r.range(1_500, 4_000)][r.range(0, 2) as usize];
            s.set_wallet(u, w * 1_000_000);
        }
        let mark = s.mark() as i64;
        let mut clearing = false;
        // `None`: a refused placement, already checked; the state has not moved.
        let c: Option<Call> = match r.range(0, 99) {
            0..=37 => {
                let e = random_entry(&mut s, &mut r, 30);
                match predicted(&mut s, u, e) {
                    Some(text) => {
                        s.refused(u, &e.call(), &text);
                        m.note(format!("refused: {text}"));
                        None
                    }
                    None => try_place(&mut s, u, &e.call(), "placeOrderWithTpsl"),
                }
            }
            38..=40 => {
                // A batch: what its items do to the owner's entries and legs happens under the
                // batch's working set.
                let items = (0..r.range(2, 4))
                    .map(|_| {
                        let side = r.range(0, 1) as u8;
                        let price = (mark - Dir(side).sign() * 10 * r.range(-15, 15)) as u64;
                        let tif = if r.one_in(2) { IOC } else { GTC };
                        item(side, price, r.range(1, 15) as u64, tif)
                    })
                    .collect();
                Some(s.ok(u, &batchPlaceOrdersCall { orders: items }.abi_encode()))
            }
            41..=47 => {
                let side = r.range(0, 1) as u8;
                // A resting quote, or a FOK through the book — which may meet its owner's orders.
                let (tif, from, to) = if r.one_in(3) { (FOK, -40, -10) } else { (GTC, -5, 30) };
                let price = (mark - Dir(side).sign() * 10 * r.range(from, to)) as u64;
                let q = r.range(1, 12) as u64;
                try_place(&mut s, u, &plain(side, price, q, LIMIT, tif, 0), "placeOrderWithTpsl")
            }
            48..=61 => {
                // A taker through the book: this is what fills entries.
                let q = r.range(1, 30) as u64;
                let side = r.range(0, 1) as u8;
                try_place(&mut s, u, &plain(side, 0, q, MKT, IOC, 0), "placeOrderWithTpsl")
            }
            62..=65 => {
                let side = r.range(0, 1) as u8;
                let trigger = mark + (if side == BUY { 10 } else { -10 }) * r.range(5, 80);
                let input = algo(STOP_MARKET, side, trigger as u64, 0, r.range(1, 12) as u64, RO);
                let (_, live, reserved) = s.load(u);
                if live + reserved >= ALGO_CAP {
                    s.refused(u, &input, E_PLACE_ALGO_CAP);
                    None
                } else {
                    Some(s.ok(u, &input))
                }
            }
            66..=73 => r.pick(&mine).map(|id| s.ok(u, &cancel(id))),
            74..=75 => {
                let ids: Vec<Id> = mine.iter().copied().take(4).collect();
                (!ids.is_empty()).then(|| s.ok(u, &batch_cancel(&ids)))
            }
            76..=77 => r.pick(&mine).map(|id| {
                let side = r.range(0, 1) as u8;
                let price = (mark - Dir(side).sign() * 10 * r.range(-15, 30)) as u64;
                let tif = if r.one_in(2) { IOC } else { GTC };
                s.ok(u, &modify(&[id], vec![item(side, price, r.range(1, 15) as u64, tif)]))
            }),
            78..=81 => {
                let algos = s.algos(u);
                r.pick(&algos).map(|id| s.ok(u, &cancel_algo(id)))
            }
            82 => {
                clearing = true;
                Some(s.ok(u, &cancel_all()))
            }
            _ => {
                let swing = if r.one_in(5) { 22 } else { 3 };
                let index = mark + mark * r.range(-swing, swing) / 100;
                let index = index.clamp(5_000, 20_000) / 10 * 10;
                let c = s.tick(index as u64);
                m.follow(&c.evs, false);
                while storage::load_market_ref(&mut s.ctx, M).unwrap().unwrap().deferred_work != 0 {
                    m.compare(&mut s);
                    let (_, c) = s.drain();
                    m.follow(&c.evs, false);
                    if c.evs.is_empty() {
                        break; // the rest waits for a counterparty
                    }
                }
                m.compare(&mut s);
                continue;
            }
        };
        if let Some(c) = c {
            m.follow(&c.evs, clearing);
        }
        m.compare(&mut s);
    }
    // Everything still open resolves when its owners clear the market.
    for u in users {
        let c = s.ok(u, &cancel_all());
        m.follow(&c.evs, true);
        m.compare(&mut s);
        assert!(s.algos(u).is_empty());
    }
    assert!(s.open.is_empty(), "every OrderTpslAttached got its OrderTpslResolved");
    assert!(storage::load_algo_up_prices(&mut s.ctx, M).unwrap().is_empty());
    assert!(storage::load_algo_down_prices(&mut s.ctx, M).unwrap().is_empty());
    Run { seen: m.seen, evs: m.evs, world: s.world() }
}

/// One finished random run: its coverage, its whole event stream, its last state.
struct Run {
    seen: BTreeMap<String, u32>,
    evs: Vec<Ev>,
    world: Vec<Vec<u8>>,
}

/// A placement the rules of the spec accept: it succeeds, or `placeOrder`'s own market checks
/// refuse it (margin, PostOnly, the price band) — never a text of this feature, never a cap.
fn try_place(s: &mut Sim, u: Address, input: &[u8], never: &str) -> Option<Call> {
    let before = s.value();
    let writes = s.ctx.perp_write_count();
    let out = s.raw(u, input);
    if out.reverted {
        let text = revert_reason(&out);
        assert!(!text.starts_with(never) && text != E_OPEN_CAP, "refused with `{text}`");
        assert_eq!(s.ctx.perp_write_count(), writes);
        return None;
    }
    assert_eq!(s.value(), before, "value not conserved");
    Some(s.finish(out))
}

fn merged(runs: impl IntoIterator<Item = BTreeMap<String, u32>>) -> BTreeMap<String, u32> {
    let mut all = BTreeMap::new();
    for r in runs {
        for (k, v) in r {
            *all.entry(k).or_default() += v;
        }
    }
    all
}

/// Four accounts, 8 runs of 400 calls (`TPSL_FUZZ_SEEDS` and `TPSL_FUZZ_STEPS` for more): place,
/// cancel, batch, modify, fill, pushes that fire legs, expire orders and liquidate, cancel-all.
/// Every call is held to the global checks and to the model; the coverage floor says the runs reach
/// what they are for.
#[test]
fn random_runs_agree_with_the_model() {
    let var = |name: &str, default| {
        std::env::var(name).ok().map_or(default, |v| v.parse::<u64>().unwrap())
    };
    let (seeds, steps) = (var("TPSL_FUZZ_SEEDS", 8), var("TPSL_FUZZ_STEPS", 400) as usize);
    let seen = merged((0..seeds).map(|seed| random_run(seed, steps).seen));
    println!("{seen:#?}");
    for what in [
        "outcome 0",
        "outcome 1",
        "outcome 2",
        "outcome 3",
        "entry filled or expired",
        "entry cancelled with 0",
        "entry cancelled with 1",
        "entry cancelled with 2",
        "entry cancelled with 3",
        "entry cancelled with 4",
        "entry cancelled with 8",
        "entry cancelled with 9",
        "leg cancelled: 0",
        "leg cancelled: 3",
        "leg cancelled: 8",
        "leg cancelled: 11",
        "leg cancelled: 14",
        "reduced",
        "fire: nothing filled",
        "self-fill",
    ] {
        assert!(seen.contains_key(what), "never happened: {what}\n{seen:#?}");
    }
}

/// The same calls give the same events in the same order and the same state, whatever a hash map's
/// iteration order: the property two nodes need.
#[test]
fn the_same_run_twice_is_identical() {
    for seed in [2, 3] {
        let (a, b) = (random_run(seed, 250), random_run(seed, 250));
        assert_eq!(a.evs.len(), b.evs.len());
        assert!(a.evs == b.evs && a.world == b.world, "seed {seed}");
    }
}

/// Capacity alone: one account that mostly places, on both sides and far from any fill, with plain
/// orders, conditionals and entries of one or two triggers of every kind, some cancelled, some
/// completed by BOB. Each placement is predicted exactly: accepted, or refused with the cap's text.
#[test]
fn random_placements_are_refused_exactly_at_the_caps() {
    let mut refusals: BTreeMap<String, u32> = BTreeMap::new();
    for seed in 0..4u64 {
        let (mut s, mut r) = (Sim::new(), Rng(0xCA9 + seed));
        let mut peak = (0, 0);
        for _ in 0..500 {
            let side = r.range(0, 1) as u8;
            let d = Dir(side);
            let (book, live, reserved) = s.load(ALICE);
            peak = (peak.0.max(live + reserved), peak.1.max(book + live + reserved));
            // Bids at 9_900, asks at 10_100: nothing crosses.
            match r.range(0, 19) {
                0..=9 => {
                    let input = plain(side, deep(d), 1, LIMIT, GTC, 0);
                    if book + live + reserved + 1 > OPEN_CAP {
                        s.refused(ALICE, &input, E_OPEN_CAP);
                        *refusals.entry("plain".into()).or_default() += 1;
                    } else {
                        s.ok(ALICE, &input);
                    }
                }
                10 => {
                    let trigger = if side == BUY { 11_500 } else { 8_500 };
                    let input = algo(STOP_MARKET, side, trigger, 0, 1, RO);
                    if live + reserved + 1 > ALGO_CAP {
                        s.refused(ALICE, &input, E_PLACE_ALGO_CAP);
                    } else if book + live + reserved + 1 > OPEN_CAP {
                        s.refused(ALICE, &input, E_PLACE_ALGO_OPEN_CAP);
                        *refusals.entry("algo at 200".into()).or_default() += 1;
                    } else {
                        s.ok(ALICE, &input);
                    }
                }
                11..=16 => {
                    let mut e = entry(d, 1).at(deep(d));
                    e = match r.range(0, 5) {
                        0 => e.tif(PO),
                        1 => e.tif(IOC),
                        // It meets her own quotes, and must stop there rather than cancel them.
                        2 => e.market().flags(EXPIRE_TAKER),
                        _ => e,
                    };
                    e = match r.range(0, 2) {
                        0 => e.tp(0),
                        1 => e.sl(0),
                        _ => e,
                    };
                    match predicted(&mut s, ALICE, e) {
                        Some(text) => {
                            s.refused(ALICE, &e.call(), &text);
                            *refusals.entry(text).or_default() += 1;
                        }
                        None => {
                            s.enter(ALICE, e);
                        }
                    }
                }
                17 => {
                    let open: Vec<Id> = s.open.keys().copied().collect();
                    if let Some(id) = r.pick(&open) {
                        s.ok(ALICE, &cancel(id));
                    }
                }
                18 => {
                    let algos = s.algos(ALICE);
                    if let Some(id) = r.pick(&algos) {
                        s.ok(ALICE, &cancel_algo(id));
                    }
                }
                _ => {
                    // BOB takes up to 3 of ALICE's quotes: entries among them become legs.
                    let q = r.range(1, 3) as u64;
                    s.take(BOB, 1 - side, deep(d), q);
                }
            }
        }
        assert_eq!(peak, (ALGO_CAP, OPEN_CAP), "seed {seed}: both caps were reached exactly");
    }
    for what in [E_ALGO_CAP, E_OPEN_CAP, "plain"] {
        assert!(refusals.contains_key(what), "{what}: {refusals:?}");
    }
}

/// The position ends (v47, section 7) for every kind of position-bound conditional, written
/// independently from the specification: a child of this module for its helpers.
#[path = "position_end_spec.rs"]
mod position_end_spec;
