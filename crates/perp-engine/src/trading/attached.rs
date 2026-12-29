//! Take-profit / stop-loss attached to an entry order, the OKX way (v47,
//! `docs/perpdex-v47-attached-tpsl-spec.md`).
//!
//! ```text
//! placeOrderWithTpsl  ->  an ordinary order that also carries two trigger prices (`Order::attached`):
//!                         no conditional order exists while it is open, filled in part or not
//!        |
//!     the entry ENDS (filled, cancelled, expired), in its owner's call or anybody's
//!        v
//!                     ->  one reduce-only market conditional per trigger, a LEG, for what the entry
//!                         opened and that is still open; nothing if that is nothing
//! ```
//!
//! From then on a leg is an ordinary conditional (`crate::trading::algo`), with two rules of its own:
//!
//! * **one cancels the other** ([`follow_sibling`]): what one leg closes, the other no longer
//!   protects;
//! * **they end with the position**: both are bound to the position life the entry opened into
//!   ([`Order::is_position_bound`]), and the match that ends it cancels them, as it does every
//!   other conditional bound to it ([`algo::cancel_dead_conditionals`]).
//!
//! # Creating a leg may never be refused
//!
//! An entry usually ends inside somebody else's call — a taker's order, a batch, a stop fired in an
//! oracle tick, a liquidation — and always behind the write barrier. A refusal there would revert
//! that call, or spend that stop, for a stranger's order. So everything refusable is decided when
//! the triggers are put on the entry, by the placement or by `modifyOrder` ([`check_triggers`],
//! [`check_triggers_at_end`]), the open-order caps included: every attached trigger counts as a
//! conditional order from then on (`storage::reserved_tpsl_legs`), and arming only trades reserved
//! ones for live ones. A halted market, a trigger the mark already satisfies and a market config
//! changed since are all accepted; the next sweep fires what is due.

use super::*;
use crate::storage::AlgoIndexSlot;
use crate::types::{
    attached_leg_ids, attached_leg_sibling, AlgoOrderType, AttachedTpsl, Market, TpslOutcome,
};

/// The two trigger prices `placeOrderWithTpsl` attaches to its order; 0 = that leg is absent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TpslTriggers {
    pub(crate) tp: u64,
    pub(crate) sl: u64,
}

impl TpslTriggers {
    /// What the order carries: these triggers, nothing opened yet.
    pub(super) fn attached(self) -> AttachedTpsl {
        AttachedTpsl { tp: self.tp, sl: self.sl, opened: 0 }
    }
}

/// The ids of an entry's legs as `OrderTpslAttached` and `getOrderTpsl` report them: 0 for an
/// absent one.
pub(super) fn leg_ids_or_zero(
    entry_id: &[u8; 32],
    attached: &AttachedTpsl,
) -> (FixedBytes<32>, FixedBytes<32>) {
    let (tp_id, sl_id) = attached_leg_ids(entry_id);
    let present = |trigger: u64, id: [u8; 32]| {
        if trigger == 0 { FixedBytes::ZERO } else { FixedBytes(id) }
    };
    (present(attached.tp, tp_id), present(attached.sl, sl_id))
}

// ── Placement ─────────────────────────────────────────────────────────────────

const REDUCE_ONLY_TPSL_REJECT: &str = "placeOrderWithTpsl: a reduce-only order cannot carry TP/SL";

/// The refusals of the triggers themselves, in this order: neither is set; the order is
/// reduce-only; each one's tick and `maxPrice`; each one's side of the prices it is compared with.
/// Pure: at most one read, of the best quotes.
///
/// The direction tests are strict. Both triggers are compared with a limit order's own price, and
/// with the MARK because that is what fires them (`algo::trigger_fires`, inclusive): a stop-loss
/// the mark already satisfies would close the position on the next tick, and so would a take-profit
/// of an order that fills now. A take-profit between a resting order's price and the mark is
/// legitimate — the mark has to come to the order before it fills — and is accepted. A mark of 0 is
/// no reference and skips the mark tests, as in `placeAlgoOrder`.
pub(super) fn check_triggers<H: PerpHost>(
    context: &mut H,
    market: &Market,
    side: Side,
    kind: OrderKind,
    price: u64,
    reduce_only: bool,
    t: TpslTriggers,
) -> Result<(), PerpError> {
    if t.tp == 0 && t.sl == 0 {
        return Err(perp_err(
            "placeOrderWithTpsl: a take-profit or stop-loss trigger is required",
        ));
    }
    if reduce_only {
        return Err(perp_err(REDUCE_ONLY_TPSL_REJECT));
    }
    check_trigger_prices(market, t)?;

    let mark = market.mark_price;
    if t.tp != 0 {
        if kind.is_limit() && !beyond(side, t.tp, price) {
            return Err(tp_side_reject(side, "order"));
        }
        if mark != 0
            && !beyond(side, t.tp, mark)
            && can_fill_at_once(context, market.market_id, side, kind, price)?
        {
            return Err(tp_side_reject(side, "mark"));
        }
    }
    if t.sl != 0 {
        if kind.is_limit() && !beyond(side, price, t.sl) {
            return Err(sl_side_reject(side, "order"));
        }
        if mark != 0 && !beyond(side, mark, t.sl) {
            return Err(sl_side_reject(side, "mark"));
        }
    }
    Ok(())
}

/// The refusals of the triggers `set` that a `modifyOrder` puts on `order` (0 = one it does not set)
/// in the call that ends it, with [`check_triggers`]' texts. Before anything is written.
///
/// Only what becomes a leg is judged: nothing is, when nothing the order opened is still open. A
/// leg's trigger has no order price to be compared with, only the mark that will fire it. A trigger
/// the order keeps passes, as on a cancel. Then the caps, for the `order.attached` the call leaves
/// it with, in the place of the order itself and of `before`, the triggers it held until now.
pub(super) fn check_triggers_at_end<H: PerpHost>(
    context: &mut H,
    owner: Address,
    market: &Market,
    order: &Order,
    set: TpslTriggers,
    before: &AttachedTpsl,
) -> Result<(), PerpError> {
    if set.tp == 0 && set.sl == 0 {
        return Ok(());
    }
    if order.reduce_only {
        return Err(perp_err(REDUCE_ONLY_TPSL_REJECT));
    }
    let pos = storage::load_position_ref(context, owner, market.market_id)?;
    if protected_quantity(order, &pos) == 0 {
        return Ok(());
    }
    check_trigger_prices(market, set)?;
    let mark = market.mark_price;
    if mark != 0 && set.tp != 0 && !beyond(order.side, set.tp, mark) {
        return Err(tp_side_reject(order.side, "mark"));
    }
    if mark != 0 && set.sl != 0 && !beyond(order.side, mark, set.sl) {
        return Err(sl_side_reject(order.side, "mark"));
    }
    storage::ensure_tpsl_capacity(
        context,
        owner,
        market.market_id,
        order.attached.legs().count_ones() as usize,
        false,
        Some(before.legs().count_ones() as usize),
    )
}

/// Each trigger's tick and `maxPrice`, the take-profit first; an absent one passes. Pure.
fn check_trigger_prices(market: &Market, t: TpslTriggers) -> Result<(), PerpError> {
    for (trigger, name) in [(t.tp, "tpTriggerPrice"), (t.sl, "slTriggerPrice")] {
        if trigger == 0 {
            continue;
        }
        if market.tick_size > 0 && trigger % market.tick_size != 0 {
            return Err(perp_err(format!(
                "placeOrderWithTpsl: {name} must be a multiple of tickSize"
            )));
        }
        // The mark never passes `maxPrice`, as for `placeAlgoOrder`'s trigger.
        if trigger > market.max_price {
            return Err(perp_err(format!("placeOrderWithTpsl: {name} exceeds maxPrice")));
        }
    }
    Ok(())
}

/// Is `a` strictly further than `b` in the direction an order on `side` profits from?
fn beyond(side: Side, a: u64, b: u64) -> bool {
    match side {
        Side::Buy => a > b,
        Side::Sell => a < b,
    }
}

/// A take-profit on the wrong side of the `reference` price (`order` or `mark`) of a `side` order.
fn tp_side_reject(side: Side, reference: &str) -> PerpError {
    let want = if side == Side::Buy { "above" } else { "below" };
    perp_err(format!("placeOrderWithTpsl: take-profit trigger must be {want} the {reference} price"))
}

/// [`tp_side_reject`] for a stop-loss.
fn sl_side_reject(side: Side, reference: &str) -> PerpError {
    let want = if side == Side::Buy { "below" } else { "above" };
    perp_err(format!("placeOrderWithTpsl: stop-loss trigger must be {want} the {reference} price"))
}

/// Can this order meet a resting one in its own placement? A market order, or a limit order other
/// than PostOnly whose price reaches the cached best opposite quote. (The book can trade away from
/// the mark, so a marketable limit says nothing about where the mark is.)
fn can_fill_at_once<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    side: Side,
    kind: OrderKind,
    price: u64,
) -> Result<bool, PerpError> {
    match kind {
        OrderKind::Market => return Ok(true),
        OrderKind::Limit(TimeInForce::PostOnly) => return Ok(false),
        OrderKind::Limit(_) => {}
    }
    let hot = storage::load_market_hot(context, market_id)?;
    Ok(match side {
        Side::Buy => hot.best_ask != 0 && price >= hot.best_ask,
        Side::Sell => hot.best_bid != 0 && price <= hot.best_bid,
    })
}

// ── What an entry opened ──────────────────────────────────────────────────────
//
// The legs protect what the entry FILLED, OPENED and that still belongs to the position they are
// bound to. An entry that only closed an opposite position protects nothing, and one whose first
// fills opened a position that has ended since must not put a stop on the next one.

/// Adds to `order` what one match opened with it, in the position life `life` — the position's
/// generation once that match was SAVED. A new life starts the count again.
pub(super) fn record_opened(order: &mut Order, opened_now: u64, life: u64) {
    if opened_now == 0 {
        return;
    }
    if order.position_generation != life {
        order.position_generation = life;
        order.attached.opened = 0;
    }
    // Never more than the order's quantity, so this cannot saturate.
    order.attached.opened = order.attached.opened.saturating_add(opened_now);
}

/// What a TAKER order opened, from its owner's position before the match and as the match saved it.
/// Not from its fills: a FOK may fill its owner's own resting order, and the amount may then pass
/// through zero twice on the way without the position's life ending.
pub(super) fn taker_opened(stored: i64, saved: i64) -> u64 {
    if stored == 0 || saved == 0 || (stored < 0) != (saved < 0) {
        saved.unsigned_abs()
    } else {
        saved.unsigned_abs().saturating_sub(stored.unsigned_abs())
    }
}

/// The quantity an ended entry's legs are for: what it opened, as far as it is still open. 0 when
/// the position is flat, on the other side, or not the one the entry opened into.
fn protected_quantity(order: &Order, pos: &crate::types::PerpPosition) -> u64 {
    let on_entry_side = match order.side {
        Side::Buy => pos.amount > 0,
        Side::Sell => pos.amount < 0,
    };
    if on_entry_side && pos.generation == order.position_generation {
        order.attached.opened.min(pos.amount.unsigned_abs())
    } else {
        0
    }
}

// ── The end of an entry ───────────────────────────────────────────────────────

/// The entry `order` has ended: say what became of its TP/SL, and create the legs if something it
/// opened is still open. A no-op for an order without TP/SL.
///
/// Call it once per ended entry, after the entry's own terminal event and after its owner's
/// position is saved, with the order as it ended (its `filled` included). `cleared`: what removed
/// it removes the account's conditional orders in the market as well (`cancelMarketOrders`), so
/// there is nothing to create. Cancel-all never loads the order and says [`TpslOutcome::Cleared`]
/// itself (`risk::cancel_all_orders_for_market`).
///
/// Cannot be refused: only `[INVARIANT]`s and storage faults come out of it (module doc).
pub(crate) fn resolve_attached<H: PerpHost>(
    context: &mut H,
    owner: Address,
    order_id: &[u8; 32],
    order: &Order,
    cleared: bool,
) -> Result<(), PerpError> {
    if !order.is_entry_with_tpsl() {
        return Ok(());
    }
    let mut slots = Vec::new();
    resolve_attached_deferring_index(context, owner, order_id, order, cleared, &mut slots)?;
    storage::algo_index_insert_many(context, order.market_id, &slots)
}

/// [`resolve_attached`], except that the new legs' places in the trigger index are left in `slots`:
/// one match can end many entries, often with a stop at the same round price, and every insert
/// rewrites its whole level. The caller inserts them all in one go, before anything reads the index.
pub(super) fn resolve_attached_deferring_index<H: PerpHost>(
    context: &mut H,
    owner: Address,
    order_id: &[u8; 32],
    order: &Order,
    cleared: bool,
    slots: &mut Vec<AlgoIndexSlot>,
) -> Result<(), PerpError> {
    if !order.is_entry_with_tpsl() {
        return Ok(());
    }
    let market_id = order.market_id;
    let (outcome, quantity) = if cleared {
        (TpslOutcome::Cleared, 0)
    } else if order.filled == 0 {
        (TpslOutcome::NotFilled, 0)
    } else {
        let pos = storage::load_position_ref(context, owner, market_id)?;
        match protected_quantity(order, &pos) {
            0 => (TpslOutcome::NothingOpen, 0),
            quantity => (TpslOutcome::Armed, quantity),
        }
    };
    log_tpsl_resolved(context, owner, market_id, order_id, quantity, outcome);
    if outcome != TpslOutcome::Armed {
        return Ok(());
    }

    let side = order.side.opposite();
    let AttachedTpsl { tp, sl, .. } = order.attached;
    let (tp_id, sl_id) = attached_leg_ids(order_id);
    let mut live = storage::load_user_algo_orders(context, owner, market_id)?;
    for (kind, trigger_price, leg_id) in [
        (AlgoOrderType::TakeProfitMarket, tp, tp_id),
        (AlgoOrderType::StopMarket, sl, sl_id),
    ] {
        if trigger_price == 0 {
            continue;
        }
        let trigger_up = kind.trigger_up(side);
        // The record `placeAlgoOrder` stores for a reduce-only conditional of this type, plus the
        // two things that make it a leg: the triggers, and the position life it is bound to.
        let leg = Order {
            owner: order.owner,
            market_id,
            side,
            price: 0,
            quantity,
            filled: 0,
            order_type: OrderType::Market,
            tif: TimeInForce::Gtc,
            status: OrderStatus::Open,
            reduce_only: true,
            trigger_price,
            trigger_up,
            close_position: false,
            stp: order.stp,
            position_generation: order.position_generation,
            trail_bps: 0,
            attached: AttachedTpsl { tp, sl, opened: 0 },
        };
        storage::save_order_owned(context, &leg_id, leg)?;
        slots.push(AlgoIndexSlot { trigger_up, trigger_price, order_id: leg_id });
        live.push(leg_id);
        context.log(Log {
            address: PERP_DEX_ADDRESS,
            data: IPerpDex::AlgoOrderPlaced {
                user: owner,
                marketId: market_id,
                algoId: FixedBytes(leg_id),
                side: side as u8,
                orderType: kind as u8,
                triggerPrice: trigger_price,
                price: 0,
                quantity,
                tif: TimeInForce::Gtc as u8,
                clientAlgoId: FixedBytes::default(),
                flags: encode_order_flags(true, order.stp),
            }
            .to_log_data(),
        });
    }
    debug_assert!(
        live.len() <= algo::MAX_ALGO_ORDERS_PER_MARKET,
        "{owner} holds {} conditional orders in market {market_id}: a leg was created that its \
         entry had not reserved",
        live.len()
    );
    storage::save_user_algo_orders(context, owner, market_id, &live)
}

/// `OrderTpslAttached`: the order `order_id` carries `attached`.
pub(super) fn log_tpsl_attached<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
    order_id: &[u8; 32],
    attached: &AttachedTpsl,
) {
    let (tp_id, sl_id) = leg_ids_or_zero(order_id, attached);
    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::OrderTpslAttached {
            user,
            marketId: market_id,
            orderId: FixedBytes(*order_id),
            tpTriggerPrice: attached.tp,
            slTriggerPrice: attached.sl,
            tpAlgoId: tp_id,
            slAlgoId: sl_id,
        }
        .to_log_data(),
    });
}

/// The TP/SL of a live order are `attached` now (`modifyOrder`): an `OrderTpslAttached`, or an
/// `OrderTpslResolved` that says they were [`TpslOutcome::Removed`].
pub(super) fn log_tpsl_changed<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
    order_id: &[u8; 32],
    attached: &AttachedTpsl,
) {
    if attached.is_set() {
        log_tpsl_attached(context, user, market_id, order_id, attached);
    } else {
        log_tpsl_resolved(context, user, market_id, order_id, 0, TpslOutcome::Removed);
    }
}

/// `OrderTpslResolved`: the entry `order_id` has ended, or lost its TP/SL, and this is what became
/// of them. Exactly one after the last `OrderTpslAttached` of an order.
pub(crate) fn log_tpsl_resolved<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
    order_id: &[u8; 32],
    quantity: u64,
    outcome: TpslOutcome,
) {
    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::OrderTpslResolved {
            user,
            marketId: market_id,
            orderId: FixedBytes(*order_id),
            quantity,
            outcome: outcome as u8,
        }
        .to_log_data(),
    });
}

// ── One cancels the other ─────────────────────────────────────────────────────

/// The fired leg `leg` closed `filled`: its live sibling now protects that much less, and is
/// cancelled when nothing is left. A no-op for any other conditional order, and after a fire that
/// closed nothing.
///
/// By QUANTITY, not "cancelled at trigger" as OKX words it: our market child is not retried, so it
/// can stop at the band, at the end of the book or at the touch cap, and the rest would then be
/// left without a stop. It holds whether the fired leg was re-armed for that rest or is spent.
///
/// Runs in the fire's own item, after the child: a fire that faults keeps the sibling as it was. A
/// fire that closed the whole position finds none — the child's match has cancelled it already
/// ([`algo::cancel_dead_conditionals`], reason 11).
pub(super) fn follow_sibling<H: PerpHost>(
    context: &mut H,
    owner: Address,
    market_id: u64,
    leg_id: &[u8; 32],
    leg: &Order,
    filled: u64,
) -> Result<(), PerpError> {
    if filled == 0 || !leg.is_attached_leg() || leg.attached.tp == 0 || leg.attached.sl == 0 {
        return Ok(());
    }
    let sibling_id = attached_leg_sibling(leg_id);
    let Some(mut sibling) =
        storage::load_order(context, &sibling_id)?.filter(Order::is_attached_leg)
    else {
        return Ok(()); // it has ended before
    };
    let left = leg.quantity.saturating_sub(filled);
    if left == 0 {
        return algo::remove_algo_order(
            context,
            owner,
            market_id,
            &sibling_id,
            &sibling,
            CancelReason::OcoSiblingFilled,
        );
    }
    sibling.quantity = left;
    storage::save_order_owned(context, &sibling_id, sibling)?;
    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::AlgoOrderReduced {
            user: owner,
            marketId: market_id,
            algoId: FixedBytes(sibling_id),
            quantity: left,
        }
        .to_log_data(),
    });
    Ok(())
}
