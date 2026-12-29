//! Risk management: markets, leverage, mark price, positions, liquidation.

use alloy_primitives::IntoLogData;
use alloy_sol_types::SolCall;
use crate::host::PerpHost;
use primitives::{Address, Bytes, FixedBytes, Log};

use crate::{
        errors::{perp_err, perp_invariant_err, perp_overflow},
    events::emit_position_changed,
    risk::funding::apply_funding_settlement,
    interface::IPerpDex::{
        self, acceptAdminCall, addMarketCall, addPositionMarginCall,
        addPositionMarginSignedCall, depositInsuranceFundCall,
        getAdminCall, getFeeRecipientCall, getFeeRecipientReturn, getMarketFeeRatesCall,
        getMarketFeeRatesReturn, getPendingAdminCall, getPendingAdminTransferCall,
        getPendingAdminTransferReturn, getPriceBandCall, getPriceBandReturn,
        setFeeRecipientCall, setMarketFeeRatesCall, getMarketMinNotionalCall,
        setMarketMinNotionalCall,
        getGuardianAddressCall, getIndexModeCall, getIndexModeReturn, getIndexPriceCall,
        getIndexPriceReturn, getInsuranceFundCall, getPriceStalenessCall, getPriceStalenessReturn,
        getMarginTiersCall, getMarginTiersReturn, getMarkPriceCall, getMarketCall,
        getMarketManagerAddressCall, getMarketReturn, getOracleAddressCall, getPositionCall,
        getPositionReturn, getSymbolConfigCall, getSymbolConfigReturn, getTradingStatusCall,
        getTradingStatusReturn, initAdminCall,
        liquidateCall, removePositionMarginCall, removePositionMarginSignedCall, setLeverageCall,
        setLeverageSignedCall,
        setBasisModeCall, setGlobalStatusCall, setGuardianAddressCall, setMarginTiersCall,
        setMarketManagerAddressCall, setMarketStatusCall, setOracleAddressCall,
        setWithdrawalsPausedCall, transferAdminCall,
        updateIndexPriceCall, updateIndexPriceFromBookCall, updateIndexPricesCall,
        updateMarketCall,
    },
    math::{
        calc_funding_rate, calc_value, calc_value_i64, checked_u64_to_i64,
        is_above_maintenance_margin, leverage_brackets, max_leverage_for_notional,
        max_notional_for_leverage, tier_mmr_below_initial, tier_mmr_not_above, FUNDING_RATE_ONE,
        DEFAULT_MIN_NOTIONAL, MAX_MARKET_FEE_PPM, MAX_MIN_NOTIONAL,
    },
    storage,
    trading::execute_liquidation_market_order,
    types::{
        AccountUpdateReason, CancelReason, FundingState, IndexModeState, IndexPriceState,
        MarginTier, MarginTiers,
        Market, OrderStatus, PremiumIndexAccumulator, Side, MAX_LEVERAGE_HARD_CAP,
        MAX_MARGIN_TIERS,
    },
    PERP_DEX_ADDRESS,
    PerpError,
};

pub(crate) mod cross_liquidation;
pub mod funding;
pub(crate) mod negative_balance;

mod adl;
mod admin;
mod band_expiry;
mod index_price;
mod insurance;
mod leverage;
mod liquidation;
mod market;
mod market_cancel;
mod position_margin;
mod quarantine;
mod trading_status;
mod vault;
mod withdrawal_limit;

// One file per section. The globs keep every `crate::risk::X` path resolving; the
// `pub(super)` items they carry are what the sibling sections and `risk::tests` (through
// `super::*`) reach.
pub(crate) use adl::*;
pub use admin::*;
use band_expiry::*;
pub use funding::{run_drain_deferred_work, run_get_average_premium_index, run_get_funding_state};
pub use index_price::*;
pub use insurance::*;
pub use leverage::*;
pub use liquidation::*;
pub use market::*;
pub use market_cancel::*;
pub use position_margin::*;
pub use quarantine::{run_get_liquidation_quarantine, run_rearm_liquidation};
pub use trading_status::*;
pub use vault::*;
pub use withdrawal_limit::{run_get_withdrawal_limit, run_set_withdrawal_limit};
pub(crate) use withdrawal_limit::{withdrawal_limit_exempt, WITHDRAWAL_LIMIT_REJECT};

// ── Internal helpers ──────────────────────────────────────────────────────────

fn require_admin<H: PerpHost>(
    caller: Address,
    context: &mut H,
) -> Result<(), PerpError> {
    let admin = storage::load_admin(context)?;
    if admin == Address::ZERO {
        return Err(perp_err("not authorised: admin not initialised"));
    }
    if caller != admin {
        return Err(perp_err("not authorised: caller is not admin"));
    }
    Ok(())
}

/// The TP/SL of an entry a cancel-all removes (v47): dropped, with no leg created, because the
/// conditional orders are cancelled too. Read off the book entry, so the order is never loaded.
fn clear_attached<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
    entry: &crate::types::OrderEntry,
) {
    if entry.attached_legs != 0 {
        crate::trading::log_tpsl_resolved(
            context,
            user,
            market_id,
            &entry.order_id,
            0,
            crate::types::TpslOutcome::Cleared,
        );
    }
}

/// Takes `entries`, one side of `user`'s resting orders in stored order, out of the book: the levels
/// and the prices that empty, the records, and the events. The entry list itself is the caller's to
/// empty, the cached best its to refresh.
///
/// All orders at one price leave their level in one step: a step costs a pass over the level, which
/// lists everybody's orders, and one account can have 200 of them there.
fn cancel_resting_side<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
    side: Side,
    entries: &std::collections::VecDeque<crate::types::OrderEntry>,
    reason: CancelReason,
) -> Result<(), PerpError> {
    // The list is sorted by price and, at one price, by arrival, as the level lists them.
    let entries: Vec<&crate::types::OrderEntry> = entries.iter().collect();
    for level in entries.chunk_by(|a, b| a.price == b.price) {
        let ids: Vec<[u8; 32]> = level.iter().map(|entry| entry.order_id).collect();
        crate::trading::detach_from_level(context, market_id, side, level[0].price, &ids)?;
        for entry in level {
            // delete-on-terminal: drop the order record (was: save Cancelled).
            storage::delete_order(context, &entry.order_id)?;
            context.log(Log {
                address: PERP_DEX_ADDRESS,
                data: IPerpDex::OrderCancelled {
                    user,
                    orderId: FixedBytes(entry.order_id),
                    marketId: market_id,
                    // See [`cancel_all_orders_for_market`]'s `reason` doc.
                    reason: reason as u8,
                }
                .to_log_data(),
            });
            clear_attached(context, user, market_id, entry);
        }
    }
    Ok(())
}

/// Cancel every open order for `user` in `market`: its resting BOOK orders on both sides and ALL
/// its untriggered conditional (algo) orders — fixed stop-loss / take-profit, closePosition,
/// pending, active and re-armed trailing stops. Returns `(book orders, algo orders)` cancelled.
/// Moves no money — a resting order escrows nothing — so this only drops the owner's derived
/// open-order requirement to zero.
///
/// `reason` rides every `OrderCancelled` / `AlgoOrderCancelled` this emits, and the callers are
/// NOT interchangeable: a liquidation clears the LIQUIDATED owner's book (`Liquidation`), an ADL
/// fill clears the selected COUNTERPARTY's book (`Adl`) — that owner was profitable, not
/// liquidated — and the owner's own `cancelAllOrders(+Signed)` (v44 V5a) says `User`.
///
/// Writes only what changes (v44 V5a, spec Q38): a side's emptied entry list only when that side
/// had entries, that side's cached best only then (and a mid sample only if a best moved), and the
/// zeroed side aggregates only when a book order was cancelled (an algo order holds none). So an
/// account with nothing to cancel writes nothing, and a one-sided book never writes the other
/// side's list. Event order is deterministic: the buy list, the sell list, then the algo list,
/// each in stored order. An entry with TP/SL has its `OrderTpslResolved(Cleared)` directly after its
/// `OrderCancelled` (v47).
pub(crate) fn cancel_all_orders_for_market<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
    _market: &Market,
    reason: CancelReason,
) -> Result<(u32, u32), PerpError> {
    let buy_entries = storage::load_buy_orders_ref(context, user, market_id)?;
    let sell_entries = storage::load_sell_orders_ref(context, user, market_id)?;
    let (bids_touched, asks_touched) = (!buy_entries.is_empty(), !sell_entries.is_empty());
    // The cached bests before any removal, read only for a side this call touches.
    let old_best_bid =
        if bids_touched { storage::load_best_bid(context, market_id)? } else { 0 };
    let old_best_ask =
        if asks_touched { storage::load_best_ask(context, market_id)? } else { 0 };
    let book = (buy_entries.len() + sell_entries.len()) as u32;
    if bids_touched {
        cancel_resting_side(context, user, market_id, Side::Buy, &buy_entries, reason)?;
        storage::save_buy_orders(context, user, market_id, &std::collections::VecDeque::new())?;
    }
    if asks_touched {
        cancel_resting_side(context, user, market_id, Side::Sell, &sell_entries, reason)?;
        storage::save_sell_orders(context, user, market_id, &std::collections::VecDeque::new())?;
    }

    // A side's best can only move if this call removed one of its levels, so only a touched side
    // is refreshed; the other side's cached best is current as stored.
    if bids_touched || asks_touched {
        let best_bid = if bids_touched {
            storage::refresh_best_bid(context, market_id)?
        } else {
            storage::load_best_bid(context, market_id)?
        };
        let best_ask = if asks_touched {
            storage::refresh_best_ask(context, market_id)?
        } else {
            storage::load_best_ask(context, market_id)?
        };
        let moved = (bids_touched && best_bid != old_best_bid)
            || (asks_touched && best_ask != old_best_ask);
        if moved {
            record_mid_price_sample_for_best_quote_change(context, market_id, best_bid, best_ask)?;
        }
    }

    // ── Conditional (algo) orders ────────────────────────────────────────────────────────────
    //
    // They are NOT in the book, so everything above misses them entirely — the loops walk the
    // per-user BUY/SELL entry lists and the price levels, and an untriggered conditional appears
    // in neither. Without this a liquidated (or ADL'd) account keeps live stop-losses pointing at
    // a position that no longer exists, and they would fire later against whatever position the
    // owner opens next.
    //
    // Bounded by `algo::MAX_ALGO_ORDERS_PER_MARKET`, which is exactly why that cap exists: this
    // walk runs inside an already-capped sweep. One tick can still liquidate 50 accounts, and a
    // price list or a level holds the triggers of every user, so both trigger indexes and the
    // owner's list are edited once for all of them.
    let algo_ids = storage::load_user_algo_orders(context, user, market_id)?;
    let mut ended = Vec::with_capacity(algo_ids.len());
    for algo_id in &algo_ids {
        // An id whose record is gone (unreachable while the invariants hold) leaves the list with
        // the others (spec Q38). Nothing was cancelled, so no event and no count.
        let Some(order) = storage::load_order_ref(context, algo_id)? else { continue };
        crate::trading::algo::end_algo_order(context, user, market_id, algo_id, reason)?;
        ended.push((*algo_id, order));
    }
    if !algo_ids.is_empty() {
        storage::save_user_algo_orders(context, user, market_id, &[])?;
        crate::trading::algo::unlink_algo_orders(context, market_id, &ended)?;
    }
    let algo = ended.len() as u32;

    // Both order lists are now empty → `Bid = Ask = 0`, so this position's derived open-order
    // requirement drops to 0 by itself. NOTHING is credited back to the wallet: a resting order
    // escrows nothing (neither margin nor fee), so a cancel — including this cancel-all — moves
    // no money at all. It only shrinks `Σ ooIM`, i.e. frees AVAILABLE, not balance.
    // Aggregates-only (`pos.amount` untouched), so the reservation-only route: it skips
    // `save_position`'s dead `amount` zero-crossing hooks and, per
    // `storage::mark_account_snapshot_dirty`, does not by itself mark the user for an
    // `AccountBalanceChanged` snapshot — cancelling publishes nothing. The liquidation that calls
    // this marks the user anyway, at its own position and wallet writes. Zeroed aggregates need no
    // read of the position: the route sets them on the stored one. Written only when a book order
    // was cancelled: with none, the stored aggregates are already zero (they are exactly the
    // entry lists' sums).
    if book != 0 {
        storage::save_position_reservation_only(
            context,
            user,
            market_id,
            storage::SideAggregates::default(),
        )?;
    }

    Ok((book, algo))
}

/// The price pushes' gate (`updateIndexPrice`, `updateIndexPrices`, `updateIndexPriceFromBook`,
/// their halted paths included): the configured oracle ONLY (v44 V2b, spec Q10 / Q11). The admin no
/// longer pushes; it may still make itself the oracle with `setOracleAddress`, one visible
/// `OracleAddressUpdated`.
///
/// The oracle-zero test comes first, so a zero caller (an `eth_call` from `0x0`) can never pass. No
/// admin-initialised test: only the admin can set an oracle, so a set oracle implies an admin.
fn require_oracle<H: PerpHost>(
    caller: Address,
    context: &mut H,
) -> Result<(), PerpError> {
    let oracle = storage::load_oracle(context)?;
    if oracle == Address::ZERO {
        return Err(perp_err("not authorised: oracle not set"));
    }
    if caller != oracle {
        return Err(perp_err("not authorised: caller is not oracle"));
    }
    Ok(())
}

fn require_admin_or_market_manager<H: PerpHost>(
    caller: Address,
    context: &mut H,
) -> Result<(), PerpError> {
    let admin = storage::load_admin(context)?;
    if admin == Address::ZERO {
        return Err(perp_err("not authorised: admin not initialised"));
    }
    if caller == admin {
        return Ok(());
    }
    let manager = storage::load_market_manager(context)?;
    if manager != Address::ZERO && caller == manager {
        return Ok(());
    }
    Err(perp_err(
        "not authorised: caller is not admin or market manager",
    ))
}

/// The emergency switches' gate: the admin, or the guardian when one is set. Shaped like
/// [`require_admin_or_market_manager`].
fn require_admin_or_guardian<H: PerpHost>(
    caller: Address,
    context: &mut H,
) -> Result<(), PerpError> {
    let admin = storage::load_admin(context)?;
    if admin == Address::ZERO {
        return Err(perp_err("not authorised: admin not initialised"));
    }
    if caller == admin {
        return Ok(());
    }
    let guardian = storage::load_guardian(context)?;
    if guardian != Address::ZERO && caller == guardian {
        return Ok(());
    }
    Err(perp_err("not authorised: caller is not admin or guardian"))
}

/// `setMarketStatus`'s gate: the admin, the guardian or the market manager (spec D5 — the
/// manager could already stop a market through the former `active` flag of `updateMarket`, and
/// keeps that power).
fn require_admin_or_guardian_or_market_manager<H: PerpHost>(
    caller: Address,
    context: &mut H,
) -> Result<(), PerpError> {
    let admin = storage::load_admin(context)?;
    if admin == Address::ZERO {
        return Err(perp_err("not authorised: admin not initialised"));
    }
    if caller == admin {
        return Ok(());
    }
    let guardian = storage::load_guardian(context)?;
    if guardian != Address::ZERO && caller == guardian {
        return Ok(());
    }
    let manager = storage::load_market_manager(context)?;
    if manager != Address::ZERO && caller == manager {
        return Ok(());
    }
    Err(perp_err(
        "not authorised: caller is not admin, guardian or market manager",
    ))
}

#[cfg(test)]
mod tests;
