use super::*;

// ── Cancel helpers ─────────────────────────────────────────────────────────────

/// Atomically executes all four steps of an order cancellation:
/// remove from book → release reserved margin → delete the order record → emit log. An entry with
/// TP/SL then has them resolved (v47, [`resolve_attached`]): its owner's position must be the saved
/// one here, and no `AccountBalanceChanged` / `PositionChanged` pair may be open.
///
/// Every cancel of a single order runs through here, so the invariant "these steps always happen
/// together" is enforced in one place. It needs a live BBO cache
/// ([`remove_from_book_after_cancel`]). The taker's margin cover inside a match has none, and takes
/// its orders out of the book itself ([`remove_from_book_during_match`]).
///
/// `reason` is the attribution stamped on the `OrderCancelled` log. It is a required argument, not
/// a default, precisely because the callers are USER cancels and protocol kills and the event used
/// to be indistinguishable between them.
pub(crate) fn execute_order_cancellation<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
    order_id: [u8; 32],
    order: Order,
    market: &crate::types::Market,
    reason: CancelReason,
) -> Result<(), PerpError> {
    remove_from_book_after_cancel(context, market_id, order.side, order.price, &order_id)?;
    finish_order_cancellation(context, user, market_id, order_id, &order, market, reason)
}

/// All of [`execute_order_cancellation`] but the first step: `order` leaves its owner's side of the
/// books, not its price level.
pub(super) fn finish_order_cancellation<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
    order_id: [u8; 32],
    order: &Order,
    market: &crate::types::Market,
    reason: CancelReason,
) -> Result<(), PerpError> {
    release_open_order_margin(context, user, market_id, order.side, &order_id, market)?;
    // delete-on-terminal: the cancelled/expired order is removed from the map. Its id may linger in
    // the level FIFO (lazy-queue) until a match walk sweeps it; the book removal already decremented
    // the level's live count. The Cancelled/Expired distinction (previously only the saved status;
    // the event has always been OrderCancelled) is dropped with the record — history is disposable,
    // and `reason` below now carries the part of it a client actually needs.
    storage::delete_order(context, &order_id)?;
    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::OrderCancelled {
            user,
            orderId: FixedBytes(order_id),
            marketId: market_id,
            reason: reason as u8,
        }
        .to_log_data(),
    });
    // An entry with TP/SL ends here: its legs are created for what it opened (v47). A no-op for
    // every other order.
    let cleared = reason == CancelReason::MarketCancel;
    resolve_attached(context, user, &order_id, order, cleared)
}

/// Detach `order_id` from its price level: drop it from the level's FIFO queue and,
/// if that empties the level, remove the price from the side's price list. Updates
/// the level queue + price list but does NOT touch the best_bid/best_ask cache.
///
/// Returns `(level_emptied, old_best)` where `old_best` is the side's cached best
/// captured BEFORE any mutation (so callers can decide how to refresh it).
fn detach_order_from_level<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    side: Side,
    price: u64,
    _order_id: &[u8; 32],
) -> Result<(bool, u64), PerpError> {
    // lazy-queue: `order_id` is intentionally NOT removed from the FIFO queue — that O(depth) scan
    // is replaced by an O(1) decrement of the level's LIVE count. The stale id is swept when the
    // next match walk reaches it (load_order → None → skip). When the count hits 0 the level is
    // logically empty: drop the price from the index and clear the (now all-stale) queue in one
    // shot, so single-order-per-level churn (count 1→0 each cancel) never accumulates stale ids.
    // This leans on the order's record being deleted: a caller that keeps it (`modifyOrder`) takes
    // the id out first (`storage::remove_level_id`).
    let (old_best, emptied) = match side {
        Side::Buy => {
            let old_best = storage::load_best_bid(context, market_id)?;
            // decr_level_count clears the FIFO ids when the count hits 0 (blob → delete); we only
            // need to drop the price from the index.
            let emptied = storage::decr_level_count(context, market_id, Side::Buy, price, 1)? == 0;
            if emptied {
                storage::remove_bid_price(context, market_id, price)?;
            }
            (old_best, emptied)
        }
        Side::Sell => {
            let old_best = storage::load_best_ask(context, market_id)?;
            let emptied = storage::decr_level_count(context, market_id, Side::Sell, price, 1)? == 0;
            if emptied {
                storage::remove_ask_price(context, market_id, price)?;
            }
            (old_best, emptied)
        }
    };
    Ok((emptied, old_best))
}

/// Recompute the side's best from its (already-mutated) price list and, if it moved
/// off `old_best`, record a mid-price sample. Shared by both removal entry points.
fn refresh_best_and_sample<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    side: Side,
    old_best: u64,
) -> Result<(), PerpError> {
    match side {
        Side::Buy => {
            let best_bid = storage::refresh_best_bid(context, market_id)?;
            if best_bid != old_best {
                let best_ask = storage::load_best_ask(context, market_id)?;
                record_mid_price_sample_for_best_quote_change(
                    context, market_id, best_bid, best_ask,
                )?;
            }
        }
        Side::Sell => {
            let best_ask = storage::refresh_best_ask(context, market_id)?;
            if best_ask != old_best {
                let best_bid = storage::load_best_bid(context, market_id)?;
                record_mid_price_sample_for_best_quote_change(
                    context, market_id, best_bid, best_ask,
                )?;
            }
        }
    }
    Ok(())
}

/// Remove an order from the book on the **explicit cancel path**, where the
/// best_bid/best_ask cache is live (no matching ran earlier in this call).
///
/// The best only moves when the TOP level empties, which — with a current cache —
/// is provable from `price` vs the cached best, so an interior removal skips the
/// refresh entirely (price-list reload + recompute + cache re-store + best_*_key
/// commitment membership + mid-price sample are all pure waste there). Orientation
/// is side-aware (bids sort DESC, asks ASC):
///   - Buy:  price == best_bid → refresh; price <  best_bid → skip; price >  best_bid → invariant
///   - Sell: price == best_ask → refresh; price >  best_ask → skip; price <  best_ask → invariant
/// A removal "beyond" the cached best is impossible with a live cache, so it trips
/// an invariant error (guards against a stale cache reaching this path).
pub(crate) fn remove_from_book_after_cancel<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    side: Side,
    price: u64,
    order_id: &[u8; 32],
) -> Result<(), PerpError> {
    let (emptied, old_best) = detach_order_from_level(context, market_id, side, price, order_id)?;
    if !emptied {
        return Ok(());
    }
    let top_emptied = match side {
        Side::Buy => {
            if price > old_best {
                return Err(perp_invariant_err(format!(
                    "cancel: bid level {price} above cached best_bid {old_best} \
                     (stale BBO cache on the cancel path?)"
                )));
            }
            price == old_best
        }
        Side::Sell => {
            if old_best == 0 || price < old_best {
                return Err(perp_invariant_err(format!(
                    "cancel: ask level {price} below cached best_ask {old_best} \
                     (stale BBO cache on the cancel path?)"
                )));
            }
            price == old_best
        }
    };
    if top_emptied {
        refresh_best_and_sample(context, market_id, side, old_best)?;
    }
    Ok(())
}

/// Remove an order from the book on the **mid-matching auto-cancel path** (maker
/// deficit / taker margin-cover inside match_order's sweep), where the
/// best_bid/best_ask cache is deliberately stale — match_order defers its single
/// refresh to after the sweep. The price-vs-cache test is untrustworthy here, so
/// always recompute the best from the price list to keep the cached value correct.
pub(super) fn remove_from_book_during_match<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    side: Side,
    price: u64,
    order_id: &[u8; 32],
) -> Result<(), PerpError> {
    let (emptied, old_best) = detach_order_from_level(context, market_id, side, price, order_id)?;
    if emptied {
        refresh_best_and_sample(context, market_id, side, old_best)?;
    }
    Ok(())
}

/// Detach a cancelled order from the owner's per-market entry list and shrink the maintained
/// per-side aggregates by exactly its contribution.
///
/// ⚠️ The name is one level above the mechanics, deliberately: what this function TOUCHES is
/// `Bid`/`Ask` (`total_buy_notional` / `total_sell_notional` and their qty siblings). `ooIM` is
/// DERIVED from those downstream and is never stored, so nothing here reads or writes it — the
/// open-order margin falls as a *consequence*.
///
/// And "release" does not mean money moves. It never does here: there is no escrow, so a cancel
/// moves **no money at all** (the placement side has no `reserve_*` counterpart either — it is two
/// inline `checked_add`s). Lowering `Bid`/`Ask` lowers this market's derived `ooIM` and therefore
/// RAISES the account's available balance — the same effect a refund would have, with nothing
/// changing hands. Do not reintroduce a wallet credit here.
///
/// The function exists as one place because the invariant worth enforcing is that book removal,
/// entry removal and the aggregate update **always happen together**.
pub(super) fn release_open_order_margin<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
    side: Side,
    order_id: &[u8; 32],
    market: &crate::types::Market,
) -> Result<(), PerpError> {
    let mut pos = storage::load_position(context, user, market_id)?;
    let (bd, pd) = (market.base_decimals, market.price_decimals);

    // #B: the cancelled order's price (O(1) warm load) lets locate_order_entry_by_price binary-search
    // to it (O(log n)) instead of an O(n) id scan over the account's list.
    let price = storage::load_order_ref(context, order_id)?
        .map(|o| o.price)
        .ok_or_else(|| perp_invariant_err("cancel: order missing for price lookup"))?;

    // Real removal FIRST (in-place on a warm list / one materialize on a cold first-touch) — returns
    // the cancelled entry (or raises the not-found invariant). Only
    // the cancelled side's key is written. Cancel has no reject, so this is a pure apply.
    let cancelled_entry = match side {
        Side::Buy => storage::remove_order_entry(context, Side::Buy, user, market_id, &|list| {
            locate_order_entry_by_price(list, order_id, price, true, "buy")
        })?,
        Side::Sell => storage::remove_order_entry(context, Side::Sell, user, market_id, &|list| {
            locate_order_entry_by_price(list, order_id, price, false, "sell")
        })?,
    };

    // Subtract exactly the per-order-floored term this entry contributed — at its FROZEN
    // `assuming_price`, the same basis placement added, so the aggregate stays byte-identical to a
    // fresh fold over the remaining list (asserted below in debug). Using the limit price here would
    // leave a marked-up sell's uplift stranded in the aggregate forever.
    // Post-write (the entry is already removed), so an `[INVARIANT]` like the in-match cancel's.
    let entry_notional = cancelled_entry
        .margin_notional(bd, pd)
        .map_err(|_| entry_notional_invariant())?;
    remove_entry_from_side_aggregates(&mut pos, side, cancelled_entry.amount, entry_notional)?;
    #[cfg(debug_assertions)]
    {
        let buy_ref = storage::load_buy_orders_ref(context, user, market_id)?;
        let sell_ref = storage::load_sell_orders_ref(context, user, market_id)?;
        debug_assert_totals(
            entries_iter(&buy_ref),
            entries_iter(&sell_ref),
            &pos,
            bd,
            pd,
        );
    }
    // Aggregates-only write (`pos.amount` is untouched here — the whole function only shrinks
    // `Bid`/`Ask`), so this takes the reservation-only route rather than `save_position`. Two
    // consequences, both wanted: `save_position`'s `amount` zero-crossing hooks are skipped as dead
    // work, and — the reason it matters here — a pure CANCEL does not mark the user for an
    // `AccountBalanceChanged` snapshot. A cancel moves no money and no position state, which is
    // exactly Binance's measured behaviour ("Unfilled orders or cancelled orders will not make the
    // event `ACCOUNT_UPDATE` pushed"); see `storage::mark_account_snapshot_dirty`.
    storage::save_position_reservation_only(
        context,
        user,
        market_id,
        storage::SideAggregates::of(&pos),
    )?;
    Ok(())
}

/// Shrink one side's `(Σ qty, Σ notional)` aggregate by a departing entry's contribution.
/// An underflow means the aggregate and the list have desynchronised — an invariant break, not a
/// user-facing reject.
pub(super) fn remove_entry_from_side_aggregates(
    pos: &mut crate::types::PerpPosition,
    side: Side,
    amount: u64,
    notional: u64,
) -> Result<(), PerpError> {
    let (qty_field, notional_field, label) = match side {
        Side::Buy => (&mut pos.total_buy_qty, &mut pos.total_buy_notional, "buy"),
        Side::Sell => (
            &mut pos.total_sell_qty,
            &mut pos.total_sell_notional,
            "sell",
        ),
    };
    *qty_field = qty_field
        .checked_sub(amount)
        .ok_or_else(|| perp_invariant_err(format!("cancel: total {label} qty underflow")))?;
    *notional_field = notional_field
        .checked_sub(notional)
        .ok_or_else(|| perp_invariant_err(format!("cancel: total {label} notional underflow")))?;
    Ok(())
}

/// PURE core of [`release_open_order_margin`] (validate-then-apply, #23 tranche-4): removes the
/// entry from the working-copy list and shrinks the per-side aggregates — over in-memory copies
/// only, NO storage access. The match compute phase runs this to simulate the taker's LIFO
/// cover-cancels (and plan them) before any write.
///
/// Moves no money (there is no escrow to release); its effect on affordability is entirely via the
/// smaller `Bid`/`Ask` it leaves behind. The book entry's `amount` is the authoritative remaining
/// quantity (kept current by `reduce_order_entry_core`); the order's `filled` can lag it during the
/// same matching round, so the aggregate is shrunk by the entry, not by `order.quantity - filled`.
///
/// `price` is the order's LIMIT price (the list's sort key — never the frozen `assuming_price`). Every
/// caller has it in hand (the cover loop reads it off the entry it picked, an in-match maker cancel
/// off the loaded maker `Order`), so the entry is found by binary search to its price run, O(log n),
/// rather than by an O(n) id scan of the account's whole list.
pub(super) fn release_open_order_margin_core(
    pos: &mut crate::types::PerpPosition,
    buy_entries: &mut std::collections::VecDeque<OrderEntry>,
    sell_entries: &mut std::collections::VecDeque<OrderEntry>,
    side: Side,
    order_id: &[u8; 32],
    price: u64,
    market: &crate::types::Market,
) -> Result<(), PerpError> {
    let removed = match side {
        Side::Buy => remove_order_entry_by_price(buy_entries, order_id, price, true, "buy")?,
        Side::Sell => remove_order_entry_by_price(sell_entries, order_id, price, false, "sell")?,
    };
    // An `[INVARIANT]`, never an arithmetic refusal (T2, decision 3): the entry's term is one summand
    // of the `u64` side aggregate it is about to leave, so it cannot fail on a consistent list. A
    // fault here is a corrupt list and fails the match, the T5 class — and the in-match cancel of a
    // maker the walk refused stays free of any refusal of its own.
    let notional = removed
        .margin_notional(market.base_decimals, market.price_decimals)
        .map_err(|_| entry_notional_invariant())?;
    remove_entry_from_side_aggregates(pos, side, removed.amount, notional)
}

/// The `[INVARIANT]` a resting entry's `margin_notional` raises on a cancel path: the entry is one
/// summand of its side's `u64` aggregate, so its own term always fits on a consistent list.
fn entry_notional_invariant() -> PerpError {
    perp_invariant_err(
        "cancel: a resting entry's margin notional does not fit u64 (its side aggregate holds it)",
    )
}

/// [`crate::trading::reduce_only::restore`] on `side`, replayed on in-memory copies: evicts from
/// the copies
/// exactly the entries the real pass would cancel against `pos`, shrinking `pos`'s aggregates by
/// each, and returns whether it evicted anything. NO storage access.
///
/// It is how an admission decision sees the state its own acceptance leaves. The real pass runs
/// AFTER the decision (behind the write barrier), and every order it evicts there is an order that
/// can no longer reduce — on Binance such an order carries no open-order margin and is expired, so
/// an order whose acceptance kills it must not be charged for it. Callers:
/// * `settlement::post_flush_snapshot` — the match flush's pass on the taker
///   (`ReduceOnlyPositionShrank` / `ReduceOnlyWouldOpen`), replayed before the fills gate, the
///   cover simulation and the [`settlement::RestBasis`] are measured;
/// * [`rest_in_book`] — the overtake pass a NORMAL order's rest triggers (`ReduceOnlyOvertaken`).
///
/// The decision is the real pass's own ([`crate::trading::reduce_only::next_eviction`]) and the
/// removal is
/// the cover simulation's ([`release_open_order_margin_core`]), so neither can drift from what the
/// barrier then writes; the debug assertions after the barrier hold the two to account.
pub(super) fn replay_reduce_only_restore(
    pos: &mut crate::types::PerpPosition,
    buy_entries: &mut std::collections::VecDeque<OrderEntry>,
    sell_entries: &mut std::collections::VecDeque<OrderEntry>,
    side: Side,
    market: &crate::types::Market,
) -> Result<bool, PerpError> {
    let mut evicted = false;
    loop {
        let list = match side {
            Side::Buy => &*buy_entries,
            Side::Sell => &*sell_entries,
        };
        let Some(eviction) = crate::trading::reduce_only::next_eviction(pos, list, side) else {
            return Ok(evicted);
        };
        let victim = eviction.entry;
        release_open_order_margin_core(
            pos,
            buy_entries,
            sell_entries,
            side,
            &victim.order_id,
            victim.price,
            market,
        )?;
        evicted = true;
    }
}

/// The owner's `side` list off the STORE, only when it holds a reduce-only entry — the store-path
/// twin of `settlement::RestBasis::own_side_list`, for a rest no match touched. A `_ref` read of
/// the list PHASE 2 inserts into anyway; cloned only when there is something to overtake.
pub(super) fn stored_side_list_with_reduce_only<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
    side: Side,
) -> Result<Option<std::collections::VecDeque<OrderEntry>>, PerpError> {
    let list = match side {
        Side::Buy => storage::load_buy_orders_ref(context, user, market_id)?,
        Side::Sell => storage::load_sell_orders_ref(context, user, market_id)?,
    };
    Ok(list.iter().any(|e| e.reduce_only).then(|| (*list).clone()))
}

#[cfg(test)]
mod cancel_invariant_tests {
    use super::release_open_order_margin_core;
    use crate::types::{MarginTiers, Market, OrderEntry, PerpPosition, Side};
    use crate::PerpError;
    use std::collections::VecDeque;

    /// **T2 (decision 3, spec item 6, H8): the cancel path has no arithmetic refusal.** A resting
    /// entry's `margin_notional` is one summand of its side's `u64` aggregate, so it cannot fail on
    /// a consistent list; a planted entry whose frozen basis cannot be valued (`assuming_price`
    /// `u64::MAX` on `1e9`) is a CORRUPT list, and the in-match cancel (a refused maker's, a
    /// liquidation book leg's, the taker's cover simulation) fails as an `[INVARIANT]` — batch
    /// reason 254, never the item's own 253 overflow that T4's Reject arms would treat as a
    /// refusal. The aggregates are not touched.
    #[test]
    fn a_corrupt_entry_on_the_in_match_cancel_is_an_invariant() {
        let market = Market {
            market_id: 1,
            base_decimals: 0,
            price_decimals: 0,
            tick_size: 1,
            step_size: 1,
            min_quantity: 1,
            max_quantity: u64::MAX,
            max_price: 1_000_000,
            price_update_interval: 15,
            status: 0,
            funding_interval: 0,
            interest_rate: 0,
            liquidation_fee_rate_bps: 0,
            price_band_bps: 0,
            mark_price: 1,
            tiers: MarginTiers::default(),
            basis_mode: 0,
            deferred_work: 0,
            cumulative_funding_index: 0,
            maker_fee_ppm: 0,
            taker_fee_ppm: 0,
            min_notional: 0,
            mark_ts: 0,
        };
        let id = [7u8; 32];
        let entry = OrderEntry {
            order_id: id,
            price: 1,
            amount: 1_000_000_000,
            maker_fee_ppm: 0,
            assuming_price: u64::MAX,
            reduce_only: false,
            stp: Default::default(),
            attached_legs: 0,
        };
        let mut pos = PerpPosition {
            total_buy_qty: 1_000_000_000,
            total_buy_notional: u64::MAX,
            ..PerpPosition::default()
        };
        let before = pos.clone();
        let mut buys = VecDeque::from([entry]);
        let mut sells = VecDeque::new();
        let err = release_open_order_margin_core(
            &mut pos, &mut buys, &mut sells, Side::Buy, &id, 1, &market,
        )
        .unwrap_err();
        let PerpError::Reject(msg) = &err else { panic!("{err:?}") };
        assert_eq!(
            msg,
            "[INVARIANT] cancel: a resting entry's margin notional does not fit u64 (its side \
             aggregate holds it)"
        );
        assert!(!err.is_overflow());
        assert_eq!(pos, before, "the aggregates are not touched");
    }
}
