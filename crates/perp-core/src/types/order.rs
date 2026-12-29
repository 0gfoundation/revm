//! Order types for the PerpDEX precompile.
use primitives::keccak256;
use serde::{Deserialize, Serialize};
use serde_repr::{Deserialize_repr, Serialize_repr};

// ── Enums ─────────────────────────────────────────────────────────────────
// Enums serialize as their `u8` discriminant (serde_repr) rather than the variant NAME string
// (P4/#20) — e.g. OrderStatus "PartiallyFilled" 16 B → 1 B in every Order blob.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize_repr, Deserialize_repr)]
#[repr(u8)]
pub enum Side {
    Buy = 0,
    Sell = 1,
}

impl Side {
    #[inline]
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Side::Buy),
            1 => Some(Side::Sell),
            _ => None,
        }
    }
    #[inline]
    pub fn opposite(self) -> Self {
        match self {
            Side::Buy => Side::Sell,
            Side::Sell => Side::Buy,
        }
    }
}

/// Only Limit and Market are implemented; other types are reserved for future use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize_repr, Deserialize_repr)]
#[repr(u8)]
pub enum OrderType {
    Limit = 0,
    Market = 1,
}

impl OrderType {
    #[inline]
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(OrderType::Limit),
            1 => Some(OrderType::Market),
            _ => None,
        }
    }
}

/// Conditional (algo) order type — the `type` field of Binance's Algo Order API under
/// `algoType=CONDITIONAL`. Named for parity; `type` is a reserved word in Solidity, so the ABI
/// calls the slot `orderType`.
///
/// The four values collapse to TWO trigger directions once combined with `side`, which is why
/// [`Order::trigger_up`] is a single bit rather than a copy of this enum:
///
/// ```text
/// mark >= trigger   <-  STOP BUY,  TAKE_PROFIT SELL
/// mark <= trigger   <-  STOP SELL, TAKE_PROFIT BUY
/// ```
///
/// `TRAILING_STOP_MARKET` (4) is the one type whose trigger MOVES: it follows the highest (SELL) or
/// lowest (BUY) mark since it activated, and fires a callback-rate retracement away from it. Its
/// `trigger_up` is the ACTIVATION direction (see [`Self::trigger_up`]); the moving trigger itself
/// is not on the order record at all — it lives in the per-market trailing structure
/// (`perp-engine` `trailing`), so a new extreme rewrites no order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize_repr, Deserialize_repr)]
#[repr(u8)]
pub enum AlgoOrderType {
    /// Trigger, then REST a limit order at `price`.
    Stop = 0,
    /// Trigger, then take the book at market. Unfilled remainder EXPIRES (Binance parity).
    StopMarket = 1,
    /// Mirror of `Stop` on the other side of the mark.
    TakeProfit = 2,
    /// Mirror of `StopMarket`.
    TakeProfitMarket = 3,
    /// Binance `TRAILING_STOP_MARKET`: activate when the mark reaches the activation price (or at
    /// placement), then fire at market once the mark retraces the callback rate from the best mark
    /// seen since activation. Unfilled remainder EXPIRES, like `StopMarket`.
    TrailingStopMarket = 4,
}

impl AlgoOrderType {
    #[inline]
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Stop),
            1 => Some(Self::StopMarket),
            2 => Some(Self::TakeProfit),
            3 => Some(Self::TakeProfitMarket),
            4 => Some(Self::TrailingStopMarket),
            _ => None,
        }
    }

    /// `true` when the triggered order takes the book at market rather than resting.
    #[inline]
    pub fn is_market(self) -> bool {
        matches!(
            self,
            Self::StopMarket | Self::TakeProfitMarket | Self::TrailingStopMarket
        )
    }

    /// The trigger direction for this (type, side) pair: `true` = fires when `mark >= trigger`.
    ///
    /// A STOP protects against the price moving AGAINST the position, a TAKE_PROFIT against it
    /// running away in your favour — so for a given side the two are exact opposites, and the
    /// four combinations collapse to two.
    ///
    /// For `TRAILING_STOP_MARKET` this is the ACTIVATION direction, not the firing one: a SELL
    /// activates once `mark >= activatePrice` (it then trails the high and fires on the way DOWN),
    /// a BUY once `mark <= activatePrice`. Placement's "would immediately trigger" refusal reads it
    /// the same way, which is Binance's `-2021` for an activation price on the wrong side.
    #[inline]
    pub fn trigger_up(self, side: Side) -> bool {
        let is_buy = matches!(side, Side::Buy);
        match self {
            Self::Stop | Self::StopMarket => is_buy,
            Self::TakeProfit | Self::TakeProfitMarket | Self::TrailingStopMarket => !is_buy,
        }
    }
}

/// `workingType` — which price the trigger is evaluated against.
///
/// ⚠️ Binance's DEFAULT is `CONTRACT_PRICE` (the last trade). We accept only `MARK_PRICE`, and
/// reject the other value LOUDLY rather than silently substituting: a client ported from Binance
/// that omits the field is relying on contract-price semantics, and quietly giving it something
/// else is the worst of both worlds.
///
/// Contract price moves on every fill, so honouring it would mean evaluating triggers inside the
/// match loop — and it is manipulable by a single wick on a thin book, which is precisely why
/// Binance needs its `priceProtect` flag. Our mark is `median(price1, price2, contract)` and is
/// already wick-resistant, so `priceProtect` has nothing to protect against here and is absent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum WorkingType {
    MarkPrice = 0,
    ContractPrice = 1,
}

/// `algoType` — Binance's Algo Order API also serves TWAP/VP execution algos. We implement only
/// the conditional family; the field is carried so adding the others later needs no new selector.
pub const ALGO_TYPE_CONDITIONAL: u8 = 0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize_repr, Deserialize_repr)]
#[repr(u8)]
pub enum TimeInForce {
    /// Good Till Cancel – resting order until manually cancelled.
    Gtc = 0,
    /// Immediate or Cancel – fill what you can, cancel the rest.
    Ioc = 1,
    /// Fill or Kill – fill entirely or cancel entirely.
    Fok = 2,
    /// Post-Only – reject if the order would immediately match.
    PostOnly = 3,
}

impl TimeInForce {
    #[inline]
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(TimeInForce::Gtc),
            1 => Some(TimeInForce::Ioc),
            2 => Some(TimeInForce::Fok),
            3 => Some(TimeInForce::PostOnly),
            _ => None,
        }
    }
}

/// What an order **is**, as ONE value — the engine's internal order model.
///
/// The wire carries `(orderType, tif)` as two independent `uint8`s, and their product contains
/// combinations that are not products at all:
///
/// * `Market + Fok` — all-or-nothing *at market*. **No exchange sells this**: Binance spot rejects
///   a `timeInForce` on a MARKET order outright, and USDⓈ-M bounds a market order with the
///   mark-anchored Price Cap/Floor Ratio, not with a TIF.
/// * `Market + PostOnly` — a "never take liquidity" flag on the one order type that does nothing
///   BUT take liquidity.
/// * `Market + Gtc` — "good till cancelled", whose remainder is discarded on the spot. The name
///   lies about the behaviour.
///
/// Collapsing the pair into this enum at the validation boundary ([`Self::from_parts`]) makes all
/// three UNREPRESENTABLE past that boundary: a market order has no TIF field to set, so no code
/// downstream can branch on one, and no future edit can accidentally grow a fourth meaning.
///
/// The mechanism this encodes: **a market order is an immediate-or-cancel with a price band.** It
/// matches from the best price inward and stops on (a) fully filled, (b) the exchange price band,
/// or (c) an exhausted book; whatever is left is discarded and never rests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrderKind {
    /// A market order: implicitly immediate-or-cancel, bounded by the price band. Carries NO
    /// time-in-force — that is the whole point of this type.
    Market,
    /// A limit order at the given time-in-force. All four TIFs are products here.
    Limit(TimeInForce),
}

impl OrderKind {
    /// The ONE mapping from the validated wire pair into the internal model.
    /// `None` = an illegal pair (a market order carrying a TIF that is not the unset placeholder);
    /// the caller turns that into a reject. Both inputs are already-decoded enums, so `None` has
    /// exactly one meaning.
    ///
    /// `Market + Gtc` is ACCEPTED and means `Market`: `Gtc` is discriminant 0, i.e. what a caller
    /// that leaves the field unset sends, and it is the placeholder Binance's own spot response
    /// echoes back on a market order. `Market + Ioc` is accepted as the explicit spelling of what a
    /// market order already is. `Fok` and `PostOnly` on a market order are the substantive rejects —
    /// each names a product that does not exist.
    #[inline]
    pub fn from_parts(order_type: OrderType, tif: TimeInForce) -> Option<Self> {
        // Deliberately exhaustive (no `_` arm): a new OrderType or TimeInForce variant must come
        // back here and state its legality instead of silently inheriting one.
        match (order_type, tif) {
            (OrderType::Limit, t) => Some(OrderKind::Limit(t)),
            (OrderType::Market, TimeInForce::Gtc | TimeInForce::Ioc) => Some(OrderKind::Market),
            (OrderType::Market, TimeInForce::Fok | TimeInForce::PostOnly) => None,
        }
    }

    /// The `orderType` this kind reports on the wire (the `Order` record + `OrderPlaced`).
    #[inline]
    pub fn order_type(self) -> OrderType {
        match self {
            OrderKind::Market => OrderType::Market,
            OrderKind::Limit(_) => OrderType::Limit,
        }
    }

    /// The `tif` this kind reports on the wire. A market order reports `Ioc`, because that is what
    /// it is — the placeholder `Gtc` a caller may have sent is not echoed back as a promise the
    /// engine does not keep.
    #[inline]
    pub fn tif(self) -> TimeInForce {
        match self {
            OrderKind::Market => TimeInForce::Ioc,
            OrderKind::Limit(t) => t,
        }
    }

    /// Does this kind honour a limit price while walking the book? Only a limit order does; a
    /// market order walks until the band or the book stops it.
    #[inline]
    pub fn is_limit(self) -> bool {
        matches!(self, OrderKind::Limit(_))
    }

    /// All-or-nothing: the match must be reverted unless it fills completely.
    #[inline]
    pub fn is_fok(self) -> bool {
        matches!(self, OrderKind::Limit(TimeInForce::Fok))
    }

    /// Does an unmatched remainder REST in the book? Only a GTC limit order rests: IOC, FOK and
    /// market remainders are discarded (`Expired`) and PostOnly never matched in the first place.
    /// This is the derivation that replaced `match_order`'s `rest_remainder` bool.
    #[inline]
    pub fn rests_remainder(self) -> bool {
        matches!(self, OrderKind::Limit(TimeInForce::Gtc))
    }

    /// Does self-trade prevention apply when this order is the TAKER? (A resting order's own kind
    /// is never consulted: STP is decided by the taker's mode alone, and a resting order — a GTC
    /// remainder, a PostOnly, or a fired conditional's rest — is cancelled as a maker like any
    /// other, whatever its own kind or mode. A FOK never rests.)
    ///
    /// GTC, IOC and market orders: yes. FOK and PostOnly: no — Binance: "STP won't take effect"
    /// for them. A PostOnly taker never reaches the matcher anyway (it rejects on a cross), and a
    /// FOK keeps today's behaviour of trading with its owner's own liquidity.
    ///
    /// Deliberately EXHAUSTIVE (no `_` arm): a new TIF (GTD, …) must come back here and state
    /// whether STP applies to it instead of silently inheriting an answer.
    #[inline]
    pub fn stp_applies(self) -> bool {
        match self {
            OrderKind::Market => true,
            OrderKind::Limit(TimeInForce::Gtc | TimeInForce::Ioc) => true,
            OrderKind::Limit(TimeInForce::Fok | TimeInForce::PostOnly) => false,
        }
    }

    /// Does this order have a POSITION IN THE OWNER'S OWN RESTING QUEUE — i.e. is its limit price
    /// meaningful as "when do I fill relative to my other orders"?
    ///
    /// True only for GTC and PostOnly. A market, IOC or FOK order takes liquidity IMMEDIATELY, so
    /// nothing the owner has resting can precede it and its price says nothing about ordering — a
    /// market order's price is not even set (`placeOrder` ignores it, callers send 0).
    ///
    /// # Why reduce-only admission needs exactly this distinction
    ///
    /// The prefix condition ranks an order against the owner's same-side book by distance from the
    /// touch. Feeding it the price of an order that does not queue produces nonsense, and on the BUY
    /// side the nonsense is catastrophic: `distance_from_touch(Buy, 0)` is `u64::MAX`, the FARTHEST
    /// possible, so a market reduce-only buy was ranked behind every one of the owner's resting buys
    /// and refused for "capacity exhausted" — it BLOCKED closing a position, which is the one thing
    /// reduce-only exists to do.
    ///
    /// ⚠️ A crossing GTC is deliberately treated as resting for its WHOLE quantity even though part
    /// of it fills immediately. That is conservative — it can only reject more, never admit an order
    /// that could open — and it avoids splitting one order across two rankings.
    #[inline]
    pub fn has_resting_queue_position(self) -> bool {
        matches!(
            self,
            OrderKind::Limit(TimeInForce::Gtc) | OrderKind::Limit(TimeInForce::PostOnly)
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize_repr, Deserialize_repr)]
#[repr(u8)]
pub enum OrderStatus {
    Open = 0,
    PartiallyFilled = 1,
    Filled = 2,
    Cancelled = 3,
    /// TIF-based system cancellation: IOC/FOK that could not be completely
    /// filled.  Mirrors Binance's EXPIRED status — distinct from Cancelled
    /// (user-initiated) so consumers can tell the two apart.
    Expired = 4,
}

impl OrderStatus {
    /// A terminal status = the order will never trade again. Under delete-on-terminal the order
    /// record is DELETED from storage the moment it reaches one of these (history is disposable —
    /// off-chain indexers reconstruct it from the OrderFilled/OrderCancelled event stream), so the
    /// order map holds only live (Open/PartiallyFilled) orders and never grows unbounded.
    #[inline]
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            OrderStatus::Filled | OrderStatus::Cancelled | OrderStatus::Expired
        )
    }
}

/// Self-trade prevention mode — `flags` bits 3:2 on `placeOrder`, batch items and
/// `placeAlgoOrder` (one decoder, [`StpMode::from_flags`]).
///
/// Only the TAKER's mode is ever read: when a taker meets a resting order of the SAME ADDRESS, the
/// taker's mode decides which side is expired. A resting order's mode is stored only so the views
/// and events can echo it back.
///
/// An ENUM in two bits, not a bitmask: as a mask `00` would also have to mean "expire maker", so
/// `00` and `10` would be two spellings of one mode and a re-encoded echo could differ from the
/// raw byte the caller sent. With the enum every mode has exactly one encoding. `0b11` is reserved
/// and REJECTED — kept for a possible future mode, never to mean "no STP".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize_repr, Deserialize_repr)]
#[repr(u8)]
pub enum StpMode {
    /// Cancel the resting (maker) order, keep matching. The default: `flags = 0` means this.
    #[default]
    ExpireMaker = 0,
    /// Stop matching and expire the taker's remainder; the resting order stays.
    ExpireTaker = 1,
    /// Cancel the resting order AND expire the taker's remainder.
    ExpireBoth = 2,
}

impl StpMode {
    /// The two `flags` bits the mode occupies.
    pub const FLAG_MASK: u8 = 0b1100;

    /// Decode the mode out of a `flags` byte (other bits ignored). `None` only for the reserved
    /// `0b11`.
    #[inline]
    pub fn from_flags(flags: u8) -> Option<Self> {
        match (flags & Self::FLAG_MASK) >> 2 {
            0 => Some(Self::ExpireMaker),
            1 => Some(Self::ExpireTaker),
            2 => Some(Self::ExpireBoth),
            _ => None,
        }
    }

    /// This mode's bits, positioned for a `flags` byte (the inverse of [`Self::from_flags`]).
    #[inline]
    pub fn to_flags(self) -> u8 {
        (self as u8) << 2
    }

    /// Does this mode cancel the resting order of the same address?
    #[inline]
    pub fn expires_maker(self) -> bool {
        matches!(self, Self::ExpireMaker | Self::ExpireBoth)
    }

    /// Does this mode stop the taker and expire its remainder?
    #[inline]
    pub fn expires_taker(self) -> bool {
        matches!(self, Self::ExpireTaker | Self::ExpireBoth)
    }
}

/// Why a taker's unfilled remainder expired — the `reason` of `OrderExpired`.
///
/// `9` is deliberately the same number as [`CancelReason::SelfTradePrevention`], so one decoder
/// reads the STP code off both legs of a prevented self-trade (the maker's `OrderCancelled` and the
/// taker's `OrderExpired`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ExpiryReason {
    /// The time-in-force ran out of book: an IOC or market remainder (liquidity, limit price, the
    /// fill-time band, or the 64-order maker-touch cap stopped the walk), or a fired conditional's
    /// GTC child the touch cap stopped.
    Tif = 0,
    /// Self-trade prevention stopped the walk at the taker's own resting order.
    SelfTradePrevention = 9,
}

/// Why an order left the book — byte 4 of `OrderCancelled`.
///
/// `OrderCancelled` used to be three indexed fields and NO data, which made a user cancel and a
/// protocol kill **byte-identical**. Combined with delete-on-terminal (`getOrder` answers
/// "not found" for both), a market maker had no way to tell "my cancel landed" from "the protocol
/// took my order away", so any protocol-initiated removal forced every MM into polling
/// reconciliation. This code is the attribution.
///
/// Numbering follows [`crate::types::OrderStatus`]/`PerpBatchReason` style — a stable `u8` wire
/// code, never a string. `0` is the user's own cancel so the common case is the zero value; every
/// non-zero code is protocol-initiated, i.e. `reason != 0` is the whole test a consumer needs for
/// "I did not ask for this".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum CancelReason {
    /// The owner asked: `cancelOrder` / `cancelOrderSigned` / `batchCancelOrders`, v44's
    /// `cancelAllOrders` / `cancelAllOrdersSigned` (book and conditional orders alike), and v47's
    /// `modifyOrder` / `modifyOrderSigned` to a total not above what has filled.
    User = 0,
    /// Mid-match cover: the taker's own same-side resting orders are cancelled from the back of
    /// their price-sorted list — farthest from the touch first and, at one price, the last to
    /// arrive there first — until the fills just taken are affordable
    /// (`cancel_same_side_orders_until_wallet_covers` in the engine's `trading/settlement.rs`).
    TakerMarginCover = 1,
    /// A maker fill was rejected as opening-into-insolvency (K9), so the maker order it came from is
    /// dropped (`cancel_maker_in_match`).
    MakerInsolvent = 2,
    /// The owner was liquidated: liquidation cancels every order they hold in that market
    /// (`cancel_all_orders_for_market`).
    Liquidation = 3,
    /// The order was resting OUT OF BAND at the touch and can no longer ever fill, so the mark
    /// update that stranded it expired it (`run_out_of_band_expiry_sweep`). Binance's "order
    /// outside the price-band is cancelled", applied where the band actually moves.
    PriceBandExpiry = 4,
    // ── reduce-only eviction: three causes, three codes ──────────────────────────────────────
    //
    // Binance makes all three look IDENTICAL on the wire (`X=EXPIRED`, `er=4`), leaving a consumer
    // to reconstruct the cause from position and order history. We split them, which is a
    // DELIBERATE SUPERSET rather than parity: the eviction site already knows why it fired, so the
    // codes cost nothing, and the alternative is asking every downstream to replay history to
    // recover something we had in hand.
    //
    // They ride `OrderCancelled.reason` and not a new field on `OrderExpired`, because every other
    // exchange-initiated removal already goes through `OrderCancelled(reason)` — user cancel,
    // liquidation, price-band expiry. Making reduce-only the one exception would split the event
    // vocabulary on a distinction this engine does not otherwise make, and `reason` is already a
    // `uint8`, so none of this is an ABI change.
    /// The owner's position SHRANK (a fill, or ADL) and this order no longer fits inside what is
    /// left. Evicted farthest-from-the-touch first, only as far as needed.
    ReduceOnlyPositionShrank = 5,
    /// The owner's position went FLAT or FLIPPED, so this side is now the OPENING side and the
    /// order could only ever increase exposure. Sufficient on its own — it does not matter whether
    /// `|position|` still covers the quantity.
    ReduceOnlyWouldOpen = 6,
    /// A NORMAL same-side order was placed, or moved by `modifyOrder`, AHEAD of this one (nearer the
    /// touch, so it fills first) and would consume the position before this order could reduce it.
    ReduceOnlyOvertaken = 7,
    /// The owner was picked as an ADL counterparty, and an ADL'd account's open orders are
    /// cancelled (Binance parity). DISTINCT from `Liquidation` on purpose: this owner was not
    /// liquidated — their position was profitable, which is exactly why it was selected — and
    /// reporting `Liquidation` would tell every downstream consumer the opposite of what happened.
    Adl = 8,
    /// Self-trade prevention: a taker of the SAME ADDRESS met this resting order and the taker's
    /// [`StpMode`] expires the maker (`ExpireMaker` / `ExpireBoth`). The whole remaining quantity is
    /// cancelled, not only what the taker would have filled.
    SelfTradePrevention = 9,
    /// A conditional (algo) order triggered, and the ordinary placement it became was REJECTED by
    /// the matcher (an unfillable FOK, a crossing PostOnly, a refused rest). Carried by
    /// `AlgoOrderCancelled`; the trigger is spent.
    TriggerRejected = 10,
    /// The position a POSITION-BOUND conditional order ([`Order::is_position_bound`] — a
    /// `closePosition` order, a trailing stop or an attached TP/SL leg) was placed against has
    /// ENDED: gone flat or flipped. Binance's `GTE_GTC` order "EXPIRED" when its position closes.
    ///
    /// The match that ends the position cancels the order (v47), so `AlgoOrderCancelled` carries
    /// this code with no `AlgoOrderTriggered` before it, also inside another user's transaction.
    /// That pass has a work limit per match. An order it did not reach is dead, whatever position
    /// is open later: a later match that ends a position of its owner cancels it the same way, or
    /// it is spent when its trigger fires — nothing is placed, and this code comes right after
    /// `AlgoOrderTriggered`, like 6 and 10 — or, for a trailing stop still waiting for its
    /// activation price, when that price is reached (again no `AlgoOrderTriggered`).
    /// [`crate::types::PerpPosition::generation`] is what tells one life of a position from the
    /// next.
    ///
    /// DISTINCT from [`Self::ReduceOnlyWouldOpen`] (6) on purpose. 6 says "this side would open
    /// now", which is false for the case the check at the trigger exists for: close a long, open a
    /// new long, and the old closePosition SELL is on the CLOSING side again. It is spent because
    /// the position it was bound to no longer exists, and a consumer reading 6 would look for a
    /// flip that never happened.
    PositionClosed = 11,
    /// A conditional (algo) order triggered, and the ordinary order it became FAILED AFTER IT HAD
    /// STARTED WRITING — an engine fault (a bug or an arithmetic overflow), not a market refusal
    /// (T4). Every write of that placement was rolled back (no `OrderPlaced` / `Trade` of it
    /// survives) and the trigger is spent. Carried by `AlgoOrderCancelled` right after
    /// `AlgoOrderTriggered`, like 6 and 10, and followed by a `SweepItemSkipped` (kind 2) that
    /// carries the engine's reason text.
    ///
    /// DISTINCT from [`Self::TriggerRejected`] (10) on purpose: 10 is a routine refusal by the
    /// matcher (Binance's `REJECTED`), decided before anything was written; 12 is never produced
    /// in normal operation — page an operator.
    TriggerFaulted = 12,
    /// The exchange cleared the market: `cancelMarketOrders` (v44 V5b) — the admin, or the
    /// guardian — cancelled every order of a HALTED market, for an emergency or ahead of a
    /// settlement. Carried by `OrderCancelled` (book orders) and `AlgoOrderCancelled`
    /// (conditional orders of every kind, trailing stops included), with one summary
    /// `MarketOrdersCancelled` per call. Protocol-initiated, so `≠ 0`; DISTINCT from a liquidation
    /// (3) or a band expiry (4), which say something about the owner or the order.
    MarketCancel = 13,
    /// The other leg of the pair filled ([`Order::is_attached_leg`], v47): an entry's take-profit
    /// and stop-loss protect one quantity, one of them closed all of it, and this one has nothing
    /// left to close (one cancels the other). Carried by `AlgoOrderCancelled` alone, and nothing is
    /// left for the user to do.
    ///
    /// DISTINCT from [`Self::PositionClosed`] (11), which says the position ended: 14 appears when
    /// other quantity is still open.
    OcoSiblingFilled = 14,
}

// ── Structs ───────────────────────────────────────────────────────────────

/// Full on-chain order record, stored keyed by `order_id`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Order {
    /// Owner address (20 bytes). `serde_bytes` → msgpack bin (1 byte/byte) instead of an array of
    /// 20 integers (~2 bytes/byte) (P4/#20).
    #[serde(with = "serde_bytes")]
    pub owner: [u8; 20],
    pub market_id: u64,
    pub side: Side,
    /// Price in the market's configured `price_decimals` fixed-point units.
    /// Set to 0 for market orders. `modifyOrder` (v47) moves a resting order to another price,
    /// under the same id.
    pub price: u64,
    /// Total quantity, `filled` included (base-asset units with `base_decimals`). `modifyOrder`
    /// can change it, never to `filled` or less: that ends the order.
    pub quantity: u64,
    /// Quantity filled so far.
    pub filled: u64,
    pub order_type: OrderType,
    pub tif: TimeInForce,
    pub status: OrderStatus,
    /// `reduceOnly` — this order may only ever REDUCE the owner's position in `market_id`, never
    /// open or flip it. Set from `placeOrder`'s `flags` bit 0 and never changed afterwards.
    ///
    /// Enforced at ADMISSION, not at fill time: a reduce-only order is accepted only if the whole
    /// prefix of the owner's same-side book ahead of it (normal orders AND reduce-only orders,
    /// since both consume the position when they fill) plus its own quantity fits inside
    /// `|position|`, and the request is silently TRUNCATED to whatever does fit. An order that
    /// clears that gate can never produce an opening fill, so the fill path needs no clamp — only
    /// the `fill_opening_qty == 0` watchdog.
    #[serde(default, rename = "ro")]
    pub reduce_only: bool,

    // ── Conditional (algo) order fields — APPENDED LAST, positional msgpack ──────────────────
    //
    // A conditional order reuses THIS record rather than getting its own: when it triggers it
    // BECOMES an ordinary order, so the transition is a flag flip instead of a copy, and
    // `getOrder`, the cancel paths and the per-user indexes all keep working unchanged.
    //
    // An untriggered conditional is NOT in the book and NOT in the per-user buy/sell lists — it
    // lives only in the per-market trigger index — so it contributes nothing to `ooIM` and nothing
    // to the reduce-only prefix. Both of those are evaluated at TRIGGER time, by the ordinary
    // placement path it is routed through.
    /// Trigger price in the market's `price_decimals`. **`0` means "not a conditional order"** —
    /// a real trigger price is always >= 1 (`mark > 0` is a market invariant and a 0 trigger could
    /// never fire upward nor fail to fire downward).
    #[serde(default, rename = "tp")]
    pub trigger_price: u64,
    /// `true`: fires when `mark >= trigger_price`. `false`: fires when `mark <= trigger_price`.
    /// Derived once at placement from (`AlgoOrderType`, `side`) — see `AlgoOrderType::trigger_up`
    /// for why one bit suffices for four order types.
    #[serde(default, rename = "tu")]
    pub trigger_up: bool,
    /// `closePosition`: at trigger, quantity is taken as the owner's whole `|position|` AT THAT
    /// MOMENT rather than from `quantity`. Mutually exclusive with an explicit quantity, exactly
    /// as on Binance.
    #[serde(default, rename = "cp")]
    pub close_position: bool,
    /// Self-trade-prevention mode, from `flags` bits 3:2 — APPENDED LAST, positional msgpack.
    ///
    /// Read by the matcher only while this order is the TAKER; stored so `getOrder` can echo it,
    /// and so a conditional order carries it to the ordinary order its trigger produces.
    #[serde(default, rename = "stp")]
    pub stp: StpMode,
    /// The owner's [`crate::types::PerpPosition::generation`] in this market when a
    /// POSITION-BOUND conditional order was placed — APPENDED LAST, positional msgpack.
    ///
    /// Read only when [`Self::is_position_bound`]: a value that differs from the position's current
    /// generation means the position this order was placed against has ended (gone flat or
    /// flipped). The match that ended it cancels the order with [`CancelReason::PositionClosed`];
    /// one it did not reach is spent with that code at its trigger, instead of closing whatever is
    /// open then. 0 is also a legitimate generation, so binding is read off the order's kind, never
    /// off this value.
    ///
    /// On an entry with TP/SL ([`Self::is_entry_with_tpsl`]) it is the position life that
    /// [`AttachedTpsl::opened`] counts, and the one its legs are bound to. 0 on every other order,
    /// where it means nothing.
    #[serde(default, rename = "pg")]
    pub position_generation: u64,
    /// Trailing callback rate in basis points — APPENDED LAST, positional msgpack. **`0` means "not
    /// a trailing stop"**, and it is the one field the engine branches on for that: a
    /// `TRAILING_STOP_MARKET` order has `10..=1000` here (0.1 %–10 % in 0.1 % steps), every other
    /// order 0.
    ///
    /// On a trailing order `trigger_price` holds the effective ACTIVATION price (the one sent, or
    /// the stored mark at placement when 0 was sent — so it is never 0 and the "0 = not a
    /// conditional" sentinel still holds) and `trigger_up` the activation direction. The moving
    /// stop and the best mark since activation are NOT stored here; they are derived from the
    /// per-market trailing structure, which is what keeps a new extreme from rewriting every order.
    #[serde(default, rename = "tb")]
    pub trail_bps: u16,
    /// Take-profit / stop-loss attached to an entry (v47) — APPENDED LAST, positional msgpack, and
    /// written only when it is not the default: an order without TP/SL encodes byte-identically to
    /// the 16-element layout before it, and a 16-element blob decodes to none.
    ///
    /// Two kinds of order carry it, told apart by `trigger_price` — never read it alone:
    /// * an ENTRY ([`Self::is_entry_with_tpsl`]): the triggers its legs will get when it ends, and
    ///   the quantity they will be for;
    /// * a LEG ([`Self::is_attached_leg`]): the same two triggers, `opened` = 0. It marks the
    ///   record as one of a pair; the other leg exists only if both triggers are set, and may
    ///   already have ended.
    ///
    /// ONE nested element, not a field per trigger: only the trailing run of defaults may be
    /// omitted, so a skipped take-profit would shift the stop-loss onto its slot. For the same
    /// reason a field appended after this one may be skipped only together with it.
    #[serde(default, rename = "at", skip_serializing_if = "AttachedTpsl::is_default")]
    pub attached: AttachedTpsl,
}

// Every copy of an order pays for its size, and the match walk makes one per maker it touches.
const _: () = assert!(core::mem::size_of::<Order>() <= 104);

impl Order {
    /// Is this conditional order BOUND TO THE POSITION it was placed against? Such an order can be
    /// placed only on the closing side of an open position, and it ends with that position
    /// (Binance's `GTE_GTC`): the match that takes the position flat or flips it cancels the order,
    /// see [`CancelReason::PositionClosed`]. A `closePosition` order, a trailing stop — waiting,
    /// activated, or re-armed as a fixed stop, which keeps `trail_bps` — and an attached TP/SL leg;
    /// the one place to extend when another kind binds. A fixed-quantity conditional, reduce-only
    /// or not, belongs to no position and outlives it.
    #[inline]
    pub fn is_position_bound(&self) -> bool {
        self.close_position || self.is_trailing() || self.is_attached_leg()
    }

    /// Is this a conditional order the engine created from an entry's TP/SL?
    #[inline]
    pub fn is_attached_leg(&self) -> bool {
        self.trigger_price != 0 && self.attached.is_set()
    }

    /// Is this an ordinary order whose TP/SL become conditional orders when it ends?
    #[inline]
    pub fn is_entry_with_tpsl(&self) -> bool {
        self.trigger_price == 0 && self.attached.is_set()
    }

    /// Is this a `TRAILING_STOP_MARKET` order? Read off [`Self::trail_bps`], the single marker.
    #[inline]
    pub fn is_trailing(&self) -> bool {
        self.trail_bps != 0
    }
}

/// The take-profit and stop-loss an entry order carries, and what they will protect (v47). See
/// [`Order::attached`] for the two kinds of order that hold one.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct AttachedTpsl {
    /// Take-profit trigger, in the market's `price_decimals`. 0 = no take-profit (a real trigger
    /// price is always ≥ 1, as for [`Order::trigger_price`]).
    pub tp: u64,
    /// Stop-loss trigger. 0 = no stop-loss.
    pub sl: u64,
    /// The quantity this entry has opened in the position life [`Order::position_generation`]
    /// names, whether or not it is still open. Less than `filled` when a fill closed an opposite
    /// position first, when an earlier life it opened into has ended, or when it filled in part
    /// before it carried TP/SL (`modifyOrder`): only fills from then on are counted.
    pub opened: u64,
}

/// [`AttachedTpsl::legs`] / [`OrderEntry::attached_legs`]: a take-profit.
pub const ATTACHED_LEG_TP: u8 = 1 << 0;
/// [`AttachedTpsl::legs`] / [`OrderEntry::attached_legs`]: a stop-loss.
pub const ATTACHED_LEG_SL: u8 = 1 << 1;

impl AttachedTpsl {
    /// Is there a take-profit, a stop-loss or both?
    #[inline]
    pub fn is_set(&self) -> bool {
        self.tp != 0 || self.sl != 0
    }

    /// Which legs there are, as [`ATTACHED_LEG_TP`] | [`ATTACHED_LEG_SL`]; its `count_ones` is how
    /// many conditional orders they make.
    #[inline]
    pub fn legs(&self) -> u8 {
        let tp = if self.tp != 0 { ATTACHED_LEG_TP } else { 0 };
        let sl = if self.sl != 0 { ATTACHED_LEG_SL } else { 0 };
        tp | sl
    }

    /// `skip_serializing_if` predicate of [`Order::attached`]. The WHOLE struct, not
    /// [`Self::is_set`]: a skipped element decodes to the default, so only the default is skipped.
    #[inline]
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// What became of an entry's TP/SL when the entry ended, or lost them — `OrderTpslResolved.outcome`,
/// a stable `u8` wire code (v47).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum TpslOutcome {
    /// The legs were created, for the quantity the entry opened and that is still open.
    Armed = 0,
    /// Nothing of the entry had filled.
    NotFilled = 1,
    /// It filled, but these TP/SL have nothing to protect: the fills only closed an opposite
    /// position, the position they opened has ended since, or they came before the entry carried any
    /// TP/SL (`modifyOrder`; [`AttachedTpsl::opened`]). In the last case that position may be open.
    NothingOpen = 2,
    /// The entry was removed by something that removes the account's conditional orders in the
    /// market as well (the cancel-all of a user, a liquidation or ADL, `cancelMarketOrders`),
    /// whatever had filled. An entry of an account in liquidation that a taker meets in the book is
    /// cancelled with the same `CancelReason::Liquidation` but resolves as 0, 1 or 2.
    Cleared = 3,
    /// Its owner took them off the entry with `modifyOrder`: the one outcome that does not say the
    /// entry has ended.
    Removed = 4,
}

/// The bit of byte 0 that tells the two legs of one entry apart: clear = take-profit.
const ATTACHED_LEG_ID_BIT: u8 = 0x80;

/// The ids of the `(take-profit, stop-loss)` legs of the entry `entry_id`, whether or not it has
/// both:
///
/// ```text
/// h  = keccak256( entry_id(32) ‖ 0x01 )
/// tp = h with the top bit of byte 0 cleared,   sl = h with it set
/// ```
///
/// A pure function of the entry's id, so a client knows them at once and no owner's nonce moves
/// when legs are created inside another user's call. No other id hashes 33 bytes, which keeps them
/// apart from every order's. The bit is in byte 0 because some storage keys hold only the first 28
/// bytes of an id.
pub fn attached_leg_ids(entry_id: &[u8; 32]) -> ([u8; 32], [u8; 32]) {
    let mut preimage = [0u8; 33];
    preimage[..32].copy_from_slice(entry_id);
    preimage[32] = 0x01;
    let mut tp = keccak256(preimage).0;
    tp[0] &= !ATTACHED_LEG_ID_BIT;
    (tp, attached_leg_sibling(&tp))
}

/// The id of the other leg of the pair `leg_id` belongs to: the stop-loss's for a take-profit and
/// the reverse. Meaningful only for an attached leg, and the pair may have only this one (see
/// [`Order::attached`]).
#[inline]
pub fn attached_leg_sibling(leg_id: &[u8; 32]) -> [u8; 32] {
    let mut id = *leg_id;
    id[0] ^= ATTACHED_LEG_ID_BIT;
    id
}

/// Lightweight per-user per-market order entry used for margin-reserve calculation.
///
/// Mirrors `balance::order_entry::OrderEntry` from the offchain engine.
/// Buy entries are sorted by price DESC; sell entries by price ASC; entries at one price in arrival
/// order (FIFO — `rest_in_book` inserts after them; an order `modifyOrder` moves arrives again).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct OrderEntry {
    /// 32-byte order ID. `serde_bytes` → msgpack bin instead of a 32-integer array (P4/#20).
    #[serde(with = "serde_bytes")]
    pub order_id: [u8; 32],
    /// The order's LIMIT price, in the market's `price_decimals` units.
    ///
    /// **Everything execution touches keys on this field**: matching, price priority, the sorted
    /// insert position (buys DESC / sells ASC), the book's price levels, the fill price, the maker
    /// fee, and `find_entry_by_price_id`'s binary search. See [`Self::assuming_price`] for the one
    /// thing that does not.
    pub price: u64,
    /// Remaining (unfilled) amount tracked for margin purposes.
    pub amount: u64,
    /// The owner's maker fee rate (ppm, signed) snapshotted when the order started resting. A fill
    /// is charged — or rebated — at THIS rate, not the owner's current one, for as long as the
    /// order rests.
    #[serde(default, rename = "MFP")]
    pub maker_fee_ppm: i64,
    /// The order's **Assuming Price**, FROZEN at the instant it came to rest — the price this entry's
    /// contribution to its side's margin aggregate (`Bid`/`Ask`) is valued at for as long as it
    /// rests. ONE rule covers both sides:
    ///
    /// ```text
    /// BUY   assuming_price = limit price                                  (no markup, measured)
    /// SELL  assuming_price = max(T, limit),  T = max(⌈last × 1.0015⌉, mark)   AT PLACEMENT TIME
    /// contribution         = calc_value(assuming_price, amount)
    /// ```
    ///
    /// The PRICE is frozen, not the contribution: a partial fill shrinks `amount`, so the term has
    /// to scale with what is left.
    ///
    /// # ⚠️ NEVER use this for matching, price priority, sorting, price levels or the fill price
    ///
    /// It is a MARGIN BASIS and nothing else. A sell resting below `T` carries an `assuming_price`
    /// ABOVE its own limit; keying the book on it would refuse fills the limit price accepts, put
    /// the entry at the wrong sorted position, and charge the wrong fee. Every one of those reads
    /// [`Self::price`], with no exception.
    ///
    /// # Why frozen, and not recomputed at read
    ///
    /// MEASURED. `misc/binance-flip-and-admission.md` §3.13 (R12): 3 trials × 30 frames, the
    /// reported `askNotional` of a resting sell never moved while `Last` walked 32.80 USD, with
    /// 9 consecutive frames below the `P_s / 1.0015` kink where a recomputed-at-read value has to
    /// plateau. `H_live` was refused by 1939 quanta — a shape-level refutation, not a slope-level
    /// one. The doc's instruction is explicit: 「我们自己的账必须存下单时的值,不能每次重算。」
    ///
    /// ⚠️ Scope. What is frozen is each RESTING ORDER's contribution. `ooIM` as a whole is NOT
    /// frozen: it still contains `N = |position| × mark`, recomputed at every read
    /// (`crate::math::open_order_margin`), independently measured by R10's 15 dense snapshots. The
    /// stronger-sounding claim「挂单的托管是个常数」holds only at `N = 0`, which is the branch R12
    /// measured — do not extrapolate it.
    #[serde(default, rename = "ap")]
    pub assuming_price: u64,
    /// Mirror of [`Order::reduce_only`], carried on the ENTRY as well as the order.
    ///
    /// Not redundant: the admission predicate and all three eviction triggers walk this per-(user,
    /// market, side) list and need to tell reduce-only entries from normal ones. Reading the flag
    /// off the list costs nothing; reaching for it would otherwise mean a `load_order` per entry on
    /// a path that runs on every placement.
    #[serde(default, rename = "ro")]
    pub reduce_only: bool,
    /// Mirror of [`Order::stp`], carried on the entry for the same reason as `reduce_only`:
    /// `getOpenOrders` echoes each order's flags off this list, and without it that view would need
    /// a `load_order` per entry. Never read by matching (a resting order's mode is not consulted).
    #[serde(default, rename = "stp")]
    pub stp: StpMode,
    /// Mirror of [`AttachedTpsl::legs`] of the order's TP/SL ([`ATTACHED_LEG_TP`] |
    /// [`ATTACHED_LEG_SL`], v47): the conditional orders this entry may still become. Carried on
    /// the entry because the open-order caps count them on every placement, and cancel-all deletes
    /// orders it never loads.
    ///
    /// APPENDED LAST and written only when it is not 0, like [`Order::attached`].
    #[serde(default, rename = "al", skip_serializing_if = "is_zero")]
    pub attached_legs: u8,
}

// The lists hold up to 200 of these and are cloned whole when a maker joins a match.
const _: () = assert!(core::mem::size_of::<OrderEntry>() <= 72);

/// `skip_serializing_if` predicate of [`OrderEntry::attached_legs`].
#[inline]
fn is_zero(v: &u8) -> bool {
    *v == 0
}

impl OrderEntry {
    /// This entry's contribution to its side's margin aggregate: `calc_value(assuming_price,
    /// amount)`. **The single definition of a resting order's margin term**, for both sides — the
    /// aggregate is exactly `Σ` of this over the side's list, and every maintenance site adds or
    /// subtracts this same per-order-floored value, so the maintained total stays byte-identical to
    /// a fresh fold.
    #[inline]
    pub fn margin_notional(
        &self,
        base_decimals: u32,
        price_decimals: u32,
    ) -> Result<u64, crate::error::PerpError> {
        crate::math::calc_value(
            self.assuming_price,
            self.amount,
            base_decimals,
            price_decimals,
        )
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────

#[cfg(test)]
mod order_kind_tests {
    use super::*;

    const ALL_TIFS: [TimeInForce; 4] = [
        TimeInForce::Gtc,
        TimeInForce::Ioc,
        TimeInForce::Fok,
        TimeInForce::PostOnly,
    ];

    /// The full 2 × 4 wire matrix, pinned. This is the legality table; anything that widens or
    /// narrows it changes this test.
    #[test]
    fn from_parts_pins_the_whole_legal_matrix() {
        // Every TIF is a product on a LIMIT order, and each maps to itself.
        for tif in ALL_TIFS {
            assert_eq!(
                OrderKind::from_parts(OrderType::Limit, tif),
                Some(OrderKind::Limit(tif)),
                "Limit + {tif:?} must be legal and preserve its TIF"
            );
        }
        // A MARKET order accepts only the unset placeholder (Gtc = discriminant 0) and the explicit
        // Ioc, and both collapse to the SAME value — no TIF survives into the model.
        assert_eq!(
            OrderKind::from_parts(OrderType::Market, TimeInForce::Gtc),
            Some(OrderKind::Market)
        );
        assert_eq!(
            OrderKind::from_parts(OrderType::Market, TimeInForce::Ioc),
            Some(OrderKind::Market)
        );
        // The two substantive rejects: neither product exists on any exchange.
        assert_eq!(
            OrderKind::from_parts(OrderType::Market, TimeInForce::Fok),
            None,
            "Market + FOK is not a product"
        );
        assert_eq!(
            OrderKind::from_parts(OrderType::Market, TimeInForce::PostOnly),
            None,
            "Market + PostOnly is not a product"
        );
    }

    /// **Anti-re-widening guard.** The `OrderKind::Market =>` arm below is a UNIT-variant pattern
    /// and the match has no `_` arm, so this test stops COMPILING if anyone gives `Market` a
    /// payload (`Market(TimeInForce)`) or adds a variant. That is the enforcement this whole change
    /// exists for: "a market order has a time-in-force" must be a compile error, not a runtime
    /// check someone can forget to call.
    #[test]
    fn market_carries_no_tif_and_the_type_forbids_one() {
        let mut kinds = vec![OrderKind::Market];
        kinds.extend(ALL_TIFS.map(OrderKind::Limit));
        for kind in kinds {
            match kind {
                OrderKind::Market => {
                    // Reported as IOC, because that is what a market order is.
                    assert_eq!(kind.order_type(), OrderType::Market);
                    assert_eq!(kind.tif(), TimeInForce::Ioc);
                    assert!(!kind.is_limit());
                    assert!(!kind.is_fok(), "a market order can never be all-or-nothing");
                    assert!(!kind.rests_remainder(), "a market order never rests");
                }
                OrderKind::Limit(tif) => {
                    assert_eq!(kind.order_type(), OrderType::Limit);
                    assert_eq!(kind.tif(), tif);
                    assert!(kind.is_limit());
                    assert_eq!(kind.is_fok(), tif == TimeInForce::Fok);
                    assert_eq!(kind.rests_remainder(), tif == TimeInForce::Gtc);
                }
            }
        }
    }

    /// `rests_remainder` is the derivation that replaced `match_order`'s `rest_remainder` bool:
    /// exactly ONE kind rests.
    #[test]
    fn exactly_one_kind_rests_its_remainder() {
        let resting: Vec<OrderKind> = core::iter::once(OrderKind::Market)
            .chain(ALL_TIFS.map(OrderKind::Limit))
            .filter(|k| k.rests_remainder())
            .collect();
        assert_eq!(resting, vec![OrderKind::Limit(TimeInForce::Gtc)]);
    }
}

#[cfg(test)]
mod stp_mode_tests {
    use super::*;

    const ALL_MODES: [StpMode; 3] =
        [StpMode::ExpireMaker, StpMode::ExpireTaker, StpMode::ExpireBoth];

    /// The wire table, pinned: bits 3:2 are an ENUM, `0b11` is the one reserved value, and every
    /// other bit of the byte is ignored by this decoder (the callers reject unknown bits first).
    #[test]
    fn the_flag_encoding_is_pinned() {
        assert_eq!(StpMode::FLAG_MASK, 0b1100);
        assert_eq!(StpMode::from_flags(0b0000), Some(StpMode::ExpireMaker));
        assert_eq!(StpMode::from_flags(0b0100), Some(StpMode::ExpireTaker));
        assert_eq!(StpMode::from_flags(0b1000), Some(StpMode::ExpireBoth));
        assert_eq!(StpMode::from_flags(0b1100), None, "0b11 is reserved, never 'no STP'");
        assert_eq!(StpMode::default(), StpMode::ExpireMaker, "flags = 0 means EXPIRE_MAKER");
        for other in [0x01u8, 0x02, 0x10, 0xf0, 0xf3] {
            assert_eq!(StpMode::from_flags(other), Some(StpMode::ExpireMaker), "0x{other:02x}");
            assert_eq!(StpMode::from_flags(other | 0b1000), Some(StpMode::ExpireBoth));
            assert_eq!(StpMode::from_flags(other | 0b1100), None);
        }
    }

    /// One encoding per mode: decode ∘ encode is the identity and encode touches only bits 3:2.
    /// This is what lets an echo of the stored mode equal the byte the caller sent.
    #[test]
    fn every_mode_round_trips_through_its_bits() {
        for m in ALL_MODES {
            assert_eq!(m.to_flags() & !StpMode::FLAG_MASK, 0);
            assert_eq!(StpMode::from_flags(m.to_flags()), Some(m));
            assert_eq!(StpMode::from_flags(m.to_flags() | 0x01), Some(m), "reduce-only bit is independent");
        }
    }

    #[test]
    fn which_side_each_mode_expires() {
        let table: Vec<(bool, bool)> =
            ALL_MODES.iter().map(|m| (m.expires_maker(), m.expires_taker())).collect();
        assert_eq!(table, vec![(true, false), (false, true), (true, true)]);
    }

    /// STP applies to GTC, IOC and market takers only.
    #[test]
    fn stp_applies_to_gtc_ioc_and_market_only() {
        assert!(OrderKind::Market.stp_applies());
        for (tif, applies) in [
            (TimeInForce::Gtc, true),
            (TimeInForce::Ioc, true),
            (TimeInForce::Fok, false),
            (TimeInForce::PostOnly, false),
        ] {
            assert_eq!(OrderKind::Limit(tif).stp_applies(), applies, "{tif:?}");
        }
    }

    /// The new reason codes, pinned as wire values, and the deliberate 9 = 9 between the two legs.
    #[test]
    fn reason_codes_are_pinned() {
        assert_eq!(CancelReason::SelfTradePrevention as u8, 9);
        assert_eq!(CancelReason::TriggerRejected as u8, 10);
        assert_eq!(CancelReason::PositionClosed as u8, 11);
        assert_eq!(CancelReason::TriggerFaulted as u8, 12);
        assert_eq!(CancelReason::MarketCancel as u8, 13);
        assert_eq!(CancelReason::OcoSiblingFilled as u8, 14);
        assert_eq!(ExpiryReason::Tif as u8, 0);
        assert_eq!(ExpiryReason::SelfTradePrevention as u8, 9);
        assert_eq!(
            ExpiryReason::SelfTradePrevention as u8,
            CancelReason::SelfTradePrevention as u8,
            "one decoder reads STP off both legs"
        );
        assert_eq!(TpslOutcome::Armed as u8, 0);
        assert_eq!(TpslOutcome::NotFilled as u8, 1);
        assert_eq!(TpslOutcome::NothingOpen as u8, 2);
        assert_eq!(TpslOutcome::Cleared as u8, 3);
        assert_eq!(TpslOutcome::Removed as u8, 4);
    }

    /// The stored mode survives the positional codec on both records, as ONE byte (a `repr(u8)`
    /// value, not a string or a map).
    #[test]
    fn the_mode_round_trips_through_the_codec() {
        assert_eq!(crate::codec::encode(&StpMode::ExpireBoth).unwrap(), vec![0x02]);
        let order = Order {
            owner: [7u8; 20],
            market_id: 1,
            side: Side::Sell,
            price: 100,
            quantity: 5,
            filled: 0,
            order_type: OrderType::Limit,
            tif: TimeInForce::Gtc,
            status: OrderStatus::Open,
            reduce_only: true,
            trigger_price: 0,
            trigger_up: false,
            close_position: false,
            stp: StpMode::ExpireBoth,
            position_generation: 3,
            trail_bps: 0,
            attached: AttachedTpsl::default(),
        };
        let back: Order = crate::codec::decode(&crate::codec::encode(&order).unwrap()).unwrap();
        assert_eq!(back, order);
        let entry = OrderEntry {
            order_id: [9u8; 32],
            price: 100,
            amount: 5,
            maker_fee_ppm: 200,
            assuming_price: 101,
            reduce_only: false,
            stp: StpMode::ExpireTaker,
            attached_legs: 0,
        };
        let back: OrderEntry =
            crate::codec::decode(&crate::codec::encode(&entry).unwrap()).unwrap();
        assert_eq!(back, entry);
        // Appended LAST and one byte wide: the default mode is the trailing positional element,
        // a single `0x00`.
        let default_mode = OrderEntry { stp: StpMode::ExpireMaker, ..entry };
        let enc = crate::codec::encode(&default_mode).unwrap();
        assert_eq!(*enc.last().unwrap(), 0x00, "the mode is the trailing positional element");
    }
}

#[cfg(test)]
mod attached_tpsl_tests {
    use super::*;
    use crate::codec::{decode, encode};
    use primitives::hex;

    /// An order with every older field set, some to a value that takes more than one byte.
    fn order(trigger_price: u64, attached: AttachedTpsl) -> Order {
        Order {
            owner: [7u8; 20],
            market_id: 3,
            side: Side::Sell,
            price: 6_543_210,
            quantity: 150_000_000,
            filled: 50_000_000,
            order_type: OrderType::Limit,
            tif: TimeInForce::PostOnly,
            status: OrderStatus::PartiallyFilled,
            reduce_only: false,
            trigger_price,
            trigger_up: trigger_price != 0,
            close_position: false,
            stp: StpMode::ExpireBoth,
            position_generation: 300,
            trail_bps: 0,
            attached,
        }
    }

    fn entry(attached_legs: u8) -> OrderEntry {
        OrderEntry {
            order_id: [9u8; 32],
            price: 6_543_210,
            amount: 100_000_000,
            maker_fee_ppm: -200,
            assuming_price: 6_550_000,
            reduce_only: true,
            stp: StpMode::ExpireTaker,
            attached_legs,
        }
    }

    const TPSL: AttachedTpsl = AttachedTpsl { tp: 7_000_000, sl: 300, opened: 5 };

    /// The encodings of `order(0, none)`, `order(7_000_000, none)` and `entry(0)` printed by the
    /// v46 code (umi 14696b82), before either field existed: 16 and 7 positional elements.
    const ORDER_V46: &str = "dc0010c4140707070707070707070707070707070707070707\
                             0301ce0063d76ace08f0d180ce02faf080000301c200c2c202cd012c00";
    const CONDITIONAL_V46: &str = "dc0010c4140707070707070707070707070707070707070707\
                                   0301ce0063d76ace08f0d180ce02faf080000301c2ce006acfc0c3c2\
                                   02cd012c00";
    const ENTRY_V46: &str = "97c4200909090909090909090909090909090909090909090909090909090909\
                             090909ce0063d76ace05f5e100d1ff38ce0063f1f0c301";

    /// Without TP/SL nothing is written: both records keep their v46 bytes, and those bytes decode
    /// to none.
    #[test]
    fn a_record_without_tpsl_keeps_the_v46_bytes() {
        let none = AttachedTpsl::default();
        for (trigger, pinned) in [(0, ORDER_V46), (7_000_000, CONDITIONAL_V46)] {
            let bytes = encode(&order(trigger, none)).unwrap();
            assert_eq!(hex::encode(&bytes), pinned);
            assert_eq!(decode::<Order>(&bytes).unwrap(), order(trigger, none));
        }
        let bytes = encode(&entry(0)).unwrap();
        assert_eq!(hex::encode(&bytes), ENTRY_V46);
        assert_eq!(decode::<OrderEntry>(&bytes).unwrap(), entry(0));
    }

    /// With TP/SL an order gains ONE element, LAST: `[tp, sl, opened]`, a 0 written as a 0, so a
    /// stop-loss alone stays in its own place. Everything that is not the default is written.
    #[test]
    fn an_order_with_tpsl_appends_one_nested_element() {
        let max = AttachedTpsl { tp: u64::MAX, sl: u64::MAX, opened: u64::MAX };
        for (attached, element) in [
            (TPSL, "93ce006acfc0cd012c05"),
            (AttachedTpsl { sl: 0, opened: 0, ..TPSL }, "93ce006acfc00000"),
            (AttachedTpsl { tp: 0, opened: 0, ..TPSL }, "9300cd012c00"),
            (max, "93cfffffffffffffffffcfffffffffffffffffcfffffffffffffffff"),
            // No order holds this; the bytes must still give back what was stored.
            (AttachedTpsl { tp: 0, sl: 0, opened: 5 }, "93000005"),
        ] {
            for (trigger, v46) in [(0, ORDER_V46), (7_000_000, CONDITIONAL_V46)] {
                let bytes = encode(&order(trigger, attached)).unwrap();
                let want = format!("dc0011{}{element}", &v46["dc0010".len()..]);
                assert_eq!(hex::encode(&bytes), want, "{attached:?}");
                assert_eq!(decode::<Order>(&bytes).unwrap(), order(trigger, attached));
            }
        }
    }

    /// An entry with TP/SL gains one byte, LAST: the legs mask.
    #[test]
    fn an_order_entry_with_tpsl_appends_its_legs() {
        for legs in 1..=(ATTACHED_LEG_TP | ATTACHED_LEG_SL) {
            let bytes = encode(&entry(legs)).unwrap();
            assert_eq!(hex::encode(&bytes), format!("98{}{legs:02x}", &ENTRY_V46[2..]));
            assert_eq!(decode::<OrderEntry>(&bytes).unwrap(), entry(legs));
        }
        // An owner's list holds both forms side by side.
        let list = vec![entry(0), entry(ATTACHED_LEG_SL), entry(0)];
        assert_eq!(decode::<Vec<OrderEntry>>(&encode(&list).unwrap()).unwrap(), list);
    }

    /// Which legs there are, and which of the two kinds of record carries them. `opened` alone sets
    /// nothing, and an attached leg is bound to its position.
    #[test]
    fn the_legs_and_the_kind_of_record() {
        let none = AttachedTpsl { tp: 0, sl: 0, opened: 5 };
        let tp = AttachedTpsl { sl: 0, ..TPSL };
        let sl = AttachedTpsl { tp: 0, ..TPSL };
        assert_eq!([none, tp, sl, TPSL].map(|a| a.legs()), [0b00, 0b01, 0b10, 0b11]);
        assert_eq!([none, tp, sl, TPSL].map(|a| a.is_set()), [false, true, true, true]);
        for a in [none, tp, sl, TPSL] {
            let (placed, armed) = (order(0, a), order(1, a));
            assert_eq!(placed.is_entry_with_tpsl(), a.is_set());
            assert_eq!(armed.is_attached_leg(), a.is_set());
            assert_eq!(armed.is_position_bound(), a.is_set());
            assert!(!placed.is_attached_leg() && !placed.is_position_bound());
            assert!(!armed.is_entry_with_tpsl());
        }
        let plain = order(1, AttachedTpsl::default());
        assert!(!plain.is_position_bound());
        assert!(Order { close_position: true, ..plain.clone() }.is_position_bound());
        assert!(Order { trail_bps: 100, ..plain }.is_position_bound());
    }

    /// The leg ids, against `cast keccak <entry id ‖ 01>`: one digest with the top bit set, one
    /// with it clear. Clients derive the same ids.
    #[test]
    fn the_leg_ids_are_pinned() {
        for (entry_id, tp, sl) in [
            (
                [0x5a; 32],
                "61fb8616e5dc4fecb18d916399167f4830355da1e28395160e25668c0720028c",
                "e1fb8616e5dc4fecb18d916399167f4830355da1e28395160e25668c0720028c",
            ),
            (
                [0x11; 32],
                "5e5fbb0202ce2fe377f6cbe704e21d3767fc8838a4b270e59b9093b355c852a9",
                "de5fbb0202ce2fe377f6cbe704e21d3767fc8838a4b270e59b9093b355c852a9",
            ),
        ] {
            let (tp_id, sl_id) = attached_leg_ids(&entry_id);
            assert_eq!((hex::encode(tp_id).as_str(), hex::encode(sl_id).as_str()), (tp, sl));
            assert_eq!(attached_leg_sibling(&tp_id), sl_id);
            assert_eq!(attached_leg_sibling(&sl_id), tp_id);
        }
    }
}
