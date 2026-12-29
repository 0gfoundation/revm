//! `modifyOrder` / `modifyOrderSigned` (v47, `docs/perpdex-v47-modify-order-spec.md`): change the
//! price, the total quantity or the TP/SL of ONE resting order, which stays the same order — same
//! id, same fill history, same TP/SL state. (`trading::modify` is the older call over lists, where
//! a moved order is a new one.)
//!
//! One of three things happens, decided by what has filled when the call runs:
//!
//! ```text
//! new total <= filled          the order ends, as by its owner's cancel            end_order
//! only the TP/SL change        its record and book entry change, its place stays   change_tpsl
//! otherwise                    it leaves the book and is placed again              move_order
//! ```
//!
//! # Moving an order
//!
//! The order is taken out of its level, its owner's list and the side totals; then the ordinary
//! placement ([`place_order_core`], [`PlacementOrigin::Modified`]) runs for the part it has not
//! filled. So the margin and the slots it held are free for itself, and every rule of a placement
//! holds without a second copy of it. Two things are its own:
//!
//! * **The id leaves the old level's FIFO at once** (`storage::remove_level_id`). A cancel leaves it
//!   there, dead because the record is gone; this record lives on.
//! * **A refusal comes after writes.** The placement refuses before ITS first write, but the order
//!   has been taken out by then. The call shell rolls the whole call back, as every failed one, so
//!   the order is exactly as it was, its place in the queue included. The shell also counts what
//!   it rolls back, because elsewhere that means a path refused too late; so these writes, and
//!   only these, are declared to it ([`take_out_and_place`]).

use super::*;
use crate::interface::IPerpDex::{modifyOrderCall, modifyOrderSignedCall};
use crate::interface::{MODIFY_TPSL_SET_SL, MODIFY_TPSL_SET_TP};
use crate::types::{ApiKey, Market};

/// A reduce-only order whose admission would leave it smaller than both what it asks for and what
/// it had left. A new order is truncated silently; this one would lose quantity it already holds.
const MODIFY_REDUCE_ONLY_REJECT: &str =
    "modifyOrder: reduce-only capacity is smaller than the order";

/// Self-trade prevention would end the order at its owner's own one, with nothing filled.
pub(super) const MODIFY_OWN_ORDER_REJECT: &str =
    "modifyOrder: the order would meet your own order";

// ── Entry points ──────────────────────────────────────────────────────────────

/// `modifyOrder(bytes32 orderId, uint64 price, uint64 totalQuantity, uint8 tpslMode, uint64
/// tpTriggerPrice, uint64 slTriggerPrice)` — see the module docs and the ABI.
pub fn run_modify_order<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = modifyOrderCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("modifyOrder: invalid calldata"))?;
    let terms = Terms::decode(
        args.price,
        args.totalQuantity,
        args.tpslMode,
        args.tpTriggerPrice,
        args.slTriggerPrice,
    )?;
    modify_order_core(context, caller, &args.orderId.0, terms, None)
}

/// `modifyOrderSigned(address account, …modifyOrder's arguments, uint64 timestamp, uint64
/// recvWindow, uint8 keyId, bytes signature)` — [`run_modify_order`] for `account`. The arguments
/// are judged before the key; every refusal from the target on comes after the burn.
pub fn run_modify_order_signed<H: PerpHost>(
    input_bytes: &[u8],
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = modifyOrderSignedCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("modifyOrderSigned: invalid calldata"))?;
    let terms = Terms::decode(
        args.price,
        args.totalQuantity,
        args.tpslMode,
        args.tpTriggerPrice,
        args.slTriggerPrice,
    )?;

    // Canonical fixed-layout message; the array literal and the closing assert carry the length.
    //   "perpdex_v1_single_modify" || chainId(8) || account(20) || orderId(32) || price(8)
    //   || totalQuantity(8) || tpslMode(1) || tpTriggerPrice(8) || slTriggerPrice(8)
    //   || timestamp(8) || recvWindow(8) || keyId(1)
    // (`perpdex_v1_modify…` is `modifyOrdersSigned`'s, and no signed prefix may start another.)
    let mut msg = [0u8; 134];
    let mut c = write_signed_header(&mut msg, b"perpdex_v1_single_modify", context.chain_id());
    c = put(&mut msg, c, args.account.as_slice());
    c = put(&mut msg, c, args.orderId.as_slice());
    c = put(&mut msg, c, &args.price.to_be_bytes());
    c = put(&mut msg, c, &args.totalQuantity.to_be_bytes());
    c = put(&mut msg, c, &[args.tpslMode]);
    c = put(&mut msg, c, &args.tpTriggerPrice.to_be_bytes());
    c = put(&mut msg, c, &args.slTriggerPrice.to_be_bytes());
    c = put(&mut msg, c, &args.timestamp.to_be_bytes());
    c = put(&mut msg, c, &args.recvWindow.to_be_bytes());
    c = put(&mut msg, c, &[args.keyId]);
    debug_assert_eq!(c, msg.len(), "modifyOrderSigned message layout");

    let api_key = authenticate_and_burn(
        context,
        "modifyOrderSigned",
        args.account,
        args.keyId,
        args.timestamp,
        args.recvWindow,
        &msg,
        &args.signature,
    )?;
    modify_order_core(context, args.account, &args.orderId.0, terms, Some(&api_key))
}

/// What a call asks for, once its arguments have been judged by themselves.
#[derive(Clone, Copy)]
struct Terms {
    price: u64,
    total: u64,
    /// The new take-profit trigger, 0 = none; `None` keeps the order's own.
    tp: Option<u64>,
    /// The same for the stop-loss.
    sl: Option<u64>,
}

impl Terms {
    /// The refusals that need no state, with one text for both selectors.
    fn decode(price: u64, total: u64, tpsl_mode: u8, tp: u64, sl: u64) -> Result<Self, PerpError> {
        if total == 0 {
            return Err(perp_err("modifyOrder: totalQuantity must be > 0"));
        }
        if tpsl_mode & !(MODIFY_TPSL_SET_TP | MODIFY_TPSL_SET_SL) != 0 {
            return Err(perp_err("modifyOrder: invalid tpslMode"));
        }
        let (set_tp, set_sl) =
            (tpsl_mode & MODIFY_TPSL_SET_TP != 0, tpsl_mode & MODIFY_TPSL_SET_SL != 0);
        if (!set_tp && tp != 0) || (!set_sl && sl != 0) {
            return Err(perp_err("modifyOrder: a trigger price needs its tpslMode bit"));
        }
        Ok(Self { price, total, tp: set_tp.then_some(tp), sl: set_sl.then_some(sl) })
    }
}

// ── The core ──────────────────────────────────────────────────────────────────

/// Both selectors after their preamble. `key` is the signing key, whose market scope binds the
/// target.
fn modify_order_core<H: PerpHost>(
    context: &mut H,
    account: Address,
    order_id: &[u8; 32],
    terms: Terms,
    key: Option<&ApiKey>,
) -> Result<Bytes, PerpError> {
    let (mut order, market) = load_target(context, account, order_id)?;
    if let Some(key) = key {
        refuse_unless_key_permits_market(key, order.market_id, "modifyOrder")?;
    }

    // From here on `order` carries its new TP/SL. Without any it counts nothing, as if it had been
    // placed without: a trigger added later covers only what it opens from then on.
    let before = order.attached;
    order.attached.tp = terms.tp.unwrap_or(before.tp);
    order.attached.sl = terms.sl.unwrap_or(before.sl);
    if !order.attached.is_set() {
        order.attached = AttachedTpsl::default();
        order.position_generation = 0;
    }
    let tpsl_changed = (order.attached.tp, order.attached.sl) != (before.tp, before.sl);

    if terms.total <= order.filled {
        end_order(context, account, order_id, order, before, terms, &market)?;
    } else if terms.price != order.price || terms.total != order.quantity {
        move_order(context, account, order_id, MovedOrder { order, tpsl_changed }, terms, &market)?;
    } else if tpsl_changed {
        change_tpsl(context, account, order_id, order, before, &market)?;
    } else {
        return Err(perp_err("modifyOrder: nothing to change"));
    }
    Ok(Bytes::new())
}

/// The order to modify, and its market: `account`'s live BOOK order. The mirror of
/// [`check_cancellable`], where the reason an untriggered conditional is no target is given.
fn load_target<H: PerpHost>(
    context: &mut H,
    account: Address,
    order_id: &[u8; 32],
) -> Result<(Order, std::sync::Arc<Market>), PerpError> {
    let order = storage::load_order(context, order_id)?
        .ok_or_else(|| perp_err("modifyOrder: order not found"))?;
    if order.owner != account.0 .0 {
        return Err(perp_err("modifyOrder: not owner"));
    }
    if order.trigger_price != 0 || order.status.is_terminal() {
        return Err(perp_err("modifyOrder: order not modifiable"));
    }
    let market = storage::load_market_ref(context, order.market_id)?
        .ok_or_else(|| perp_err("modifyOrder: unknown market"))?;
    Ok((order, market))
}

/// The new total is not more than what has filled: the order ends, exactly as by `cancelOrder` —
/// accepted under every trading status, and its TP/SL become conditional orders for what it opened.
/// The new price plays no part.
fn end_order<H: PerpHost>(
    context: &mut H,
    account: Address,
    order_id: &[u8; 32],
    order: Order,
    before: AttachedTpsl,
    terms: Terms,
    market: &Market,
) -> Result<(), PerpError> {
    let set = TpslTriggers { tp: terms.tp.unwrap_or(0), sl: terms.sl.unwrap_or(0) };
    check_triggers_at_end(context, account, market, &order, set, &before)?;
    if (order.attached.tp, order.attached.sl) != (before.tp, before.sl) {
        log_tpsl_changed(context, account, order.market_id, order_id, &order.attached);
    }
    execute_order_cancellation(
        context,
        account,
        order.market_id,
        *order_id,
        order,
        market,
        // No matching ran in this call, so the BBO cache is live.
        remove_from_book_after_cancel,
        CancelReason::User,
    )
}

/// Only the TP/SL change: on the order's record, and on its book entry the mirror the caps and
/// cancel-all read. Nothing the matcher reads moves, so the order keeps its place.
fn change_tpsl<H: PerpHost>(
    context: &mut H,
    account: Address,
    order_id: &[u8; 32],
    order: Order,
    before: AttachedTpsl,
    market: &Market,
) -> Result<(), PerpError> {
    if storage::effective_trading_status(context, market)?.is_halted() {
        return Err(perp_err("modifyOrder: market halted"));
    }
    let AttachedTpsl { tp, sl, .. } = order.attached;
    let legs = order.attached.legs();
    if order.attached.is_set() {
        check_triggers(
            context,
            market,
            order.side,
            OrderKind::Limit(order.tif),
            order.price,
            order.reduce_only,
            TpslTriggers { tp, sl },
        )?;
        storage::ensure_tpsl_capacity(
            context,
            account,
            order.market_id,
            legs.count_ones() as usize,
            true,
            Some(before.legs().count_ones() as usize),
        )?;
    }
    // ── every refusal has passed ──
    if legs != before.legs() {
        set_entry_legs(context, account, order_id, &order, legs)?;
    }
    log_tpsl_changed(context, account, order.market_id, order_id, &order.attached);
    storage::save_order_owned(context, order_id, order)
}

/// Writes `legs` on the book entry of `order` ([`OrderEntry::attached_legs`]).
fn set_entry_legs<H: PerpHost>(
    context: &mut H,
    account: Address,
    order_id: &[u8; 32],
    order: &Order,
    legs: u8,
) -> Result<(), PerpError> {
    let buy = order.side == Side::Buy;
    let mut entries = if buy {
        storage::load_buy_orders(context, account, order.market_id)?
    } else {
        storage::load_sell_orders(context, account, order.market_id)?
    };
    let at = find_entry_by_price_id(&entries, order_id, order.price, buy)
        .ok_or_else(|| perp_invariant_err("modifyOrder: a live order has no book entry"))?;
    entries[at].attached_legs = legs;
    if buy {
        storage::save_buy_orders(context, account, order.market_id, &entries)
    } else {
        storage::save_sell_orders(context, account, order.market_id, &entries)
    }
}

// ── Moving an order ───────────────────────────────────────────────────────────

/// An order out of the book that is placed again as the same order: what
/// [`PlacementOrigin::Modified`] carries.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct MovedOrder {
    /// As it rested — its old price and total, what it has filled — with its new TP/SL.
    pub(super) order: Order,
    tpsl_changed: bool,
}

/// What an `OrderModified` says beyond the placement it stands for ([`PendingOrderPlaced`]).
#[derive(Clone, Copy)]
pub(super) struct ModifiedRow {
    /// What the order had filled before this call.
    filled: u64,
    /// The TP/SL event follows.
    tpsl_changed: bool,
}

impl MovedOrder {
    /// Reduce-only admission accepted `accepted` of the `rest` this order wants to place. Room for
    /// less than the order wanted is as good as for a new one, as long as it keeps what it had
    /// left. (So an order that already has all the room there is may ask for more: it gets what it
    /// had, at the back of the queue.)
    pub(super) fn refuse_if_cut(&self, rest: u64, accepted: u64) -> Result<(), PerpError> {
        let unfilled = self.order.quantity - self.order.filled;
        if accepted < rest.min(unfilled) {
            return Err(perp_err(MODIFY_REDUCE_ONLY_REJECT));
        }
        Ok(())
    }

    /// Makes `placed`, built as a new order for the part to place, this order: what it has filled
    /// and opened is carried over, and its quantity is the total. `pending` becomes its
    /// `OrderModified`.
    pub(super) fn carry_over(&self, placed: &mut Order, pending: &mut PendingOrderPlaced) {
        let before = &self.order;
        placed.quantity += before.filled;
        placed.filled = before.filled;
        placed.status = before.status;
        placed.attached.opened = before.attached.opened;
        placed.position_generation = before.position_generation;
        pending.quantity = placed.quantity;
        pending.modified =
            Some(ModifiedRow { filled: before.filled, tpsl_changed: self.tpsl_changed });
    }
}

/// `OrderModified`, then the TP/SL event if they changed: what a moved order logs where a new one
/// logs `OrderPlaced`.
pub(super) fn log_modified<H: PerpHost>(
    context: &mut H,
    p: &PendingOrderPlaced,
    row: ModifiedRow,
) {
    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::OrderModified {
            user: p.user,
            marketId: p.market_id,
            orderId: FixedBytes(p.order_id),
            price: p.price,
            quantity: p.quantity,
            filledQuantity: row.filled,
        }
        .to_log_data(),
    });
    if row.tpsl_changed {
        log_tpsl_changed(context, p.user, p.market_id, &p.order_id, &p.attached);
    }
}

/// The price or the total changes: the order leaves its place and is placed again. The mid is
/// sampled once, from the book the call leaves, never from the one without the order
/// (`modifyOrders` does the same).
fn move_order<H: PerpHost>(
    context: &mut H,
    account: Address,
    order_id: &[u8; 32],
    moved: MovedOrder,
    terms: Terms,
    market: &Market,
) -> Result<(), PerpError> {
    storage::begin_deferred_mid_samples(context);
    let placed = take_out_and_place(context, account, order_id, &moved, terms, market);
    // Closed on every exit, so nothing after can be deferred by mistake.
    let noted = storage::take_deferred_mid_samples(context);
    placed?;
    crate::risk::record_deferred_mid_samples(context, &noted)
}

/// Takes the order out of the book, then places it under its new terms.
///
/// A refusal of the placement leaves the taking-out to the shell's rollback and declares its
/// writes, on three conditions, all exact: the taking-out succeeded, the placement refused (a
/// `Reject`, not an `[INVARIANT]`), and it had written nothing itself. Anything else — a fault while
/// the order is taken out, a placement that wrote before it refused — is not declared, and the
/// shell reports it as it does in every other selector.
fn take_out_and_place<H: PerpHost>(
    context: &mut H,
    account: Address,
    order_id: &[u8; 32],
    moved: &MovedOrder,
    terms: Terms,
    market: &Market,
) -> Result<(), PerpError> {
    let order = &moved.order;
    let untouched = context.perp_write_count();
    take_out_of_book(context, account, order_id, order, market)?;
    let taken_out = context.perp_write_count();

    let tpsl = order
        .attached
        .is_set()
        .then_some(TpslTriggers { tp: order.attached.tp, sl: order.attached.sl });
    let placed = place_order_core(
        account,
        *order_id,
        order.market_id,
        order.side as u8,
        terms.price,
        terms.total,
        order.order_type as u8,
        order.tif as u8,
        // Never stored, so not known here: `OrderRested` reports 0.
        [0u8; 16],
        OrderFlags::of(order).encode(),
        tpsl,
        PlacementOrigin::Modified(moved),
        TouchBudget::SINGLE,
        &mut 0,
        context,
    );
    if let Err(e) = &placed {
        let refused = matches!(e, PerpError::Reject(_)) && !e.is_invariant();
        if refused && context.perp_write_count() == taken_out {
            storage::declare_rollback(context, taken_out - untouched);
        }
    }
    placed.map(|_| ())
}

/// Takes a live order out of its level, its owner's list and the side totals, like a cancel, but
/// for good: its id leaves the FIFO too. Its record stays, for the placement to overwrite or
/// delete; until then nothing leads to it.
fn take_out_of_book<H: PerpHost>(
    context: &mut H,
    account: Address,
    order_id: &[u8; 32],
    order: &Order,
    market: &Market,
) -> Result<(), PerpError> {
    let (market_id, side, price) = (order.market_id, order.side, order.price);
    storage::remove_level_id(context, market_id, side, price, order_id)?;
    // No matching ran in this call, so the BBO cache is live.
    remove_from_book_after_cancel(context, market_id, side, price, order_id)?;
    release_open_order_margin(context, account, market_id, side, order_id, market)
}
