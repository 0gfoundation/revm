//! Conditional (algo) orders — stop-loss / take-profit.
//!
//! # Why this is its own selector family and not flags on `placeOrder`
//!
//! Binance moved the whole conditional family OFF `/fapi/v1/order` onto the Algo Order API:
//! `STOP`, `TAKE_PROFIT`, `STOP_MARKET` and `TRAILING_STOP_MARKET` all answer `-4120` on the old
//! endpoint ("Please use the Algo Order API endpoints instead"), measured four-for-four on a live
//! account. The precompile analogue of "a different endpoint" is a different SELECTOR.
//!
//! # The shape of a conditional order's life
//!
//! ```text
//! placeAlgoOrder  ->  lives ONLY in the per-market trigger index
//!                     not in the book, no price level, no queue position,
//!                     no open-order requirement, no margin  (Binance: "no margin
//!                     check when placing conditional orders")
//!        |
//!     trigger fires on the MARK
//!        v
//!                 ->  becomes an ORDINARY order and is routed through the ordinary
//!                     placement path, where reduce-only admission, the fill-time price
//!                     band and the fee schedule all apply exactly as they always do
//! ```
//!
//! Triggering itself is NOT in this module — it belongs to the price-driven sweep next to the band
//! GC and the liquidation sweep, and lands separately.
//!
//! # Phase scope
//!
//! Only reduce-only / closePosition conditionals are accepted. Binance performs no margin check
//! before trigger, which leaves "triggered but cannot afford to open" as a case its own
//! documentation does not describe; a reduce-only conditional has a zero open-order requirement
//! before AND after trigger, so the case cannot arise here at all.
//!
//! # closePosition (Binance parity)
//!
//! * `reduceOnly` and `closePosition` are EXCLUSIVE (Binance: reduceOnly "cannot be sent with
//!   closePosition=true"); a closePosition order is reduce-only by construction.
//! * It is BOUND TO THE POSITION open when it is placed — Binance's `GTE_GTC`. Placement needs an
//!   open position with the order on its closing side, and records that position's
//!   `PerpPosition::generation`. The match that closes or flips the position cancels the order at
//!   once (`AlgoOrderCancelled(PositionClosed = 11)`, no `AlgoOrderTriggered`; v47,
//!   [`cancel_dead_conditionals`]), whoever's call it is. That pass has a work limit per match. An
//!   order it did not reach is DEAD: it closes nothing any more, even if a new position is opened
//!   the same way, but it still lists in `getOpenAlgoOrders` and still counts toward the caps until
//!   its owner cancels it, a later match that ends a position of its owner here reaches it, or its
//!   trigger fires (`AlgoOrderTriggered`, then 11, nothing placed).
//! * There is NO one-per-direction limit (Binance's `-4130` is unconfirmed outside `GTE_GTC`, and
//!   the 32-per-market cap already bounds the list).
//! * A fire closes at most `maxQuantity` (Q3): a closePosition places `min(|position|,
//!   maxQuantity)`, and a larger position closes in TRANCHES — a tranche that filled in full with
//!   position left is re-armed under the same id like a Q1 touch-capped fire, and
//!   `drainDeferredWork` (or the next oracle tick on which the trigger still holds) fires the next
//!   one; a tranche the book or band cannot fill in full ends the order. A fixed quantity is held
//!   to `maxQuantity` at placement, but `updateMarket` may lower it afterwards: a MARKET or IOC
//!   child then closes in tranches the same way, and a FOK or resting child is voided
//!   (`TriggerRejected`). See `fire`.
//! * There is NO one-shot "close position now" selector, and none is needed: a reduce-only MARKET
//!   `placeOrder` with `|position| ≤ quantity ≤ maxQuantity` is admitted and truncated to
//!   `|position|` (an immediate order is bounded by the position alone,
//!   `reduce_only::closing_capacity`), which is Binance's own recipe; a position above
//!   `maxQuantity` takes one such order per `maxQuantity`, since a larger quantity is refused
//!   outright. Pinned by
//!   `trading::tests::reduce_only_e2e::a_market_reduce_only_order_is_still_truncated_to_the_position`.
//!
//! # Trailing stops
//!
//! `TRAILING_STOP_MARKET` (`orderType = 4`) shares this selector, the record, both caps, the owner's
//! list, every cancel path and `fire()` — but not the trigger index. Its trigger MOVES with the best
//! mark since activation, so it lives in the per-market structure in
//! [`crate::trading::algo::trailing`], which
//! documents the semantics, the invariants and the per-tick work bound. `triggerPrice` is the
//! activation price (0 = activate now, at the stored mark), `price` the callback rate in basis
//! points (10..=1000, step 10). Reduce-only is REQUIRED and closePosition REFUSED (Binance offers
//! it only on the `_MARKET` stop pair). It is position-bound like a closePosition order: placement
//! needs an open position on its closing side, and the match that ends that position cancels it
//! with `PositionClosed`, whether it waits, trails or was re-armed. One that match did not reach is
//! spent with the same reason when it would activate or when it fires.
//!
//! # Every conditional order is refused if it would fire NOW
//!
//! Binance `-2021` "Order would immediately trigger": at placement, the sweep's own predicate
//! (`trigger_fires`, inclusive) is evaluated on the STORED mark, and a trigger it is already
//! satisfied by is refused (`placeAlgoOrder: order would immediately trigger`). Before the first
//! oracle tick that mark is the market's `initialMarkPrice`; a zero mark — unreachable through
//! the ABI — has no reference and skips the check, as the price band does. The refusal is
//! TRANSIENT (the next tick may lift it); on the signed path it comes after the signature is
//! burned, as every refusal there does (TS-3b).
//!
//! # Nothing above `maxPrice` (Q4)
//!
//! Every oracle update holds the mark within `[tickSize, maxPrice]` (`risk::index_price`), and a
//! fired limit child above `maxPrice` is refused (`validate_place_order`). So `validate` refuses a
//! `triggerPrice` (a trailing stop's activation price included) above `maxPrice` for every type —
//! upward it could never fire, downward it would fire on any mark — and a limit pair's `price`
//! above it, whose fire could only be voided (reason 10). Both read only the message and the
//! market config, like the tick / step / `maxQuantity` checks beside them. The market config is
//! stored state (`updateMarket` moves `maxPrice`), so on the signed path they come after the burn,
//! like every refusal there (TS-3b).
//!
//! The one window where the stored mark IS above `maxPrice`: an `updateMarket` that lowers
//! `maxPrice` under it leaves it there until the next `updateIndexPrice` (`drainDeferredWork` runs
//! the trigger sweep on that stored mark meanwhile). The refusal is still right in it: a trigger
//! above `maxPrice` is then either already satisfied by the stored mark (`-2021` anyway) or certain
//! to fire / never fire from the next update on, exactly as outside it. An order placed before the
//! lowering is not re-checked.

use crate::host::PerpHost;
use crate::interface::IPerpDex::{
    self, cancelAlgoOrderCall, cancelAlgoOrderSignedCall, getAlgoOrderCall, getOpenAlgoOrdersCall,
    placeAlgoOrderCall, placeAlgoOrderSignedCall,
};
use crate::sweep_skip::{self, SkipKind};
use crate::types::{
    AlgoOrderType, CancelReason, Order, OrderKind, OrderStatus, OrderType, Side, StpMode,
    TimeInForce, WorkingType, ALGO_TYPE_CONDITIONAL,
};
use crate::{errors::perp_err, storage, PerpError, PERP_DEX_ADDRESS};
use alloy_primitives::IntoLogData;
use alloy_sol_types::SolCall;
use core::ops::Deref;
use primitives::{Address, Bytes, FixedBytes, Log};

/// Trailing stops (`TRAILING_STOP_MARKET`): the grouped-lazy per-market structure and its sweeps.
pub mod trailing;

/// Open orders one user may hold in one market: resting book orders on BOTH sides plus untriggered
/// conditional orders. Binance USDⓈ-M's `MAX_NUM_ORDERS` filter is 200 too (`-2025` "Reach max open
/// order limit.").
///
/// # Why it exists
///
/// Every per-user walk over a market's orders is bounded by it: the reduce-only prefix and eviction
/// passes (the number of evictions itself by the tighter `reduce_only::MAX_REDUCE_ONLY_ORDERS_PER_MARKET`), the cover-cancel loop in taker settlement, and liquidation's / ADL's
/// `cancel_all_orders_for_market`, which runs inside an already-capped sweep. It also bounds how
/// many of a user's OWN orders a single taker can meet on the opposite side of the book, and so
/// how many self-trade prevention can cancel, since STP has no per-order cancel limit: at most 200
/// for one `EXPIRE_MAKER` taker, and 199 for a fired conditional, which left its own count before
/// it was placed. The trigger leg of one oracle tick places at most
/// `MAX_TRIGGER_ACTIONS_PER_UPDATE` = 30 of them (a fire that places nothing walks no book), so
/// STP adds at most 30 × 199 = 5_970 cancels to `updateIndexPrice` (the gas note there, in
/// `call.rs`, says why that is not priced).
///
/// # Where it is enforced
///
/// At placement only, and only for an order that can REST (GTC, PostOnly) or for a conditional
/// order; nothing already open is ever cancelled by it. The count is taken BEFORE the match, so at
/// the cap a GTC that would have filled completely is refused too — the same "filter at submission"
/// shape as Binance. IOC / FOK / market orders and liquidation closes are never refused by it, so a
/// user at the cap can always close. A triggered conditional order is not re-checked: it left the
/// conditional list before it was placed, so it converts one counted order into another and cannot
/// raise the count.
///
/// A TP/SL leg an open entry may still become counts from the moment the entry is accepted (v47,
/// `storage::reserved_tpsl_legs`), so an entry that carries TP/SL is checked whatever its kind.
///
/// `MAX_ALGO_ORDERS_PER_MARKET` is a sub-cap INSIDE this one, not on top of it.
pub const MAX_OPEN_ORDERS_PER_MARKET: usize = 200;

/// Untriggered conditional orders one user may hold in one market.
///
/// Not cosmetic: liquidation and ADL both call `cancel_all_orders_for_market`, which must clear
/// conditional orders too (they are not in the book, so walking the book would miss them), and
/// that runs INSIDE an already-capped sweep. An uncapped per-user list would put unbounded work
/// on the liquidation path — the same shape as every other cap in this engine.
///
/// Binance's limit is 200 per ACCOUNT across all symbols; this is per (user, market), which is
/// the unit the cancel-all walk actually pays for.
///
/// Counts the TP/SL legs reserved by open entries (v47), so at most 16 open entries of an account
/// may carry both triggers in one market.
pub const MAX_ALGO_ORDERS_PER_MARKET: usize = 32;

const FLAG_REDUCE_ONLY: u8 = 1 << 0;
const FLAG_CLOSE_POSITION: u8 = 1 << 1;
/// Bits 3:2 are the self-trade-prevention mode, decoded by the SAME `StpMode::from_flags` as
/// `placeOrder`'s — the mode set here is the one the triggered order matches with.
const KNOWN_FLAGS: u8 = FLAG_REDUCE_ONLY | FLAG_CLOSE_POSITION | StpMode::FLAG_MASK;

/// Everything `placeAlgoOrder` and its signed twin agree on before anything is written.
struct ValidatedAlgo {
    side: Side,
    kind: AlgoOrderType,
    trigger_price: u64,
    trigger_up: bool,
    price: u64,
    quantity: u64,
    tif: TimeInForce,
    reduce_only: bool,
    close_position: bool,
    /// Inherited by the ordinary order the trigger produces.
    stp: StpMode,
    /// `TRAILING_STOP_MARKET`'s callback rate in bps; 0 for every other type. For a trailing order
    /// `trigger_price` is the activation price as SENT — 0 means "activate now at the stored mark".
    trail_bps: u16,
}

#[allow(clippy::too_many_arguments)]
fn validate(
    algo_type: u8,
    side: u8,
    order_type: u8,
    trigger_price: u64,
    price: u64,
    quantity: u64,
    tif: u8,
    working_type: u8,
    flags: u8,
    market: &crate::types::Market,
) -> Result<ValidatedAlgo, PerpError> {
    if algo_type != ALGO_TYPE_CONDITIONAL {
        return Err(perp_err("placeAlgoOrder: algoType must be CONDITIONAL"));
    }
    // ⚠️ Rejected rather than substituted. Binance's DEFAULT working type is CONTRACT_PRICE, so a
    // client ported from there which omits the field is relying on last-trade semantics; quietly
    // triggering it off the mark instead would be the worst of both worlds.
    if working_type != WorkingType::MarkPrice as u8 {
        return Err(perp_err(
            "placeAlgoOrder: workingType must be MARK_PRICE (CONTRACT_PRICE is not supported)",
        ));
    }
    let side = Side::from_u8(side).ok_or_else(|| perp_err("placeAlgoOrder: invalid side"))?;
    let kind = AlgoOrderType::from_u8(order_type)
        .ok_or_else(|| perp_err("placeAlgoOrder: invalid orderType"))?;
    let trailing = kind == AlgoOrderType::TrailingStopMarket;
    // A trailing stop's `triggerPrice` is its ACTIVATION price, and 0 is meaningful there:
    // "activate now, at the stored mark" (Binance's default activatePrice = the latest price).
    if trigger_price == 0 && !trailing {
        return Err(perp_err("placeAlgoOrder: triggerPrice must be non-zero"));
    }
    if trigger_price % market.tick_size != 0 {
        return Err(perp_err("placeAlgoOrder: triggerPrice must be a multiple of tickSize"));
    }
    // Every oracle update clamps the mark to `maxPrice` (`risk::index_price`), so a trigger (or a
    // trailing stop's activation price) above it can never be reached upward, and one that fires
    // downward is reached by every mark — `-2021` in `place_core`, after a signed path's burn.
    // (Between an `updateMarket` that lowers `maxPrice` under the stored mark and the next update,
    // such a trigger is either already `-2021` or exactly that from the update on — see the module
    // doc.) Refused HERE instead: it reads only the message and the market config, like the tick
    // check above (on the signed path after the burn, like every refusal there — TS-3b). Covers
    // every type; 0 (activate now) passes.
    if trigger_price > market.max_price {
        return Err(perp_err("placeAlgoOrder: triggerPrice exceeds maxPrice"));
    }
    if flags & !KNOWN_FLAGS != 0 {
        return Err(perp_err("placeAlgoOrder: unknown flag bits"));
    }
    let stp = StpMode::from_flags(flags)
        .ok_or_else(|| perp_err("placeAlgoOrder: invalid self-trade prevention mode"))?;
    let reduce_only = flags & FLAG_REDUCE_ONLY != 0;
    let close_position = flags & FLAG_CLOSE_POSITION != 0;

    // Binance: `reduceOnly` "cannot be sent with closePosition=true". The pair is not a stronger
    // order, only an ambiguous one: a closePosition order is reduce-only by construction (it
    // closes `|position|` at trigger — in `maxQuantity` tranches above that, Q3 — and the trigger
    // places it reduce-only), so accepting both bits would give one order two spellings and the
    // record a flag that says nothing.
    if reduce_only && close_position {
        return Err(perp_err(
            "placeAlgoOrder: reduceOnly cannot be sent with closePosition",
        ));
    }

    // TRAILING_STOP_MARKET: reduceOnly REQUIRED, closePosition REFUSED — Binance offers
    // closePosition only on STOP_MARKET / TAKE_PROFIT_MARKET. Relaxing either later is a change
    // here alone: `fire` already sizes a closePosition order from the position.
    if trailing {
        if close_position {
            return Err(perp_err(
                "placeAlgoOrder: closePosition is not supported for TRAILING_STOP_MARKET",
            ));
        }
        if !reduce_only {
            return Err(perp_err("placeAlgoOrder: TRAILING_STOP_MARKET requires reduceOnly"));
        }
    }

    // Phase scope — see the module docs for why this restriction removes a whole failure class
    // rather than merely deferring it.
    if !reduce_only && !close_position {
        return Err(perp_err(
            "placeAlgoOrder: this build accepts only reduceOnly or closePosition conditionals",
        ));
    }

    let is_market = kind.is_market();
    if close_position {
        if !is_market {
            return Err(perp_err(
                "placeAlgoOrder: closePosition requires STOP_MARKET or TAKE_PROFIT_MARKET",
            ));
        }
        if quantity != 0 {
            return Err(perp_err("placeAlgoOrder: closePosition and quantity are exclusive"));
        }
    } else if quantity == 0 {
        return Err(perp_err("placeAlgoOrder: quantity must be non-zero"));
    }

    if trailing {
        // `price` carries the CALLBACK RATE in basis points (Binance's `callbackRate` × 100):
        // 0.1 %–10 % in 0.1 % steps, the grid that bounds the bucket directory at 100 entries.
        if !crate::trading::algo::trailing::valid_callback(price) {
            return Err(perp_err(
                "placeAlgoOrder: callbackRate (price) must be 10..=1000 bps in steps of 10",
            ));
        }
        if tif != 0 {
            return Err(perp_err("placeAlgoOrder: tif is unused for a *_MARKET type, send 0"));
        }
    } else if is_market {
        if price != 0 {
            return Err(perp_err("placeAlgoOrder: price must be 0 for a *_MARKET type"));
        }
        if tif != 0 {
            return Err(perp_err("placeAlgoOrder: tif is unused for a *_MARKET type, send 0"));
        }
    } else {
        if price == 0 {
            return Err(perp_err("placeAlgoOrder: price is required for a limit type"));
        }
        // The child's own bound (`validate_place_order`: `placeOrder: price exceeds maximum`),
        // applied at placement: above it the fire is refused and the conditional voided with
        // reason 10, so accepting it would only hold a slot until then.
        if price > market.max_price {
            return Err(perp_err("placeAlgoOrder: price exceeds maxPrice"));
        }
        if price % market.tick_size != 0 {
            return Err(perp_err("placeAlgoOrder: price must be a multiple of tickSize"));
        }
    }
    let tif = TimeInForce::from_u8(tif).ok_or_else(|| perp_err("placeAlgoOrder: invalid tif"))?;

    if quantity != 0 {
        if quantity % market.step_size != 0 {
            return Err(perp_err("placeAlgoOrder: quantity must be a multiple of stepSize"));
        }
        if quantity > market.max_quantity {
            return Err(perp_err("placeAlgoOrder: quantity exceeds maxQuantity"));
        }
        // ⚠️ No minQuantity check: a reduce-only order is exempt from the minimum, measured on
        // Binance (R16) — a single step against a 5-unit floor was accepted. The whole point is to
        // be able to close a dust remainder.
        //
        // ⚠️ No minimum-NOTIONAL check either (v44 V4), for the same reason: every conditional this
        // build accepts is reduce-only or closePosition (the phase scope above), and its fired
        // child is placed reduce-only, which `validate_place_order` exempts. If that scope is ever
        // lifted, a non-reduce-only conditional needs its own minimum check HERE, at placement;
        // its fired child would then be re-checked automatically by `validate_place_order` and,
        // when too small at the mark of the fire, voided as `TriggerRejected` (reason 10).
    }

    // The "would immediately trigger" refusal and the activate-now mark check read the STORED
    // MARK, so they are not here: see `place_core`.
    let trigger_up = kind.trigger_up(side);

    Ok(ValidatedAlgo {
        side,
        kind,
        trigger_price,
        trigger_up,
        price,
        quantity,
        tif,
        reduce_only,
        close_position,
        stp,
        trail_bps: if trailing { price as u16 } else { 0 },
    })
}

/// `placeAlgoOrder`'s refusal for an account in liquidation (owner decision Q11) — Binance's
/// `-2023`. Unreachable while `validate` admits only reducing conditionals; see `place_core`.
const ALGO_IN_LIQUIDATION_REJECT: &str =
    "placeAlgoOrder: -2023 User in liquidation mode now. Only reduceOnly and closePosition \
     conditionals are accepted";

/// Shared tail: write the record, index it, emit. `algo_id` is already derived and, on the signed
/// path, its signature already burned.
#[allow(clippy::too_many_arguments)]
fn place_core<H: PerpHost>(
    context: &mut H,
    account: Address,
    market_id: u64,
    market: &crate::types::Market,
    algo_id: [u8; 32],
    v: ValidatedAlgo,
    client_algo_id: FixedBytes<16>,
    flags: u8,
) -> Result<Bytes, PerpError> {
    // ── -2023: an account in liquidation places only reducing orders (owner decision Q11) ────────
    //
    // The shared rule (`trading::refuse_unless_reducing_in_liquidation`; either liquidation flag,
    // the T4 quarantine included). Every conditional this build accepts IS reducing — `validate`
    // admits only reduceOnly or closePosition, and a trailing stop must be reduceOnly — so it
    // passes all of them today, at no cost; it is here so that relaxing `validate` cannot open a
    // back door past the freeze. For the same reason a quarantined ISOLATED position needs no
    // check here: every conditional on it is reducing, and the order it fires is placed
    // reduce-only. Transient, so after the signed path's burn, like the `-2021` check below.
    crate::trading::refuse_unless_reducing_in_liquidation(
        context,
        account,
        v.reduce_only || v.close_position,
        ALGO_IN_LIQUIDATION_REJECT,
    )?;

    // ── Would it fire on the stored mark right now? Then refuse it (Binance `-2021`) ─────────────
    //
    // Evaluated with THE SWEEP'S OWN PREDICATE (`trigger_fires`) on the mark the next sweep would
    // see first, so "would immediately trigger" means exactly "the next oracle tick fires it if the
    // mark does not move" — including equality, where the sweep fires. Accepting it instead would
    // not execute it now (triggers run only inside the oracle sweep), it would execute it at
    // whatever the NEXT mark is: a stop the caller may have meant as a limit-style "only below
    // here" is filled at a price nobody chose. Binance answers "Order would immediately trigger".
    //
    // ⚠️ HERE and not in `validate`, because it is TRANSIENT: the mark moves every tick, so the
    // same request can be refused now and accepted one tick later. A transient refusal must burn
    // a signed submission (`trading::run_place_order_signed`): otherwise a refused signature stays
    // live for the rest of its recv window, and an observer can land it once the mark moves back —
    // at a moment the owner believed it had failed. The signed path burns before `validate` and
    // this function alike (TS-3b), so it does. Same for the activate-now check below. Still
    // pre-write on both paths.
    //
    // `mark_price == 0` skips the check: there is no reference to compare against, the same
    // convention as the price band (`math::price_band` — "mark == 0: no band"). It is unreachable
    // through the ABI — `addMarket` refuses `initialMarkPrice == 0` and the oracle path floors every
    // mark component at 1 — so before the first oracle tick the reference is simply the market's
    // `initialMarkPrice`, and only a hand-built fixture can carry 0.
    //
    // For a trailing stop the same predicate reads the ACTIVATION price in the activation
    // direction (`AlgoOrderType::trigger_up`): a SELL whose activation price the mark already
    // reaches is refused, which is Binance's `-2021` for an activatePrice on the wrong side. Send 0
    // to activate now instead.
    let trailing = v.trail_bps != 0;
    if v.trigger_price != 0
        && market.mark_price != 0
        && trigger_fires(v.trigger_up, v.trigger_price, market.mark_price)
    {
        return Err(perp_err("placeAlgoOrder: order would immediately trigger"));
    }
    // Activating now needs a mark to seed the peak with. Unreachable through the ABI, as above.
    if trailing && v.trigger_price == 0 && market.mark_price == 0 {
        return Err(perp_err(
            "placeAlgoOrder: no mark price to activate a trailing stop at",
        ));
    }

    // The TP/SL legs the account's open entries may still become hold their places in both caps
    // (`storage::reserved_tpsl_legs`, v47).
    let mut live = storage::load_user_algo_orders(context, account, market_id)?;
    let conditionals = live.len() + storage::reserved_tpsl_legs(context, account, market_id)?;
    if conditionals >= MAX_ALGO_ORDERS_PER_MARKET {
        return Err(perp_err(
            "placeAlgoOrder: too many open conditional orders in this market",
        ));
    }
    // The combined cap: an untriggered conditional is an open order too.
    if storage::book_order_count(context, account, market_id)? + conditionals
        >= MAX_OPEN_ORDERS_PER_MARKET
    {
        return Err(perp_err("placeAlgoOrder: max open orders reached"));
    }
    // The reduce-only cap: a conditional whose child would REST (a limit pair with GTC / PostOnly
    // tif) takes its reduce-only slot NOW, so that firing it later can never be refused or push the
    // owner past the cap — the child inherits the slot. A market-type or IOC / FOK child never
    // rests and takes none. See `reduce_only::MAX_REDUCE_ONLY_ORDERS_PER_MARKET`.
    if !v.kind.is_market() && OrderKind::Limit(v.tif).has_resting_queue_position() {
        crate::trading::reduce_only::ensure_reduce_only_room(
            context,
            account,
            market_id,
            crate::trading::reduce_only::ALGO_REDUCE_ONLY_CAP_REJECT,
        )?;
    }
    // An untriggered conditional makes its market one the account is active in — a member of the
    // per-user market index, which the cross liquidation's cancel-all walks (cross P3 review) — so
    // entering a market it is not in yet is admitted under the same `MAX_USER_MARKETS` cap as a
    // book order. Pre-write, like every refusal above.
    storage::ensure_user_market_admission(context, account, market_id, "placeAlgoOrder")?;

    // A trailing stop with activation price 0 activates NOW, at the stored mark and its seq
    // (`IndexPriceState::mark_ts`, the mark's window — 0 before the first oracle tick; on a market
    // resumed from a halt, before its first push, it trails the index's timestamp). Its record
    // carries that mark as the effective activation price, so `trigger_price` is never 0 for a
    // conditional.
    let activate_at = if trailing && v.trigger_price == 0 {
        Some(storage::load_index_price_state(context, market_id)?.mark_ts())
    } else {
        None
    };
    let trigger_price = if activate_at.is_some() {
        market.mark_price
    } else {
        v.trigger_price
    };

    let mut order = Order {
        owner: account.0 .0,
        market_id,
        side: v.side,
        // A trailing stop's `price` slot carried its callback rate, which lives in `trail_bps`;
        // what it becomes at trigger is a market order, whose record price is 0.
        price: if trailing { 0 } else { v.price },
        quantity: v.quantity,
        filled: 0,
        // The ORDINARY type the trigger will produce — a conditional order is not a third kind of
        // order, it is one of these two with a condition in front of it.
        order_type: if v.kind.is_market() {
            OrderType::Market
        } else {
            OrderType::Limit
        },
        tif: v.tif,
        status: OrderStatus::Open,
        reduce_only: v.reduce_only,
        trigger_price,
        trigger_up: v.trigger_up,
        close_position: v.close_position,
        stp: v.stp,
        // Set below, for a position-bound order only.
        position_generation: 0,
        trail_bps: v.trail_bps,
        attached: Default::default(),
    };

    // ── Position binding (Binance `GTE_GTC`) ─────────────────────────────────────────────────────
    //
    // A position-bound order (`Order::is_position_bound` — a closePosition one or a trailing
    // stop) belongs to the position that is open NOW: it is refused unless one is open and the
    // order is on its closing side, and it records which life of the position that is. The match
    // that ends that life cancels it (`cancel_dead_conditionals`). It may miss some (its budget),
    // so `fire` compares the recorded life against the position's current `generation` as well: if
    // the position went flat or flipped in between — even if a new one has since been opened the
    // same way — the order is spent with `PositionClosed` instead of closing a position it was
    // never placed against. A trailing stop is compared once more, when it activates
    // (`trailing::run_activation_sweep`).
    //
    // Still pre-write: the position is only read.
    if order.is_position_bound() {
        let pos = storage::load_position_ref(context, account, market_id)?;
        if crate::trading::reduce_only::closing_side(&pos) != Some(v.side) {
            return Err(perp_err(if trailing {
                "placeAlgoOrder: TRAILING_STOP_MARKET requires an open position on the closing side"
            } else {
                "placeAlgoOrder: closePosition requires an open position on the closing side"
            }));
        }
        order.position_generation = pos.generation;
    }

    storage::save_order(context, &algo_id, &order)?;
    if !trailing {
        storage::algo_index_insert(context, market_id, v.trigger_up, v.trigger_price, algo_id)?;
    }
    live.push(algo_id);
    storage::save_user_algo_orders(context, account, market_id, &live)?;

    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::AlgoOrderPlaced {
            user: account,
            marketId: market_id,
            algoId: FixedBytes(algo_id),
            side: v.side as u8,
            orderType: v.kind as u8,
            // The EFFECTIVE activation price for a trailing stop sent with 0 (the stored mark it
            // activated at), so the event and `getAlgoOrder` agree.
            triggerPrice: trigger_price,
            price: v.price,
            quantity: v.quantity,
            tif: v.tif as u8,
            clientAlgoId: client_algo_id,
            flags,
        }
        .to_log_data(),
    });
    // After `AlgoOrderPlaced`, so an immediate activation's `AlgoOrderActivated` follows it.
    if trailing {
        crate::trading::algo::trailing::place(
            context,
            market_id,
            market,
            &algo_id,
            &order,
            activate_at,
        )?;
    }
    Ok(Bytes::from(FixedBytes::<32>(algo_id).to_vec()))
}

/// Remove an untriggered conditional order from its trigger index (the fixed one, or the trailing
/// structure) and from the owner's list, and delete it. Idempotent in the index, so cancel /
/// cancel-all / the sweep may all reach the same id.
pub(crate) fn remove_algo_order<H: PerpHost>(
    context: &mut H,
    account: Address,
    market_id: u64,
    algo_id: &[u8; 32],
    order: &Order,
    reason: CancelReason,
) -> Result<(), PerpError> {
    unlink_algo_orders(context, market_id, &[(*algo_id, order)])?;
    retire_algo_order(context, account, market_id, algo_id, reason)
}

/// Takes untriggered conditionals out of the index each one waits in, the fixed one or the trailing
/// structure, with ONE edit of each for all of them ([`storage::algo_index_remove_many`],
/// [`trailing::remove_many`]): both hold the prices of every user, and one call can end many orders.
///
/// A trailing order lives in the trailing structure — unless a Q1-capped fire RE-ARMED it, which
/// moves it into the fixed index as a plain stop at the price that fired (see `rearm`), with
/// `trail_bps` kept. So both removals: each passes over an order it does not hold, and a
/// still-linked pending one is not in the fixed index at its activation price.
pub(crate) fn unlink_algo_orders<H: PerpHost, O: Deref<Target = Order>>(
    context: &mut H,
    market_id: u64,
    orders: &[([u8; 32], O)],
) -> Result<(), PerpError> {
    trailing::remove_many(context, market_id, orders)?;
    let slots: Vec<_> = orders
        .iter()
        .map(|(id, o)| storage::AlgoIndexSlot {
            trigger_up: o.trigger_up,
            trigger_price: o.trigger_price,
            order_id: *id,
        })
        .collect();
    storage::algo_index_remove_many(context, market_id, &slots)
}

/// The tail every removal of an untriggered conditional shares, once it is out of its trigger
/// index: off the owner's list, record deleted, `AlgoOrderCancelled(reason)`.
pub(crate) fn retire_algo_order<H: PerpHost>(
    context: &mut H,
    account: Address,
    market_id: u64,
    algo_id: &[u8; 32],
    reason: CancelReason,
) -> Result<(), PerpError> {
    let mut live = storage::load_user_algo_orders(context, account, market_id)?;
    live.retain(|id| id != algo_id);
    storage::save_user_algo_orders(context, account, market_id, &live)?;
    end_algo_order(context, account, market_id, algo_id, reason)
}

/// The last step of every conditional order that ends without becoming an ordinary one: its record
/// deleted, `AlgoOrderCancelled(reason)`. The caller takes it out of its trigger index and off the
/// owner's list in the same call, before this or after.
pub(crate) fn end_algo_order<H: PerpHost>(
    context: &mut H,
    owner: Address,
    market_id: u64,
    algo_id: &[u8; 32],
    reason: CancelReason,
) -> Result<(), PerpError> {
    storage::delete_order(context, algo_id)?;
    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::AlgoOrderCancelled {
            user: owner,
            marketId: market_id,
            algoId: FixedBytes(*algo_id),
            reason: reason as u8,
        }
        .to_log_data(),
    });
    Ok(())
}

// ── The position ends ─────────────────────────────────────────────────────────────────────────

/// Conditional orders one match may EXAMINE to cancel the ones bound to the positions it ended
/// ([`cancel_dead_conditionals`]). Only the record says whether an order is bound, and to which
/// life, so the bound is on records read: 64 makers (128 in a liquidation) with 32 conditionals
/// each would otherwise cost thousands of reads in one taker's call. Four full lists.
pub(crate) const MAX_DEAD_CONDITIONAL_SCANS_PER_MATCH: usize = 128;

// The taker's list, the first one charged, always fits.
const _: () = assert!(MAX_ALGO_ORDERS_PER_MARKET <= MAX_DEAD_CONDITIONAL_SCANS_PER_MATCH);

/// Cancels (`PositionClosed`, 11) the conditional orders that outlived their position: for each of
/// `users`, whose position life in `market_id` this match ended, EVERY position-bound one
/// ([`Order::is_position_bound`]: closePosition, a trailing stop in any state, an attached TP/SL
/// leg) bound to another life than the saved one — so what an earlier match had no budget for goes
/// too. A fixed-quantity conditional belongs to no position and stays.
///
/// `users`: the taker first (its list always fits), then the makers in registry order. Each is
/// charged the length of its conditional list, and the pass STOPS at the first one that does not
/// fit. What it misses stays listed and dead: the generation check spends it if its trigger fires,
/// or, for a waiting trailing stop, if its activation price is reached.
///
/// Called by the match flush, before the entries the match ended are resolved, so the TP/SL legs of
/// the new life do not exist yet. Both trigger indexes are edited once for all of them. Also reached
/// from inside the sweeps, whose fires are matches: a sweep must not go on with a copy it took
/// before a fire of an index level's ids, a queue head or the trailing meta.
pub(crate) fn cancel_dead_conditionals<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    users: &[Address],
) -> Result<(), PerpError> {
    let mut scans_left = MAX_DEAD_CONDITIONAL_SCANS_PER_MATCH;
    // Of all the users, in the order cancelled.
    let mut dead = Vec::new();
    for &user in users {
        let live = storage::load_user_algo_orders(context, user, market_id)?;
        let Some(left) = scans_left.checked_sub(live.len()) else {
            break;
        };
        scans_left = left;
        if live.is_empty() {
            continue;
        }
        let generation = storage::load_position_ref(context, user, market_id)?.generation;
        let mut kept = Vec::with_capacity(live.len());
        let first = dead.len();
        for id in live {
            match storage::load_order_ref(context, &id)? {
                Some(o) if o.is_position_bound() && o.position_generation != generation => {
                    dead.push((id, o))
                }
                _ => kept.push(id),
            }
        }
        if dead.len() == first {
            continue;
        }
        storage::save_user_algo_orders(context, user, market_id, &kept)?;
        for (id, _) in &dead[first..] {
            end_algo_order(context, user, market_id, id, CancelReason::PositionClosed)?;
        }
    }
    unlink_algo_orders(context, market_id, &dead)
}

// ── Entry points ──────────────────────────────────────────────────────────────────────────────

/// `placeAlgoOrder(...)`
pub fn run_place_algo_order<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let a = placeAlgoOrderCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("placeAlgoOrder: invalid calldata"))?;
    let market = storage::load_market_ref(context, a.marketId)?
        .ok_or_else(|| perp_err("placeAlgoOrder: unknown market"))?;
    // The emergency stop (spec §4) refuses a conditional on a HALTED market only. A REDUCE-ONLY
    // one admits it as it is: `validate` accepts only reduceOnly or closePosition conditionals,
    // and `fire` places every one reduce-only — which is what the ordinary placement gate there
    // (`refuse_by_trading_status`) lets through.
    if storage::effective_trading_status(context, &market)?.is_halted() {
        return Err(perp_err("placeAlgoOrder: market halted"));
    }
    let v = validate(
        a.algoType,
        a.side,
        a.orderType,
        a.triggerPrice,
        a.price,
        a.quantity,
        a.tif,
        a.workingType,
        a.flags,
        &market,
    )?;
    let (algo_id, bumped) = crate::trading::peek_order_id(context, caller)?;
    let out =
        place_core(context, caller, a.marketId, &market, algo_id, v, a.clientAlgoId, a.flags)?;
    // The nonce bump is persisted only once the placement has succeeded, exactly as on
    // `placeOrder`. It used to be written BEFORE `place_core`, so `place_core`'s two capacity
    // rejects fired after a perp write — then a commit-only leak (the nonce advanced under a
    // reverted call), now a validate-then-apply violation the undo backstop would roll back — that
    // only went unnoticed because the tests drove this handler below the call shell.
    crate::trading::commit_order_nonce(context, caller, bumped)?;
    Ok(out)
}

/// `cancelAlgoOrder(bytes32 algoId, uint64 marketId)`
pub fn run_cancel_algo_order<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let a = cancelAlgoOrderCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("cancelAlgoOrder: invalid calldata"))?;
    cancel_core(context, caller, a.algoId.0, a.marketId)?;
    Ok(Bytes::new())
}

fn cancel_core<H: PerpHost>(
    context: &mut H,
    account: Address,
    algo_id: [u8; 32],
    market_id: u64,
) -> Result<(), PerpError> {
    let order = storage::load_order(context, &algo_id)?
        .ok_or_else(|| perp_err("cancelAlgoOrder: not found"))?;
    if Address::from(order.owner) != account {
        return Err(perp_err("cancelAlgoOrder: not the owner"));
    }
    if order.trigger_price == 0 {
        return Err(perp_err(
            "cancelAlgoOrder: not a conditional order (already triggered — use cancelOrder)",
        ));
    }
    if order.market_id != market_id {
        return Err(perp_err("cancelAlgoOrder: marketId mismatch"));
    }
    remove_algo_order(context, account, market_id, &algo_id, &order, CancelReason::User)
}

/// `getAlgoOrder(bytes32 algoId)`
pub fn run_get_algo_order<H: PerpHost>(
    input_bytes: &[u8],
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let a = getAlgoOrderCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("getAlgoOrder: invalid calldata"))?;
    let o = storage::load_order(context, &a.algoId.0)?
        .ok_or_else(|| perp_err("getAlgoOrder: not found"))?;
    if o.trigger_price == 0 {
        return Err(perp_err("getAlgoOrder: not a conditional order"));
    }
    // Branch on the trailing marker FIRST: by `(order_type, trigger_up)` alone a trailing SELL
    // (market, activates upward) would read as a TAKE_PROFIT_MARKET.
    let trail = if o.is_trailing() {
        let tick = storage::load_market_ref(context, o.market_id)?
            .map(|m| m.tick_size)
            .unwrap_or(0);
        crate::trading::algo::trailing::view(context, o.market_id, &a.algoId.0, &o, tick)?
    } else {
        crate::trading::algo::trailing::TrailView::default()
    };
    let kind = if o.is_trailing() {
        AlgoOrderType::TrailingStopMarket
    } else if o.order_type == OrderType::Market {
        if o.trigger_up == matches!(o.side, Side::Buy) {
            AlgoOrderType::StopMarket
        } else {
            AlgoOrderType::TakeProfitMarket
        }
    } else if o.trigger_up == matches!(o.side, Side::Buy) {
        AlgoOrderType::Stop
    } else {
        AlgoOrderType::TakeProfit
    };
    Ok(Bytes::from(getAlgoOrderCall::abi_encode_returns(
        &crate::interface::IPerpDex::getAlgoOrderReturn {
            owner: Address::from(o.owner),
            marketId: o.market_id,
            side: o.side as u8,
            orderType: kind as u8,
            triggerPrice: o.trigger_price,
            // As placed: a trailing stop's `price` slot is its callback rate.
            price: if o.is_trailing() { o.trail_bps as u64 } else { o.price },
            quantity: o.quantity,
            tif: o.tif as u8,
            status: o.status as u8,
            reduceOnly: o.reduce_only,
            closePosition: o.close_position,
            selfTradePreventionMode: o.stp as u8,
            callbackRateBps: o.trail_bps,
            activated: trail.activated,
            peakPrice: trail.peak,
            currentStop: trail.stop,
        },
    )))
}

/// `getOpenAlgoOrders(address user, uint64 marketId)`
pub fn run_get_open_algo_orders<H: PerpHost>(
    input_bytes: &[u8],
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let a = getOpenAlgoOrdersCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("getOpenAlgoOrders: invalid calldata"))?;
    let ids = storage::load_user_algo_orders(context, a.user, a.marketId)?;
    let out: Vec<FixedBytes<32>> = ids.into_iter().map(FixedBytes).collect();
    Ok(Bytes::from(getOpenAlgoOrdersCall::abi_encode_returns(&out)))
}

// ── Signed (API-key) variants ─────────────────────────────────────────────────────────────────
//
// The path real traders use: sign locally with a registered ed25519 key, let anyone relay and pay
// the gas. Binance's analogue is `X-MBX-APIKEY` + an HMAC over the query string; `keyId` names the
// key slot and the signature covers a fixed-layout canonical message including the CHAIN ID, so a
// signature minted for one chain cannot be replayed onto another.
//
// Validation order is the same on all signed entrypoints and is not arbitrary:
//   load_api_key -> check_recv_window -> check_api_key_expiry -> verify_ed25519 -> burn -> core

/// `placeAlgoOrderSigned(...)`
pub fn run_place_algo_order_signed<H: PerpHost>(
    input_bytes: &[u8],
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let a = placeAlgoOrderSignedCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("placeAlgoOrderSigned: invalid calldata"))?;

    // Canonical fixed-layout message. ⚠️ No byte total is quoted: the array literal IS the length
    // and the closing `debug_assert_eq!` enforces it. A number in a comment here went stale three
    // times on the sibling entrypoints before it was removed.
    //   "perpdex_v1_algo" || chainId(8) || account(20) || algoType(1) || marketId(8) || side(1)
    //   || orderType(1) || triggerPrice(8) || price(8) || quantity(8) || tif(1) || workingType(1)
    //   || clientAlgoId(16) || flags(1) || timestamp(8) || recvWindow(8) || keyId(1)
    let mut msg = [0u8; 114];
    let mut c = crate::account::signing::write_signed_header(
        &mut msg,
        b"perpdex_v1_algo",
        context.chain_id(),
    );
    c = crate::account::signing::put(&mut msg, c, a.account.as_slice());
    c = crate::account::signing::put(&mut msg, c, &[a.algoType]);
    c = crate::account::signing::put(&mut msg, c, &a.marketId.to_be_bytes());
    c = crate::account::signing::put(&mut msg, c, &[a.side, a.orderType]);
    c = crate::account::signing::put(&mut msg, c, &a.triggerPrice.to_be_bytes());
    c = crate::account::signing::put(&mut msg, c, &a.price.to_be_bytes());
    c = crate::account::signing::put(&mut msg, c, &a.quantity.to_be_bytes());
    c = crate::account::signing::put(&mut msg, c, &[a.tif, a.workingType]);
    c = crate::account::signing::put(&mut msg, c, &a.clientAlgoId.0);
    c = crate::account::signing::put(&mut msg, c, &[a.flags]);
    c = crate::account::signing::put(&mut msg, c, &a.timestamp.to_be_bytes());
    c = crate::account::signing::put(&mut msg, c, &a.recvWindow.to_be_bytes());
    c = crate::account::signing::put(&mut msg, c, &[a.keyId]);
    debug_assert_eq!(c, msg.len(), "placeAlgoOrderSigned message layout");

    // The signed preamble (`authenticate_and_burn`): key → recvWindow → expiry → verify →
    // duplicate probe, then the signature is burned UNCONDITIONALLY, right after the duplicate
    // check and BEFORE anything else is checked — the rule every signed entrypoint follows: a
    // one-shot authorization is consumed by SUBMISSION, not by success, the way an Ethereum nonce
    // is spent by a failed transaction. Burning only on success leaves a REJECTED signature
    // replayable for the rest of its recv window, which is reachable whenever the rejection was
    // transient.
    //
    // TS-3b: the market, its trading status and `validate` used to run BEFORE the burn, as
    // refusals "permanent for this message" that could cost no write. None of them is: each reads
    // the STORED state — `setMarketStatus` / `setGlobalStatus` resume a halted market,
    // `updateMarket` moves the tick, step, `maxQuantity` and `maxPrice` `validate` checks against,
    // and `addMarket` lists an unknown one. A signature refused on a halted market stayed live,
    // and once the market was resumed anyone could relay the byte-identical calldata and PLACE
    // the order its owner had seen refused.
    //
    // algoId = keccak256(signature); the SAME hash keys the seen-signature replay set, exactly as
    // on `placeOrderSigned`.
    let (api_key, algo_id) = crate::account::signing::authenticate_and_burn_hashed(
        context,
        "placeAlgoOrderSigned",
        a.account,
        a.keyId,
        a.timestamp,
        a.recvWindow,
        &msg,
        &a.signature,
    )?;

    // Everything after this point either succeeds or is a reject after the (sticky) burn: the
    // shell rolls the rest back, the burn survives, and a resubmission is `duplicate signature`.
    // v46 D (spec Q57): the key's market scope first, before the market load.
    crate::account::signing::refuse_unless_key_permits_market(
        &api_key,
        a.marketId,
        "placeAlgoOrderSigned",
    )?;
    let market = storage::load_market_ref(context, a.marketId)?
        .ok_or_else(|| perp_err("placeAlgoOrderSigned: unknown market"))?;
    // Halted only, as on `placeAlgoOrder` (a reduce-only market admits every conditional).
    if storage::effective_trading_status(context, &market)?.is_halted() {
        return Err(perp_err("placeAlgoOrderSigned: market halted"));
    }
    let v = validate(
        a.algoType,
        a.side,
        a.orderType,
        a.triggerPrice,
        a.price,
        a.quantity,
        a.tif,
        a.workingType,
        a.flags,
        &market,
    )
    .map_err(|e| perp_err(&format!("placeAlgoOrderSigned: {e}")))?;

    place_core(context, a.account, a.marketId, &market, algo_id, v, a.clientAlgoId, a.flags)
}

/// `cancelAlgoOrderSigned(...)`
pub fn run_cancel_algo_order_signed<H: PerpHost>(
    input_bytes: &[u8],
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let a = cancelAlgoOrderSignedCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("cancelAlgoOrderSigned: invalid calldata"))?;

    //   "perpdex_v1_algocancel" || chainId(8) || account(20) || algoId(32) || marketId(8)
    //   || timestamp(8) || recvWindow(8) || keyId(1)
    let mut msg = [0u8; 106];
    let mut c = crate::account::signing::write_signed_header(
        &mut msg,
        b"perpdex_v1_algocancel",
        context.chain_id(),
    );
    c = crate::account::signing::put(&mut msg, c, a.account.as_slice());
    c = crate::account::signing::put(&mut msg, c, &a.algoId.0);
    c = crate::account::signing::put(&mut msg, c, &a.marketId.to_be_bytes());
    c = crate::account::signing::put(&mut msg, c, &a.timestamp.to_be_bytes());
    c = crate::account::signing::put(&mut msg, c, &a.recvWindow.to_be_bytes());
    c = crate::account::signing::put(&mut msg, c, &[a.keyId]);
    debug_assert_eq!(c, msg.len(), "cancelAlgoOrderSigned message layout");

    // The signed preamble, then the burn — unconditionally, after verification and before the
    // cancel, exactly as `cancelOrderSigned` does (see `authenticate_and_burn` for why SUBMISSION,
    // not success, spends a signed authorization).
    //
    // This adds no safety the deletion did not already give: a cancelled conditional order is
    // DELETED and algo ids are never reused (a signed one is `keccak256(signature)`, a direct one
    // comes off the owner's monotonic nonce), so a replayed cancel could only ever find nothing.
    // It was the ONE signed selector that skipped the burn, on that reasoning; it now matches the
    // other eight, so "a signature is spent on submission" holds for every signed entrypoint with
    // no exception to remember, and a replay is refused as what it is — a duplicate.
    let api_key = crate::account::signing::authenticate_and_burn(
        context,
        "cancelAlgoOrderSigned",
        a.account,
        a.keyId,
        a.timestamp,
        a.recvWindow,
        &msg,
        &a.signature,
    )?;

    // v46 D (spec Q57, D7): scoped by the `marketId` ARGUMENT, with no read — it is authoritative,
    // because `cancel_core` refuses an order of another market (`marketId mismatch`).
    crate::account::signing::refuse_unless_key_permits_market(
        &api_key,
        a.marketId,
        "cancelAlgoOrderSigned",
    )?;
    cancel_core(context, a.account, a.algoId.0, a.marketId)?;
    Ok(Bytes::new())
}

// ── Trigger sweep ─────────────────────────────────────────────────────────────────────────────

/// THE firing predicate: does a trigger in direction `trigger_up` at `trigger_price` fire on
/// `mark`? Inclusive both ways. One definition for the sweep and for placement's
/// "would immediately trigger" refusal, so the two cannot disagree at the boundary.
#[inline]
pub(crate) fn trigger_fires(trigger_up: bool, trigger_price: u64, mark: u64) -> bool {
    if trigger_up {
        mark >= trigger_price
    } else {
        mark <= trigger_price
    }
}

/// What one fire did, for the sweep's two per-call counters (v44 V3, Q19).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FireOutcome {
    /// Nothing was placed: the fired order had nothing to close (`qty == 0`) and was spent as
    /// `ReduceOnlyWouldOpen` (6) or `PositionClosed` (11: its position ended before, in a match
    /// that had no budget left to cancel it) right after `AlgoOrderTriggered`.
    /// Charged to [`TriggerBudgets::noop`].
    NoOp,
    /// The fire reached the child's placement, whatever happened there: a fill, an unfilled
    /// expiry, a matcher refusal (`TriggerRejected`, 10), a faulted placement (`TriggerFaulted`,
    /// 12, the forced fault-sweep skip included), or a re-arm (`rearmed`: the Q1 touch cap or a
    /// Q3 tranche left more to close — deferred work). Charged to [`TriggerBudgets::placing`].
    Placed { rearmed: bool },
}

impl FireOutcome {
    /// Whether the fire re-armed its conditional — the sweep then reports deferred work.
    pub(crate) fn rearmed(self) -> bool {
        matches!(self, FireOutcome::Placed { rearmed: true })
    }
}

/// The trigger leg's two per-call counters (v44 V3), shared in order by the fixed walk
/// ([`run_trigger_sweep`]: the up-list, then the down-list) and the trailing fire walk
/// (`trailing::run_fire_sweep`: SELL, then BUY). Each walk stops, with a deferral, at the first
/// order still due once EITHER counter is 0, so the per-call work stays bounded by both; stale
/// index entries and already-triggered entries cost nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TriggerBudgets {
    /// Fires left that may place a child order (of `MAX_TRIGGER_ACTIONS_PER_UPDATE`).
    pub(crate) placing: u32,
    /// Fires left that may place nothing (of `MAX_NOOP_FIRES_PER_UPDATE`).
    pub(crate) noop: u32,
}

impl TriggerBudgets {
    /// A fresh call's counters: 30 placing fires, 64 no-op fires.
    pub(crate) fn per_update() -> Self {
        Self {
            placing: crate::risk::MAX_TRIGGER_ACTIONS_PER_UPDATE,
            noop: crate::risk::MAX_NOOP_FIRES_PER_UPDATE,
        }
    }

    /// Either counter is spent: the walk stops here and reports the rest as deferred work.
    pub(crate) fn exhausted(&self) -> bool {
        self.placing == 0 || self.noop == 0
    }

    /// Charge one fire by what it did. Only called after `!exhausted()`, so neither counter can
    /// underflow.
    pub(crate) fn charge(&mut self, outcome: FireOutcome) {
        debug_assert!(!self.exhausted(), "a fire was charged to a spent trigger budget");
        match outcome {
            FireOutcome::NoOp => self.noop -= 1,
            FireOutcome::Placed { .. } => self.placing -= 1,
        }
    }
}

/// Walk the trigger index and execute whatever the current mark fires.
///
/// # NOT latched — the condition must hold at EXECUTION time
///
/// Unlike the liquidation sweep, whose "under water" condition cannot un-happen, a trigger
/// condition can: mark 100 -> 95 -> 100 leaves a 97 stop satisfied only in the middle tick. This
/// sweep stores nothing and re-derives from the CURRENT mark every run, so a trigger the budget
/// could not reach does NOT fire later at a price that no longer exists. That is the same rule the
/// fill-time band imposes — the market, or our own budget, declined to execute, so it did not
/// execute — and it is deliberately NOT Binance's latching semantics.
///
/// The cost: a budget overflow can MISS a trigger rather than merely delay it, silently. The
/// window is narrow because `drainDeferredWork` is permissionless and **the mark does not change
/// within a block**, so a drain finishes the remaining triggers at the very price that fired them;
/// the exposure is only to the gap between oracle ticks with nobody draining.
///
/// A leg of an entry's TP/SL (v47) that is already due when it is armed is the exception. Armed by a
/// fire of this walk, it fires in this call only if the walk still comes to it: each direction's
/// price list is copied before its walk, so the leg's price must have been listed by then and its
/// level not read yet. Armed later in the call, or by an ordinary call between ticks, it does not.
/// None of these sets the deferred-work bit, so no drain is called for: the leg waits for the next
/// sweep and fires if its trigger still holds then.
///
/// # Walk order
///
/// Both index lists are sorted so the firing end is the FRONT, and the walk stops at the first
/// price that does not fire — so this costs what the mark MOVED, not what the market HOLDS.
///
/// # Budget (v44 V3)
///
/// `budgets` is the call's [`TriggerBudgets`], shared with the trailing fire walk that runs after
/// this one: each fire is charged by its [`FireOutcome`] — a placing fire one of the 30, a no-op
/// fire one of the 64 — and the walk stops, deferred, at the first live entry it reaches with
/// either counter at 0.
pub(crate) fn run_trigger_sweep<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    market: &crate::types::Market,
    mark_price: u64,
    budgets: &mut TriggerBudgets,
) -> Result<bool, PerpError> {
    // A fire the Q1 touch cap stopped, or a Q3 `maxQuantity` tranche: its conditional is re-armed
    // (`rearm`), and the rest is deferred work a drain at this same mark can finish.
    let mut deferred = false;
    for trigger_up in [true, false] {
        let prices = if trigger_up {
            storage::load_algo_up_prices(context, market_id)?
        } else {
            storage::load_algo_down_prices(context, market_id)?
        };
        for trigger_price in prices {
            if !trigger_fires(trigger_up, trigger_price, mark_price) {
                break; // sorted: nothing further along this list can fire either
            }
            for algo_id in storage::load_algo_level(context, market_id, trigger_up, trigger_price)? {
                let Some(order) = storage::load_order(context, &algo_id)? else {
                    // Cancelled since this level was read, by an earlier fire of this pass. Whoever
                    // deleted the record also took the id out of its level, before that fire
                    // returned, so the index is already right, and looking again would read a
                    // crowded level once per id.
                    continue;
                };
                if order.trigger_price == 0 {
                    continue; // already triggered; not ours any more
                }
                if budgets.exhausted() {
                    // Budget, not the market, stopped us: a later attempt IN THIS BLOCK finishes
                    // it at this same mark, which is what `deferred_work` is for. Asked only of an
                    // order that is still there: the last fire the budget paid for may have
                    // cancelled everything behind it, and then nothing is left to defer.
                    return Ok(true);
                }
                // A re-armed id lands at the END of this level, which was read before the loop
                // (and its price, if new, in a list read before that), so it does not fire again in
                // this pass — the two trigger counters bound the pass regardless.
                let outcome =
                    fire(context, market_id, market, mark_price, &algo_id, &order, FireFrom::Index)?;
                if outcome.rearmed() {
                    deferred = true;
                }
                budgets.charge(outcome);
            }
        }
    }
    // Three things defer: either trigger counter (the early `return Ok(true)` above), a fire the
    // Q1 touch cap stopped (its conditional re-armed with the remainder — a cap, not the market,
    // stopped it), and a Q3 `maxQuantity` tranche that filled in full with more to close (re-armed
    // for the next tranche — `maxQuantity`, not the market, stopped it). For the last two it is a
    // "maybe": a later fire of this call can end the position a re-armed order is bound to and so
    // cancel it, and the drain then finds nothing. Nothing else in here is a deferral: an id whose
    // order is gone is passed over, a trigger that fired but could not fill is EXPIRED by the
    // ordinary market path, one the matcher REFUSED is cancelled (`TriggerRejected`), and one whose
    // placement FAULTED after writing is rolled back and cancelled (`TriggerFaulted`, 12, T4 — a
    // drain would only meet the same fault) — each a final outcome, not a backlog.
    //
    // Termination: each call fires a re-armed id at most once (above) and every fire costs one unit
    // of one of the two trigger counters. Across calls at a fixed mark, every capped fire removed
    // exactly `MAX_TAKER_MAKER_TOUCHES` live makers from the book (`match_order`), and every
    // tranche re-arm cut its owner's |position| by `maxQuantity` ≥ one step (a reduce-only fill
    // only closes, and STP rules out a self-fill), so a keeper's `while (drain())` ends after at
    // most Σ ⌈|position_i| / maxQuantity⌉ + book / 64 fires, plus one final fire per conditional.
    Ok(deferred)
}

/// Where a fired order came from — which decides who takes it out of its trigger index, and what
/// `AlgoOrderTriggered.triggerPrice` reports.
#[derive(Clone, Copy, Debug)]
enum FireFrom {
    /// The fixed-trigger index: `fire` removes it, and reports the stored trigger price.
    Index,
    /// The trailing structure: the walk has already unlinked it, and `stop` is the tick-rounded
    /// stop that fired (`trailing::display_stop`) — the stored `trigger_price` is the ACTIVATION
    /// price, which is not what fired it.
    Trailing { stop: u64 },
}

/// `fire` for an order the trailing fire walk has just unlinked. Returns what the fire did (see
/// [`fire`]), for the walk to charge.
pub(crate) fn fire_trailing<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    market: &crate::types::Market,
    mark_price: u64,
    algo_id: &[u8; 32],
    order: &Order,
    stop: u64,
) -> Result<FireOutcome, PerpError> {
    debug_assert!(order.is_trailing());
    fire(context, market_id, market, mark_price, algo_id, order, FireFrom::Trailing { stop })
}

/// Execute one triggered conditional order.
///
/// ⚠️ VALIDATE-THEN-APPLY is mandatory here, not stylistic: a fire runs inside the ORACLE tick, and
/// what can fail must fail BEFORE the first write — a write-clean reject is the trigger's own
/// terminal outcome (`TriggerRejected`) and the tick carries on. Hence the capacity pre-check —
/// `place_order_core` would otherwise reject a reduce-only order it cannot fit, after having
/// written. A reject AFTER the placement's first write is an engine fault (a bug or an overflow):
/// it is rolled back by the fire's own checkpoint and spends the trigger with `TriggerFaulted`
/// (12); the tick and its prices stand (T4, below).
///
/// # A placement the matcher refuses is an OUTCOME, not an error
///
/// The capacity pre-check cannot see the matcher's own rejects, and those are reachable from a
/// trigger: a limit conditional may carry any TIF, so a fired FOK may be unfillable, a fired
/// PostOnly may cross, and a fired GTC may be refused at rest (a new best quote outside the band,
/// or an unaffordable rest). By then this function HAS written — the conditional left its indexes
/// and `AlgoOrderTriggered` is logged — so propagating the reject would revert the ORACLE
/// transaction over retained perp writes and truncated logs, skip the rest of this tick's sweep
/// (including liquidations), and orphan the record (out of every index, never deleted).
///
/// So a GENUINE reject — `Reject` with the perp write counter unmoved, the same witness the batch
/// driver uses (`batch::drive_batch`) — is the trigger's terminal outcome: the record is deleted
/// and `AlgoOrderCancelled(TriggerRejected)` follows `AlgoOrderTriggered`, the same two-event shape
/// as the `qty == 0` expiry below (Binance: ALGO_UPDATE `REJECTED`, "denied by the matching
/// engine"). A placement reject is write-clean AND log-clean (its `OrderPlaced` is buffered and
/// never emitted), so nothing of the refused order survives.
///
/// # A placement that FAULTS after writing is rolled back, and the trigger spent (T4)
///
/// The placement and its re-arm are the fire's ITEM ([`place_fired`]), run under the fire's OWN
/// checkpoint; the retirement writes and `AlgoOrderTriggered` before it are not (they happen for
/// every fire). A `Reject` from the item after it had started writing — an `[INVARIANT]` in the
/// match, settlement or flush, a fee credit refused after the flush, an overflow, a failed re-arm —
/// is an engine fault, never a market outcome. Owner decision (2026-11-25): one faulted item never
/// fails a system transaction. So the checkpoint is REVERTED — every write and log of the
/// placement is gone (its `OrderPlaced`, `Trade`s, `OrderExpired`, `PositionChanged`, per-fill
/// `AccountBalanceChanged`, its touched and settle marks) — the conditional record left under the
/// id is deleted, and `AlgoOrderCancelled(TriggerFaulted = 12)` follows `AlgoOrderTriggered`, then
/// `SweepItemSkipped` (kind 2, the reason text). The tick, its prices and every later item stand;
/// the sweep charges the fire one PLACING unit as usual (v44 V3) and reports no deferral for it
/// (`sweep_skip::record_sweep_skip` counts it, and in the engine's own tests the strict check
/// panics). A `Fatal` (a node-local storage fault) is never caught: the checkpoint is closed and it
/// propagates.
///
/// Until T2's maker-side validate-then-apply hoists land, a maker-side arithmetic error in the
/// placement's zero-write walk is write-clean, so it spends the stop with 10, not 12.
///
/// Known whole-tick failure modes (amendment A11, structural, outside every item): a fixed
/// trigger's own record not decoding (`load_order` in [`run_trigger_sweep`]), a corrupt trigger
/// index (its price lists or levels), and this function's own pre-item reads and retirement writes
/// (the position, the capacity walk, the index removal, the user's conditional list) — and, for a
/// trailing stop, its directory, queues, links and meta, and its own record not decoding
/// (`load_order` in `trailing::run_fire_sweep`, after the unlink). They fail the whole tick (in a
/// price batch, the market's stops step), every tick, until a release fixes them.
///
/// # The Q1 touch cap: RE-ARM, and defer
///
/// The child walks under the ordinary 64-touch cap (`MAX_TAKER_MAKER_TOUCHES`). A market / IOC /
/// GTC child the cap stops fills up to it and its remainder EXPIRES (`OrderExpired`, reason 0);
/// the conditional is then RE-ARMED in the fixed trigger index for what is left ([`rearm`]) and
/// this returns `Placed { rearmed: true }`, which the sweep reports as deferred work, so
/// `drainDeferredWork` finishes it at the same mark. Each chunk emits another `AlgoOrderTriggered` and another child
/// `OrderExpired(0)` under the same id; there is no separate "re-armed" event. A re-armed trailing
/// stop becomes a FIXED stop at the price that fired it: it no longer trails, but keeps
/// `trail_bps` and so stays position-bound. A FOK child cannot fill "up to the cap" — it is
/// all-or-nothing — so one that would pass the cap is rejected write-clean and voided as
/// `TriggerRejected`, exactly like an unfillable one.
///
/// # An attached TP/SL leg (v47)
///
/// Position-bound like a closePosition, with a fixed quantity: it fires for what its entry opened,
/// bounded by `|position|`. What it closes, its sibling no longer protects — cut or cancelled
/// (`OcoSiblingFilled`, 14) by the item itself, after the child — and a refused or faulted
/// placement leaves the sibling as it was. A fire that closes the whole position ends the life its
/// owner's position-bound conditionals belong to: the child's own match has then cancelled them,
/// the sibling included, with `PositionClosed` (11).
///
/// # Q3: maxQuantity tranches
///
/// A closePosition fire places `min(|position|, maxQuantity)` — one order may not exceed
/// `maxQuantity` (`validate_place_order`), and placing `|position|` would have been refused there
/// write-clean and voided the stop as `TriggerRejected`, closing nothing. When that clamp binds,
/// the fire is a TRANCHE: a tranche whose child FILLED IN FULL is re-armed exactly like a capped
/// fire ([`rearm`]: same id, quantity still 0, same trigger) and this returns
/// `Placed { rearmed: true }`, so `drainDeferredWork` fires the next tranche at the same mark; the last tranche (`|position| ≤
/// maxQuantity`) is an ordinary fire and ends the conditional. A tranche whose child did NOT fill in
/// full for any reason but the touch cap — the book or the band ran out, an STP `EXPIRE_TAKER`
/// stop — is TERMINAL, as any closePosition fire at or below `maxQuantity` is (Binance's
/// market-stop semantics); so a re-arm always closed at least `maxQuantity` ≥ one step. A capped
/// tranche is the Q1 re-arm, and both re-size from `|position|` at the next fire, so the two clamps
/// combine with no extra case. The binding survives: a partial close leaves the position's
/// `generation` alone (`storage::save_position` bumps it only at flat or a flip), and a match that
/// ends the position between tranches cancels the re-armed order like any other bound one
/// (`PositionClosed`). No reduce-only slot is involved: the conditional is market-type (it never
/// held one) and its child never rests. No event of its own: per tranche `AlgoOrderTriggered`, the
/// child's `OrderPlaced` and its `Trade`s, and the record re-appears armed silently.
///
/// A FIXED quantity was held to `maxQuantity` at placement, but `updateMarket` may lower
/// `maxQuantity` afterwards. A fire whose child is immediate and may fill in part (MARKET, or a
/// limit IOC) is then cut the same way: it places `min(quantity, |position|, maxQuantity)`, and a
/// tranche that filled in full is re-armed for `quantity − filled` (a trailing stop as the fixed
/// stop at the price that fired it, as for Q1). A FOK (all-or-nothing) or a resting GTC /
/// PostOnly child (it would hold the id the re-arm needs) is placed whole, refused, and voided as
/// `TriggerRejected`.
///
/// Returns what the fire did ([`FireOutcome`], v44 V3): [`FireOutcome::NoOp`] when it placed nothing
/// (the `qty == 0` exit below), else [`FireOutcome::Placed`] with whether the order was re-armed —
/// on every path through the placement, a refused or faulted one included.
fn fire<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    market: &crate::types::Market,
    mark_price: u64,
    algo_id: &[u8; 32],
    order: &Order,
    from: FireFrom,
) -> Result<FireOutcome, PerpError> {
    let owner = Address::from(order.owner);
    let pos = storage::load_position_ref(context, owner, market_id)?;

    // What the trigger produces — derived ONCE, and it feeds both the capacity rule below and the
    // placement at the end, so the two cannot disagree about what kind of order this is. A `_MARKET`
    // conditional becomes a market order (implicitly IOC); a limit one keeps the TIF it was placed
    // with.
    let kind = match order.order_type {
        OrderType::Market => OrderKind::Market,
        OrderType::Limit => OrderKind::Limit(order.tif),
    };

    // How much this order may actually close: THE SAME RULE `placeOrder`'s reduce-only admission
    // applies (`reduce_only::closing_capacity`), keyed on where the fired order sits in its owner's
    // own queue. An immediate one — the `_MARKET` pair, or a limit IOC / FOK — fills before every
    // resting order, so it is bounded by `|position|` alone, and the post-fill eviction pass trims
    // whatever resting reduce-only orders it leaves over-committed (Binance `er=4`). Only a fired
    // order that RESTS (GTC / PostOnly) is held to the prefix condition at its own limit price.
    //
    // `closePosition` means "whatever is open AT TRIGGER TIME" — of the position it was placed
    // against. A position-bound order whose position has ENDED since placement (gone flat or
    // flipped: its `generation` moved, see `place_core`) closes nothing, whatever is open now. The
    // match that ended it has usually cancelled the order; one its budget missed gets here.
    let bound_position_gone =
        order.is_position_bound() && pos.generation != order.position_generation;
    // Q3: may this fire be cut into `maxQuantity` tranches? Only when its child is immediate and may
    // fill in part — MARKET or a limit IOC. A resting child (GTC / PostOnly) would hold the id the
    // re-arm needs, and a reduce-only slot besides; a FOK is all-or-nothing. A closePosition is
    // always MARKET (`validate`), so it always may.
    let trancheable = !kind.has_resting_queue_position() && !kind.is_fok();
    let (qty, tranche) = if bound_position_gone {
        (0, false)
    } else {
        let capacity = match crate::trading::reduce_only::closing_side(&pos) {
            Some(s) if s == order.side => crate::trading::reduce_only::closing_capacity(
                context,
                owner,
                market_id,
                order.side,
                &pos,
                crate::trading::reduce_only::QueuePosition::for_kind(kind, order.price),
            )?,
            // Flat, or the position flipped to the same side this order is on — it can only open
            // now, which a reduce-only order may never do.
            _ => 0,
        };
        // What this order would close in one go: `|position|` for a closePosition, else its
        // quantity — within the capacity either way.
        let whole = if order.close_position {
            pos.amount.unsigned_abs()
        } else {
            order.quantity
        }
        .min(capacity);
        // One order places at most `maxQuantity` (`validate_place_order`); a trancheable fire
        // above it closes in tranches (Q3, below). A closePosition gets there whenever |position|
        // exceeds it; a fixed quantity only when `updateMarket` lowered `maxQuantity` after
        // placement, which refused `quantity > maxQuantity`. A FOK or resting child is not cut: it
        // is placed whole, refused, and the order voided (`TriggerRejected`). `market` is the
        // current config — re-loaded after the new mark on the oracle path, the stored market on
        // the drain — and its `max_quantity` is never 0 (`addMarket` / `updateMarket` require it
        // ≥ `minQuantity` > 0, as a step multiple).
        let qty = if trancheable {
            whole.min(market.max_quantity)
        } else {
            whole
        };
        // A TRANCHE: the `maxQuantity` clamp bound. For a closePosition the capacity is
        // `|position|` (its child is immediate), so this is `|position| > maxQuantity`.
        (qty, qty < whole)
    };
    // A bound order whose generation still matches is on the closing side of a live position (the
    // generation moves on every close and flip, and placement required the closing side), and it
    // fires immediately, so it always has something to place.
    debug_assert!(
        !order.is_position_bound() || bound_position_gone || qty > 0,
        "a position-bound conditional with a live generation found nothing to close"
    );

    // ── APPLY — nothing below may fail for a reason the caller could have caused ──
    //
    // The order leaves the conditional namespace FIRST, so the id is free for the ordinary record
    // `place_order_core` writes under it. Same id on purpose: a consumer stitches the conditional
    // half and the ordinary half of this order's life together without a mapping table.
    let reported_trigger = match from {
        FireFrom::Index => {
            storage::algo_index_remove(
                context,
                market_id,
                order.trigger_up,
                order.trigger_price,
                algo_id,
            )?;
            order.trigger_price
        }
        FireFrom::Trailing { stop } => stop,
    };
    let mut live = storage::load_user_algo_orders(context, owner, market_id)?;
    live.retain(|id| id != algo_id);
    storage::save_user_algo_orders(context, owner, market_id, &live)?;

    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::AlgoOrderTriggered {
            user: owner,
            marketId: market_id,
            algoId: FixedBytes(*algo_id),
            triggerPrice: reported_trigger,
            // The mark that FIRED it, not the trigger — so how far the mark jumped past the
            // trigger in one update is on the wire instead of being something to infer.
            markPrice: mark_price,
        }
        .to_log_data(),
    });

    if qty == 0 {
        // Nothing left to protect: the position closed or flipped, or — for a fired order that
        // would REST — is already fully committed to orders ahead of it. Binance expires a
        // reduce-only order in exactly this case. A position-bound order whose position ended says
        // so with its own code: it may well be on today's closing side (closed, then reopened the
        // same way), so 6's "would open" would send a consumer looking for a flip.
        let reason = if bound_position_gone {
            CancelReason::PositionClosed
        } else {
            CancelReason::ReduceOnlyWouldOpen
        };
        end_algo_order(context, owner, market_id, algo_id, reason)?;
        // Nothing placed: charged to the no-op cap, not the 30 (Q19).
        return Ok(FireOutcome::NoOp);
    }
    // The market's OWN status only. The global half is the caller's: `run_deferred_sweeps` runs
    // no leg at all on a market whose EFFECTIVE status is halted, and reading the global blob here
    // would add a host read — a READ failpoint the fault sweeps count — to debug builds alone.
    debug_assert!(
        !crate::types::TradingStatus::from_stored(market.status).is_halted(),
        "trigger sweep ran on a halted market"
    );

    // From here it is an ORDINARY order. The ordinary path owns everything that follows: the
    // fill-time band, fees, and — for the `_MARKET` pair — EXPIRING whatever the band would not
    // let through, which is Binance's behaviour for an unfilled market order and which we get for
    // free by not special-casing it.
    //
    // ── THE ITEM (T4): the placement and its re-arm, under the fire's OWN checkpoint ──
    //
    // Everything above — the retirement writes and `AlgoOrderTriggered` — stays outside it: they
    // happen for every fire, whatever the placement does. A `Reject` from inside is rolled back
    // exactly (writes, logs, touched/settle marks) and the trigger is spent below; the tick and its
    // prices stand. Every path closes `cp`: `place_fired` keeps every `?` inside it.
    let cp = context.checkpoint();
    let writes_before = context.perp_write_count();
    crate::fault::note_item(Some(SkipKind::TriggerFire));
    // The fault sweeps' forced-skip reference (`crate::fault`): fail THIS fire at its start, as if
    // its placement had faulted after writing. Always `None` in a node build.
    let forced =
        crate::fault::take_forced_skip(SkipKind::TriggerFire, owner, market_id, *algo_id).is_some();
    let placed = if forced {
        Err(perp_err(crate::fault::FAULT_REASON))
    } else {
        place_fired(context, market_id, algo_id, order, from, owner, kind, qty, tranche)
    };
    crate::fault::note_item(None);
    match placed {
        Ok(rearmed) => {
            context.checkpoint_commit();
            Ok(FireOutcome::Placed { rearmed })
        }
        Err(PerpError::Reject(msg)) => {
            // The write witness is monotonic across rollbacks, so it is read BEFORE the revert.
            let wrote = forced || context.perp_write_count() != writes_before;
            // A no-op for perp state when write-clean; otherwise every write and log of the
            // placement (its `OrderPlaced`, `Trade`s, `OrderExpired`, `PositionChanged` and per-fill
            // `AccountBalanceChanged`) and of a failed re-arm is gone.
            context.checkpoint_revert(cp);
            let reason = if wrote {
                CancelReason::TriggerFaulted
            } else {
                // A write-clean `[INVARIANT]` would be absorbed here exactly as the batch driver
                // absorbs one; make it loud where it can be (tests, the correctness gate), not in an
                // oracle tx.
                debug_assert!(
                    !msg.starts_with("[INVARIANT] "),
                    "a triggered placement hit an invariant: {msg}"
                );
                CancelReason::TriggerRejected
            };
            // The revert left the CONDITIONAL record under `algo_id` (the retirement writes above
            // took it out of every index already): spend it.
            end_algo_order(context, owner, market_id, algo_id, reason)?;
            if wrote {
                // An engine fault, not a market outcome: the reason text rides on the skip row.
                context.log(sweep_skip::skip_log(
                    SkipKind::TriggerFire,
                    owner,
                    market_id,
                    *algo_id,
                    false,
                    &msg,
                ));
                sweep_skip::record_sweep_skip(&sweep_skip::Skip {
                    kind: SkipKind::TriggerFire,
                    user: owner,
                    market_id,
                    item_id: *algo_id,
                    spent: 0,
                    quarantined: false,
                    reason: &msg,
                    locals: sweep_skip::SkipLocals::default(),
                });
            }
            // Spent either way: never a deferral. It reached the placement, so it is a PLACING
            // fire (one of the 30), refused or faulted.
            Ok(FireOutcome::Placed { rearmed: false })
        }
        Err(e) => {
            // `Fatal` (a node-local storage fault) and the shell-only variants: never caught.
            context.checkpoint_revert(cp);
            Err(e)
        }
    }
}

/// The ITEM of one fire ([`fire`]): the fired order's placement, the re-arm when it re-arms
/// ([`rearm`]), and what the other leg of an attached TP/SL pair then still protects
/// (`trading::follow_sibling`, v47). Returns whether the conditional was re-armed. Runs under the
/// fire's checkpoint, which [`fire`] opens and closes on every path — so every `?` stays in here.
#[allow(clippy::too_many_arguments)]
fn place_fired<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    algo_id: &[u8; 32],
    order: &Order,
    from: FireFrom,
    owner: Address,
    kind: OrderKind,
    qty: u64,
    tranche: bool,
) -> Result<bool, PerpError> {
    let p = crate::trading::place_order_core(
        owner,
        *algo_id,
        market_id,
        order.side as u8,
        if kind.is_limit() { order.price } else { 0 },
        qty,
        kind.order_type() as u8,
        // A market order reports `Ioc` — what it is.
        kind.tif() as u8,
        [0u8; 16],
        // Through the one encoder, so the fired order is reduce-only AND carries the mode set at
        // `placeAlgoOrder` — the trigger inherits it.
        crate::trading::encode_order_flags(true, order.stp),
        // The child of a leg protects nothing itself.
        None,
        crate::trading::PlacementOrigin::Triggered,
        crate::trading::TouchBudget::SINGLE,
        &mut 0,
        context,
    )?;
    // Q1: the touch cap stopped the child — re-arm for what is left. Q3: a tranche that filled IN
    // FULL leaves quantity the trigger still covers — re-arm for the next tranche. One that did not
    // (book or band liquidity, an STP `EXPIRE_TAKER` stop) is terminal, exactly as a fire at or
    // below `maxQuantity` is — so no re-arm is ever zero-progress. A capped tranche takes the
    // same re-arm, and the next fire re-sizes either way.
    let rearmed = p.touch_capped || (tranche && p.status == OrderStatus::Filled);
    if rearmed {
        if !p.touch_capped {
            debug_assert_eq!(p.filled, qty, "a tranche fills exactly what it placed");
        }
        rearm(context, market_id, algo_id, order, from, p.filled)?;
    }
    // One cancels the other (v47): the sibling of an attached TP/SL leg protects what this fire
    // did not close, re-armed or spent. A no-op for every other conditional.
    crate::trading::follow_sibling(context, owner, market_id, algo_id, order, p.filled)?;
    Ok(rearmed)
}

/// Put a fired conditional back into the FIXED trigger index for what it did not close (see
/// [`fire`]): the Q1 touch cap stopped its child, OR it was a Q3 `maxQuantity` tranche that filled
/// in full with more to close.
///
/// Runs after `place_order_core` returned, so the child — `Expired` (Q1) or `Filled` (Q3), both
/// terminal: it never rests — was already deleted under the same id: the id is free again. No new
/// storage keys and no new status: the record is the conditional as it was, so cancel / cancel-all
/// / `getAlgoOrder` see an ordinary armed conditional. The owner's open-order count is unchanged (it left the list in `fire` and the
/// child never rested), so the per-market caps still hold.
fn rearm<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    algo_id: &[u8; 32],
    order: &Order,
    from: FireFrom,
    filled: u64,
) -> Result<(), PerpError> {
    let owner = Address::from(order.owner);
    let mut rec = order.clone();
    if !rec.close_position {
        // `> 0`: a capped walk had quantity left, and the child was placed with at most this
        // order's quantity (`fire` clamps to the closing capacity).
        debug_assert!(filled < order.quantity, "a capped fire filled the whole conditional");
        rec.quantity = order.quantity.saturating_sub(filled);
    }
    // A closePosition keeps its quantity: it re-sizes from |position| at its next fire.
    if let FireFrom::Trailing { stop } = from {
        // A plain stop at the price that fired it. Never 0, so the "0 = not conditional" sentinel
        // holds. `trail_bps` is KEPT: the order stays position-bound (the match that ends the
        // position cancels it), and `unlink_algo_orders` takes it out of either structure.
        rec.trigger_price = stop;
        // A buy stop fires on mark >= stop, a sell stop on mark <= stop.
        rec.trigger_up = rec.side == Side::Buy;
    }
    storage::save_order(context, algo_id, &rec)?;
    storage::algo_index_insert(context, market_id, rec.trigger_up, rec.trigger_price, *algo_id)?;
    let mut live = storage::load_user_algo_orders(context, owner, market_id)?;
    // `fire` removed it from this list, so this only takes its slot back, at the end of the list.
    // The child's own match may have added legs since (v47), but those were counted from their
    // entry's placement on, so the list stays within the conditional cap.
    live.push(*algo_id);
    storage::save_user_algo_orders(context, owner, market_id, &live)
}

/// The `fire()` capacity fix, closePosition parity and trailing stops, written independently from
/// the spec rather than from this implementation (or its `tests`).
#[cfg(test)]
mod trailing_spec_tests;
