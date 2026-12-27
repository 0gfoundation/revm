//! v44 V5b — the market-wide cancel (`docs/perpdex-v44-spec.md` §2.8 Q40–Q49, §5.8, §6.8; owner
//! decisions 2026-12-13 「5.都做吧」 and Q41 「1. 同意」).
//!
//! `cancelMarketOrders(marketId)`: the admin, or the guardian when one is set, cancels every order
//! of a market whose EFFECTIVE trading status is HALTED — book orders on both sides, fixed
//! conditionals, and pending, active and re-armed trailing stops — at most
//! [`MAX_MARKET_CANCEL_PER_CALL`] per call, with no stored cursor. Every order goes with
//! `CancelReason::MarketCancel` (13). The operator repeats the call until it returns `done`; the
//! call that finds the market drained also clears its price2 basis state (Q47), so the first push
//! after the resume publishes price2 = index rather than a stale one-sided quote.
//!
//! # Why it converges (and never loops)
//!
//! While halted nothing can be placed, so repeated calls run out of orders. One thing still adds
//! some (v47): an owner's own cancel of a part-filled entry with TP/SL creates its legs, at most two
//! per entry and only once. The walk takes the book before the conditionals, so the repeated calls
//! clear them too, and after `done` no entry is left that could create one.
//!
//! Every LIVE removal costs one unit of the budget; a stale id costs nothing but is dropped (in a
//! book FIFO, the level the walk stops in is trimmed to start at its next live id, so no dead id is
//! read twice). The price indexes list only live levels (the band-GC invariant), so each call
//! re-finds the remaining work from the far end. Anything that would break that — a book id whose
//! record is not resting there (Q49), a fixed-index entry naming another trigger (Q46), a trailing
//! head the structure cannot reach (Q48), a level whose live count outlives its ids, a listed
//! trigger price with no id behind it — is `[INVARIANT]`, and the whole call reverts (Q45): a
//! corrupt market must be seen, not skipped, and it can neither hang the call nor make `done`
//! unreachable silently.

use super::*;
use crate::interface::IPerpDex::{cancelMarketOrdersCall, cancelMarketOrdersReturn};
use crate::trading::algo::{retire_algo_order, trailing};

/// LIVE removals one `cancelMarketOrders` call may make, book and conditional orders combined
/// (spec Q42) — `batch::MAX_BATCH_CANCEL`. Stale or terminal ids cost nothing.
pub const MAX_MARKET_CANCEL_PER_CALL: u32 = 256;

/// One call's walk: the budget left and what it cancelled.
struct Walk {
    budget: u32,
    book: u32,
    algo: u32,
}

/// `cancelMarketOrders(uint64 marketId) returns (uint32 cancelledOrders, uint32
/// cancelledAlgoOrders, bool done)` — see the module doc and the ABI doc.
///
/// Refusals, all pure reads, in this order (Q41): calldata, the role (admin or guardian), an
/// unknown market, a market that is not halted.
pub fn run_cancel_market_orders<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = cancelMarketOrdersCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("cancelMarketOrders: invalid calldata"))?;
    require_admin_or_guardian(caller, context)?;
    let market_id = args.marketId;
    let market = storage::load_market_ref(context, market_id)?
        .ok_or_else(|| perp_err("cancelMarketOrders: unknown market"))?;
    if !storage::effective_trading_status(context, &market)?.is_halted() {
        return Err(perp_err("cancelMarketOrders: market is not halted"));
    }

    // The walk (Q43): asks far → near, bids far → near, the fixed index up then down, the
    // trailing structure SELL then BUY. Each leg returns `false` once the budget is spent.
    let mut walk = Walk { budget: MAX_MARKET_CANCEL_PER_CALL, book: 0, algo: 0 };
    let _ = drain_book(context, market_id, &market, Side::Sell, &mut walk)?
        && drain_book(context, market_id, &market, Side::Buy, &mut walk)?
        && drain_fixed(context, market_id, true, &mut walk)?
        && drain_fixed(context, market_id, false, &mut walk)?
        && drain_trailing(context, market_id, &mut walk)?;

    // `done` is read off the state, not off the budget: a call whose last unit emptied the market
    // is done, and one that only dropped stale entries can be too.
    let done = market_is_drained(context, market_id)?;
    if done {
        // Q47: the drain's far → near walk leaves at most one one-sided mid sample behind (the
        // surviving side's best when the first side emptied), which the window would otherwise
        // carry for its whole 30 s after the resume, and the EWMA basis would keep its pre-drain
        // value. Keyed on `done`, not on who removed the last order, so a book emptied by a
        // concurrent cross-liquidation cancel-all is reset too. A repeat writes nothing.
        storage::clear_price_basis(context, market_id)?;
    }
    if walk.book + walk.algo != 0 {
        context.log(Log {
            address: PERP_DEX_ADDRESS,
            data: IPerpDex::MarketOrdersCancelled {
                marketId: market_id,
                cancelledOrders: walk.book,
                cancelledAlgoOrders: walk.algo,
                done,
                by: caller,
            }
            .to_log_data(),
        });
    }
    Ok(Bytes::from(cancelMarketOrdersCall::abi_encode_returns(&cancelMarketOrdersReturn {
        cancelledOrders: walk.book,
        cancelledAlgoOrders: walk.algo,
        done,
    })))
}

/// The book leg for one side, far → near: asks from the HIGHEST level, bids from the LOWEST (both
/// price lists are ascending), FIFO within a level. So a side's cached best changes only when its
/// last level empties — one best refresh per side, and `remove_from_book_after_cancel`'s guard
/// always holds.
///
/// Each level's id list is snapshotted first. An id whose record is missing or terminal is stale
/// and skipped for free (as the matcher and the band GC do), even once the budget is spent; a live
/// one goes through the ordinary cancel (`execute_order_cancellation`: level count, price index,
/// best, the owner's entry and aggregates, the record, `OrderCancelled(13)`). Returns `false` at
/// the first live id the spent budget cannot pay for, after trimming that level's FIFO to start
/// there ([`trim_level_front`]).
fn drain_book<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    market: &Market,
    side: Side,
    walk: &mut Walk,
) -> Result<bool, PerpError> {
    let mut prices = match side {
        Side::Buy => storage::load_bid_prices(context, market_id)?,
        Side::Sell => storage::load_ask_prices(context, market_id)?,
    };
    if side == Side::Sell {
        prices.reverse();
    }
    for price in prices {
        let level = match side {
            Side::Buy => storage::load_bid_level_arc(context, market_id, price)?,
            Side::Sell => storage::load_ask_level_arc(context, market_id, price)?,
        };
        for (at, id) in level.ids.iter().enumerate() {
            let Some(order) = storage::load_order(context, id)? else {
                continue; // stale: filled or cancelled, its id left behind (lazy queue)
            };
            if !matches!(order.status, OrderStatus::Open | OrderStatus::PartiallyFilled) {
                continue; // terminal: stale
            }
            // Q49: live only if it is a book order resting at THIS level. An untriggered
            // conditional, or another level's order, under a FIFO id would have the cancel lower
            // a real level's live count — refused before any of it runs.
            if order.trigger_price != 0
                || order.market_id != market_id
                || order.side != side
                || order.price != price
            {
                return Err(perp_invariant_err(format!(
                    "cancelMarketOrders: the {side:?} level {price} of market {market_id} lists \
                     order 0x{} that does not rest there",
                    primitives::hex::encode(id)
                )));
            }
            // Only a LIVE removal is charged, so the budget stops the walk here, at a live id.
            if walk.budget == 0 {
                trim_level_front(context, market_id, side, price, &level.ids, at)?;
                return Ok(false);
            }
            let owner = Address::from(order.owner);
            crate::trading::execute_order_cancellation(
                context,
                owner,
                market_id,
                *id,
                order,
                market,
                // No matching ran in this call: the BBO cache is live.
                crate::trading::remove_from_book_after_cancel,
                CancelReason::MarketCancel,
            )?;
            walk.budget -= 1;
            walk.book += 1;
        }
        // Every live id of the level is cancelled, so its live count reached 0 and the price left
        // the index. Still listed means a count with no live id behind it: the next call would
        // walk it again for ever and `done` would never come.
        let listed = match side {
            Side::Buy => storage::load_bid_prices_ref(context, market_id)?.binary_search(&price),
            Side::Sell => storage::load_ask_prices_ref(context, market_id)?.binary_search(&price),
        }
        .is_ok();
        if listed {
            return Err(perp_invariant_err(format!(
                "cancelMarketOrders: the {side:?} level {price} of market {market_id} keeps a live \
                 count after every live order in it was cancelled"
            )));
        }
    }
    Ok(true)
}

/// Drops the first `at` ids of the `side` level at `price` — the walk stopped at `ids[at]`, a live
/// id the spent budget could not pay for — in ONE level write, keeping its live count. Every id
/// before it is dead: a stale id the walk skipped, or a live one it cancelled, whose id the
/// ordinary cancel leaves in the FIFO (lazy queue: only the count moves). Without the trim the
/// next call would re-probe all of them before reaching a live order, so call `k` on one deep level
/// would read about `(k − 1) · 256` dead records and a drain of `N` orders `O(N² / 512)`: per-call
/// work bounded by the level's depth, not by the budget. With it each dead id is read in one call
/// only. The book-side counterpart of [`storage::algo_index_remove_front`]; `at == 0` writes
/// nothing. A level whose live count already reached 0 is not rewritten (that write would put its
/// ids back under a count of 0).
fn trim_level_front<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    side: Side,
    price: u64,
    ids: &[[u8; 32]],
    at: usize,
) -> Result<(), PerpError> {
    if at == 0 {
        return Ok(());
    }
    match side {
        Side::Buy => {
            let count = storage::load_bid_count(context, market_id, price)?;
            if count != 0 {
                storage::save_bid_level(context, market_id, price, count, &ids[at..])?;
            }
        }
        Side::Sell => {
            let count = storage::load_ask_count(context, market_id, price)?;
            if count != 0 {
                storage::save_ask_level(context, market_id, price, count, &ids[at..])?;
            }
        }
    }
    Ok(())
}

/// The fixed-conditional leg for one direction, front first (the up list ascending, the down list
/// descending), FIFO within a level (Q46). A level is rewritten ONCE: the walk counts the prefix it
/// consumed — live orders retired, stale ids (record missing, or already triggered:
/// `trigger_price == 0`) dropped for free — and [`storage::algo_index_remove_front`] removes it in
/// one write, deleting the level and its price when it empties. A re-armed trailing stop is taken
/// out of the trailing structure too (`trailing::remove`: a no-op, it has no link). A live record
/// naming another market, direction or trigger price is `[INVARIANT]`, and so is a listed price
/// with no id behind it (it would stay listed for ever, `done` never coming).
fn drain_fixed<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    trigger_up: bool,
    walk: &mut Walk,
) -> Result<bool, PerpError> {
    let prices = if trigger_up {
        storage::load_algo_up_prices(context, market_id)?
    } else {
        storage::load_algo_down_prices(context, market_id)?
    };
    for price in prices {
        let ids = storage::load_algo_level(context, market_id, trigger_up, price)?;
        // A listed price always has ids behind it (`algo_index_remove` drops the price with the
        // level's last id). One without would consume nothing, so `algo_index_remove_front` would
        // drop nothing and the price would stay listed: every later call would walk it again,
        // spend nothing, emit nothing and never come back `done`.
        if ids.is_empty() {
            return Err(perp_invariant_err(format!(
                "cancelMarketOrders: the trigger level {price} (up: {trigger_up}) of market \
                 {market_id} is listed but holds no id"
            )));
        }
        let mut consumed = 0usize;
        let mut spent = false;
        for id in ids.iter() {
            match storage::load_order(context, id)? {
                None => {}
                Some(order) if order.trigger_price == 0 => {}
                Some(order) => {
                    if order.market_id != market_id
                        || order.trigger_up != trigger_up
                        || order.trigger_price != price
                    {
                        return Err(perp_invariant_err(format!(
                            "cancelMarketOrders: the trigger level {price} (up: {trigger_up}) of \
                             market {market_id} lists conditional 0x{} that is not armed there",
                            primitives::hex::encode(id)
                        )));
                    }
                    // A live retire is charged; a stale id before it is dropped for free.
                    if walk.budget == 0 {
                        spent = true;
                        break;
                    }
                    if order.is_trailing() {
                        trailing::remove(context, market_id, id, &order)?;
                    }
                    let owner = Address::from(order.owner);
                    retire_algo_order(context, owner, market_id, id, CancelReason::MarketCancel)?;
                    walk.budget -= 1;
                    walk.algo += 1;
                }
            }
            consumed += 1;
        }
        storage::algo_index_remove_front(context, market_id, trigger_up, price, consumed)?;
        if spent {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The trailing leg (Q48): per side, in the trailing sweeps' order (SELL, then BUY), take the
/// structure's HEAD out through the structure (`trailing::drain_head`: the directory's first
/// bucket, then the first pending level) and retire it, while the budget lasts. Every pass unlinks
/// one order, so the structure strictly shrinks; anything it cannot reach is `[INVARIANT]`.
fn drain_trailing<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    walk: &mut Walk,
) -> Result<bool, PerpError> {
    for side in [Side::Sell, Side::Buy] {
        while walk.budget != 0 {
            let Some((id, order)) = trailing::drain_head(context, market_id, side)? else {
                break;
            };
            let owner = Address::from(order.owner);
            retire_algo_order(context, owner, market_id, &id, CancelReason::MarketCancel)?;
            walk.budget -= 1;
            walk.algo += 1;
        }
        if walk.budget == 0 {
            return Ok(false);
        }
    }
    Ok(true)
}

/// `done` (§5.8 step 5): both book price lists, both fixed trigger lists and the trailing structure
/// (`dir_len == 0 && pend_front == 0` on both sides) are empty. Pure reads.
fn market_is_drained<H: PerpHost>(context: &mut H, market_id: u64) -> Result<bool, PerpError> {
    Ok(storage::load_bid_prices_ref(context, market_id)?.is_empty()
        && storage::load_ask_prices_ref(context, market_id)?.is_empty()
        && storage::load_algo_up_prices(context, market_id)?.is_empty()
        && storage::load_algo_down_prices(context, market_id)?.is_empty()
        && trailing::is_empty(context, market_id)?)
}
