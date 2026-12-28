//! Out-of-band resting-order expiry (band GC), one leg of the deferred sweeps.

use super::*;
use crate::sweep_skip::{record_sweep_skip, skip_log, Skip, SkipKind, SkipLocals};

// ── Out-of-band resting-order expiry (band GC) ─────────────────────────────────

/// Max orders EXPIRED per market and push by [`run_out_of_band_expiry_sweep`].
///
/// **Unit: orders, not levels.** Every unit of cost here is per order — one book detach, one
/// per-user entry removal, one aggregate write, one order delete, one log, and the legs of an entry
/// with TP/SL that had filled (v47) — and a single price level can hold an unbounded number of them,
/// so capping levels would cap nothing.
///
/// **Why a cap at all.** This runs on EVERY oracle update, i.e. every block, inside the transaction
/// that also moves the mark, settles funding and runs the liquidation sweep. Users control the
/// book's depth, and the per-market open-order cap (`MAX_OPEN_ORDERS_PER_MARKET`) bounds one
/// account but not the number of accounts, so the out-of-band prefix is unbounded. If
/// draining it could exceed the block gas limit, `updateIndexPrice` would stop landing — and with it
/// the mark, funding and every liquidation. Cheap housekeeping must never be able to take the price
/// feed down; this is the same reasoning that caps the neighbouring sweeps at
/// [`MAX_SWEEP_ACTIONS_PER_UPDATE`] (of which at most [`MAX_TRIGGER_ACTIONS_PER_UPDATE`] placing
/// trigger fires, plus [`MAX_NOOP_FIRES_PER_UPDATE`] fires that place nothing) and ADL at
/// [`ADL_BUDGET_PER_UPDATE`].
///
/// **Why 64.** It is [`crate::batch::MAX_BATCH_PLACE`] — the number of orders the gas table already
/// accepts one transaction may touch (and each of those may sweep the book, so 64 expiries is
/// strictly less work than one accepted `batchPlaceOrders`). It is also small next to what this
/// selector's budget already contains: 64 cancel-shaped removals are far cheaper than the 50
/// liquidations a call may run (all 50 when no trigger placed an order), so the GC never becomes
/// the dominant term in `updateIndexPrice`.
///
/// **When it is hit:** the sweep STOPS and the rest of the prefix keeps resting, unchanged. It is
/// not lost work — the sweep re-runs on the next oracle update (every block), and every unit of
/// budget permanently removes one order, so a stranded prefix of N orders is fully drained in
/// ⌈N/64⌉ updates. Meanwhile the fill-time band in `match_order` is still the backstop: whatever
/// the GC has not reached yet is unmatchable exactly as before, so lagging is safe by construction
/// and never a correctness question — only a latency one.
pub(super) const MAX_BAND_EXPIRIES_PER_UPDATE: u32 = crate::batch::MAX_BATCH_PLACE as u32;

/// Max orders per SIDE per pass whose expiry FAULTED and was skipped (T4, amendment A5) before
/// [`run_out_of_band_expiry_sweep`] stops walking that side for the pass.
///
/// A skip is an engine fault (a bug or an overflow, never a market condition): the order's
/// cancellation was rolled back by its own checkpoint and the order STAYS resting
/// (`SweepItemSkipped` kind 3). Skips do NOT consume [`MAX_BAND_EXPIRIES_PER_UPDATE`] — that budget
/// is progress, and a skip makes none — so they are bounded on their own, per side: a side whose
/// cap is spent stops, and the OTHER side still runs with the whole remaining budget, so faulting
/// asks cannot starve the bids (or the reverse). The per-pass cost of a stuck side is therefore at
/// most this many checkpoints and events, every pass, until a release fixes the fault.
pub(super) const EXPIRY_SKIPS_PER_SIDE: u32 = 4;

/// Expire the resting orders that a mark move has stranded OUT OF BAND **at the touch**, run
/// synchronously inside an oracle push once the new mark is persisted, or in a drain
/// ([`run_stop_sweeps`]).
///
/// # Which orders, and why only these
///
/// `match_order` applies a fill-time band centred on `market.mark_price`. On the NEAR side of the
/// walk it `continue`s past out-of-band levels; on the far side it `break`s. There is no
/// placement-time band, so a mark move can leave a level sitting AT THE TOUCH, unmatchable,
/// indefinitely. That is not merely dead weight — the level IS `best_bid`/`best_ask`, and three
/// things read the best with no knowledge of the band:
///
/// 1. `ensure_post_only_does_not_cross` rejects a legitimate opposite-side PostOnly order as "would
///    match" against a level that can never fill;
/// 2. `record_mid_price_sample_for_best_quote_change` feeds the best into the price-basis window →
///    `price2` → the mark median, so an unmatchable quote pollutes the mark itself;
/// 3. every match walk re-skips the whole prefix.
///
/// So the scope is exactly the **contiguous near-side prefix**, and nothing else:
///
/// * asks are ASCENDING ⇒ the harmful prefix is the levels **below `mark_lower`** at the FRONT;
/// * bids are DESCENDING ⇒ it is the levels **above `mark_upper`** at the FRONT.
///
/// ⚠️ The FAR ends — asks above `mark_upper`, bids below `mark_lower` — are ordinary deep passive
/// orders that the fill-time band deliberately lets rest ("lets harmless deep passive orders rest").
/// They are not at the touch, they do not distort the crossing test (a PostOnly buy is compared
/// against `best_ask`, so an `best_ask` ABOVE the band can only make it more permissive, never
/// less), and expiring them would mass-kill legitimate liquidity. Both walks therefore `take_while`
/// and stop at the FIRST in-band level.
///
/// A market with the band disabled (`price_band_bps >= 10_000`, e.g. the benches' `1_000_000`
/// struct literals — the ABI has refused such a band since v44 V2a, so only a struct-literal market
/// can hold one) GCs nothing for free: `market_band_bounds` returns `lower = 0` (no ask is below it)
/// and an enormous `upper`, capped at `maxPrice` (no bid is above it: placement refuses one).
/// Likewise `mark == 0` (band inactive) returns `(maxPrice, 0)`. The only bid that can sit
/// above `maxPrice` is one left resting by an `updateMarket` that LOWERED it — it can never fill
/// (no fill executes above `maxPrice`), so it is GC'd like any bid above the band.
///
/// # Placement: BEFORE the liquidation sweep
///
/// Chosen, not incidental. The sweep closes positions through the book with `match_order` centred on
/// this same new mark, so every level this function removes was already unreachable to it — the GC
/// cannot reduce what the sweep can absorb, and cannot flip a book-absorbed close into an
/// insurance-fund or ADL one. What the GC *does* change is the BBO, and running FIRST is what makes
/// that harmless in the direction that matters: nothing in an oracle push before this point touches
/// this market's book (in a price batch, the stops of the markets before it touch only theirs), so
/// the `best_bid`/`best_ask` cache is provably LIVE here, which is precisely the precondition
/// [`crate::trading::remove_from_book_after_cancel`] documents. Running after the sweep would hand
/// this function a cache that had just been rewritten by an arbitrary number of matches and
/// mid-match auto-cancels.
///
/// That variant choice earns something beyond correctness: its invariant check ("a removal beyond
/// the cached best is impossible") is a live assertion of this function's entire scoping claim. We
/// only ever drain the front of a side, so each emptied level's price EQUALS the cached best; if a
/// scoping bug ever made it remove an interior level, the guard fires instead of silently corrupting
/// the BBO cache.
///
/// # One faulted order never fails the tick (T4)
///
/// Each order's expiry is one ITEM of this system loop, run under its OWN checkpoint (owner
/// decisions 2026-11-25). Removal writes from the level detach on, so a `Reject` from inside it —
/// an `[INVARIANT]` of the book or the aggregates, never a market refusal: expiry has none — is an
/// engine fault. The checkpoint is REVERTED (the order, its level, the price index, the BBO cache,
/// the aggregates and the log are exactly as before, so the live-cache precondition below still
/// holds for the next order), the order STAYS resting, and `SweepItemSkipped` (kind 3, the
/// `orderId`, `quarantined = false`, the reason) is emitted after the revert. There is no
/// quarantine and no retry in the pass: it is retried on every pass, at one checkpoint and one event
/// each. An order whose own record does not decode is that order's skip too (with `user` ZERO: the
/// owner is unknown). A `Fatal` (a node-local storage fault) is never caught: the checkpoint is
/// closed and it propagates.
///
/// A skip costs nothing of [`MAX_BAND_EXPIRIES_PER_UPDATE`]; it is bounded per side by
/// [`EXPIRY_SKIPS_PER_SIDE`] instead, after which that side stops for the pass and the other side
/// runs normally. A pass whose only shortfall is skips reports NO deferred work: a drain would only
/// meet the same faults, and a set bit would spin a keeper's `while (drain())`. Every reported
/// deferral therefore removed [`MAX_BAND_EXPIRIES_PER_UPDATE`] orders, so drains converge.
///
/// Accepted degradations, until a release fixes the fault: the faulting orders stay at the front
/// of their side, so (1) the orders stranded BEHIND [`EXPIRY_SKIPS_PER_SIDE`] of them are never
/// reached, and (2) a stranded BEST that keeps faulting keeps feeding the BBO readers listed above
/// — the post-only crossing test, the mid-price sampler, and in from-book mode the book-derived
/// index (`run_update_index_price_from_book` reads the BBO before this sweep), whose EWMA, and
/// with it the mark, is dragged toward the stuck quote. The previous behaviour failed the whole
/// tick instead, which froze the mark rather than moving it. A fallback retry is a possible T4.1.
///
/// # Cost shape
///
/// Removal goes through the single door, `execute_order_cancellation`, so book removal + entry
/// removal + aggregate update stay together, and the aggregates shrink by each entry's FROZEN
/// `assuming_price` via `release_open_order_margin` — never by the limit price. Each expired order
/// costs one checkpoint (T4) on top of its writes; a stale or terminal id costs none.
///
/// Per-order cost is O(1) writes, NOT O(k) blob rewrites, so expiring k orders of one user is not
/// O(k²): `storage::remove_order_entry` edits the resident `VecDeque` IN PLACE and
/// `save_position_reservation_only` sets the aggregates on the resident position struct, with
/// serialization deferred to one write per key at block end. No per-user grouping is needed to get
/// that, which is why the loop is free to run in the deterministic order the event stream wants:
/// price order (ascending asks / descending bids), then FIFO within a level. No hash-map iteration
/// anywhere.
///
/// An entry with TP/SL that had filled also writes its legs (v47): two records, the owner's
/// conditional list, and up to two trigger levels and two price lists, each of those rewritten whole
/// (a level of 10,000 ids takes about 0.2 ms). So at most 128 level rewrites per tick.
pub(super) fn run_out_of_band_expiry_sweep<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    market: &Market,
) -> Result<bool, PerpError> {
    // The fill-time band itself, upper edge at `maxPrice` included: a bid left above a since-lowered
    // `maxPrice` can never fill, so it is a stranded best like any bid above the band.
    let (mark_upper, mark_lower) = crate::math::market_band_bounds(market);
    let mut budget = MAX_BAND_EXPIRIES_PER_UPDATE;
    // T4: faulted expiries skipped so far on the side being walked (`EXPIRY_SKIPS_PER_SIDE`).
    let mut skips_left = EXPIRY_SKIPS_PER_SIDE;

    // Asks ASCEND, so the stranded prefix is the front: everything strictly below the lower edge.
    // Collect the doomed prices FIRST — the removals below mutate the price index in place, so the
    // walk cannot borrow it.
    let doomed_asks: Vec<u64> = storage::load_ask_prices_ref(context, market_id)?
        .iter()
        .copied()
        .take_while(|p| (*p as u128) < mark_lower)
        // Bounded by the BUDGET, not by the prefix length. Without it a mark gap that strands
        // 10_000 levels walks and allocates all 10_000 on EVERY update, forever, to remove 64.
        //
        // ⚠️ This is only EXACT — never under-using the budget — because a price in the index
        // always has at least one LIVE order: `detach_order_from_level` reports `emptied` and
        // `remove_from_book_after_cancel` drops the price on that signal, so a level whose live
        // count reached 0 is gone from the index entirely (its stale ids go with the blob,
        // `decr_level_count` at storage.rs:2251). Each collected level therefore expires >= 1
        // order and consumes >= 1 budget, so `budget` levels is a true upper bound on how many can
        // be useful. If that invariant were ever relaxed — a price left in the index with zero live
        // orders — this `take` would start leaving budget unspent on a stale-heavy prefix.
        //
        // T4: a level may instead end in a SKIP (its emptying order faulted, and stays), which
        // costs a unit of the side's skip cap, not of the budget — so a collected level consumes
        // >= 1 unit of EITHER, and `budget + skips_left` levels is the true bound.
        .take((budget + skips_left) as usize)
        .collect();
    for price in doomed_asks {
        if budget == 0 || skips_left == 0 {
            break;
        }
        expire_level(context, market_id, Side::Sell, price, market, &mut budget, &mut skips_left)?;
    }
    // Remember whether the ASK side exhausted the budget: the bid collect below reads the budget
    // that is left, so a bid prefix that exists but was never collected would otherwise look like
    // "no bid work" at the end.
    let asks_exhausted_budget = budget == 0;
    // Each side has its own skip cap: faulting asks cannot starve the bids.
    skips_left = EXPIRY_SKIPS_PER_SIDE;

    // Bids DESCEND (the index is ascending, walked in reverse), so the stranded prefix is the top:
    // everything strictly above the upper edge.
    let doomed_bids: Vec<u64> = storage::load_bid_prices_ref(context, market_id)?
        .iter()
        .rev()
        .copied()
        .take_while(|p| (*p as u128) > mark_upper)
        // Same bound, and it reads the budget REMAINING after the ask side — so when the asks
        // consumed everything this collects nothing at all rather than materialising a bid prefix
        // the loop below would immediately `break` out of.
        .take(if budget == 0 { 0 } else { (budget + skips_left) as usize })
        .collect();
    for price in doomed_bids {
        if budget == 0 || skips_left == 0 {
            break;
        }
        expire_level(context, market_id, Side::Buy, price, market, &mut budget, &mut skips_left)?;
    }

    // Budget gone ⇒ at least one side was cut short. Conservative in the same direction as the
    // liquidation sweep: a budget spent exactly as the last stranded order went sets this, and the
    // next drain finds nothing and clears the bit.
    //
    // ⚠️ `asks_exhausted_budget` is why this is not just `budget == 0` evaluated once at the end:
    // the ask side can consume everything, leaving the bid prefix uncollected AND the bid loop
    // never entered. Both roads lead to `budget == 0` here, which is the point — but the variable
    // records that the bid side was never even LOOKED at, which is the starvation shape worth
    // keeping visible in the code rather than only in a comment.
    //
    // T4: skips never spend `budget`, so a side stopped by its skip cap reports nothing here —
    // skip-only exhaustion is not deferred work (a drain would meet the same faults) — and every
    // reported deferral removed `MAX_BAND_EXPIRIES_PER_UPDATE` orders.
    Ok(budget == 0 || asks_exhausted_budget)
}

/// Expire the live orders at ONE out-of-band price level, in FIFO order, until `budget` or the side's
/// `skips_left` runs out.
///
/// Stale ids (lazy-queue leftovers whose order record is already deleted, or terminal) cost one
/// order-map probe and **do not consume budget**. That is deliberate: charging them would let a
/// level thick with stale ids burn the whole budget without removing anything, and the next update
/// would re-scan the same prefix forever — the sweep would stop converging. Charging only real
/// expiries makes every unit of budget permanent progress. The scan itself is the same sweep the
/// match walk already performs over these queues, and it is paid at most once per level: draining
/// the level takes its live count to 0, which deletes the blob and its stale ids with it.
///
/// Each live order is one ITEM (T4, see [`run_out_of_band_expiry_sweep`]): its record load and its
/// cancellation are the item, the cancellation under its own checkpoint. A faulted item is rolled
/// back, left resting, reported (`SweepItemSkipped` kind 3) and charged to `skips_left`, never to
/// `budget`.
fn expire_level<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    side: Side,
    price: u64,
    market: &Market,
    budget: &mut u32,
    skips_left: &mut u32,
) -> Result<(), PerpError> {
    // Snapshot the FIFO ids: each removal below mutates this level's blob.
    //
    // ⚠️ NOT bounded by `budget`, deliberately — unlike the price-prefix collects in the caller.
    // Stale and terminal ids are skipped WITHOUT consuming budget (see the doc above), so the
    // number of ids this loop must walk to spend one unit of budget is unbounded by the budget
    // itself. Truncating here to `budget` would silently stop at the first `budget` ids and leave a
    // level whose front is all stale permanently un-drained — the exact non-convergence the
    // free-stale-skip rule exists to prevent.
    let ids: Vec<[u8; 32]> = match side {
        Side::Buy => storage::load_bid_level_arc(context, market_id, price)?
            .ids
            .clone(),
        Side::Sell => storage::load_ask_level_arc(context, market_id, price)?
            .ids
            .clone(),
    };

    for order_id in ids {
        if *budget == 0 || *skips_left == 0 {
            return Ok(());
        }
        // The item starts with the order's own record (amendment A5): one that does not decode is
        // THIS order's skip, not the tick's. The load is write-free, so nothing needs rolling back.
        let order = match storage::load_order(context, &order_id) {
            Ok(Some(order)) => order,
            Ok(None) => continue, // stale id, already gone
            Err(PerpError::Reject(reason)) => {
                // The owner is unknown: the record is what names it.
                skip_expiry(context, Address::ZERO, market_id, order_id, &reason, skips_left);
                continue;
            }
            Err(e) => return Err(e),
        };
        if !matches!(
            order.status,
            OrderStatus::Open | OrderStatus::PartiallyFilled
        ) {
            continue; // terminal but not yet swept
        }
        let user = Address::from(order.owner);
        // ── THE ITEM's writes, under its own checkpoint ──
        let cp = context.checkpoint();
        crate::fault::note_item(Some(SkipKind::BandExpiry));
        // The fault sweeps' forced-skip reference (`crate::fault`): skip THIS order at its start.
        // Always `None` in a node build.
        let r = if crate::fault::take_forced_skip(SkipKind::BandExpiry, user, market_id, order_id)
            .is_some()
        {
            Err(perp_err(crate::fault::FAULT_REASON))
        } else {
            crate::trading::execute_order_cancellation(
                context,
                user,
                market_id,
                order_id,
                order,
                market,
                // Nothing in this call has matched yet (this runs before the liquidation sweep), so
                // the BBO cache is live — and its "no removal beyond the cached best" invariant
                // doubles as an assertion that we only ever drain the front of a side. See the doc
                // comment above. (A skipped item's revert restores the cache with everything else.)
                crate::trading::remove_from_book_after_cancel,
                CancelReason::PriceBandExpiry,
            )
        };
        crate::fault::note_item(None);
        match r {
            Ok(()) => {
                context.checkpoint_commit();
                *budget -= 1;
            }
            Err(PerpError::Reject(reason)) => {
                // FIRST: every write and log of the attempt is gone; the order stays resting.
                context.checkpoint_revert(cp);
                skip_expiry(context, user, market_id, order_id, &reason, skips_left);
            }
            Err(e) => {
                // `Fatal` (a node-local storage fault) and the shell-only variants: never caught.
                context.checkpoint_revert(cp);
                return Err(e);
            }
        }
    }
    Ok(())
}

/// Reports one skipped expiry (after its revert, if it had a checkpoint): the `SweepItemSkipped`
/// row, the node-local record, and one unit of the side's skip cap.
fn skip_expiry<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
    order_id: [u8; 32],
    reason: &str,
    skips_left: &mut u32,
) {
    *skips_left -= 1;
    context.log(skip_log(SkipKind::BandExpiry, user, market_id, order_id, false, reason));
    record_sweep_skip(&Skip {
        kind: SkipKind::BandExpiry,
        user,
        market_id,
        item_id: order_id,
        spent: 0,
        quarantined: false,
        reason,
        locals: SkipLocals::default(),
    });
}
