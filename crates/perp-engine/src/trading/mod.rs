//! Trading engine: place/cancel/query orders with on-chain order-book matching.

use alloy_primitives::IntoLogData;
use alloy_sol_types::SolCall;
use crate::host::PerpHost;
use primitives::{keccak256, Address, Bytes, FixedBytes, Log};

pub mod algo;
mod liquidation_close;
pub mod reduce_only;
mod settlement;

pub(crate) use liquidation_close::execute_liquidation_market_order;
pub(crate) use settlement::{
    apply_position_fill, OpeningMarginFunding, CROSS_MAINTENANCE_REJECT, ISOLATED_SILO_CASH_REJECT,
};
use settlement::{MakerFillOutcome, TakerSettlement};
/// The test-only post-barrier failpoint of the taker apply (`settlement::post_flush_fault`).
#[cfg(test)]
pub(crate) use settlement::post_flush_fault;

/// Maximum distinct maker accounts a single liquidation close may touch.
///
/// This keeps the balance after-image count bounded independently of order-book size. It is a gas
/// bound on one PASS, not a statement about the book: the quantity left unfilled when the cap stops
/// a walk that FILLED something is NOT ADL'd. The liquidation stops there, the market's
/// `deferred_work` is set, and the next pass (`drainDeferredWork`, the next tick, a repeated
/// `liquidate()`) continues against the book — isolated (`risk::liquidate_position`) and cross
/// (`risk::cross_liquidation`, which also does not move on to the account's next market) alike. A
/// rest the book leg left for another reason (band, limit, empty book) goes to ADL, and so does one
/// whose capped walk filled nothing — the cap spent entirely on makers refused at their fill (see
/// `LiquidationCloseOutcome::maker_cap_deferred`).
pub(crate) const MAX_LIQUIDATION_MAKER_ACCOUNTS: usize = 128;

/// Q1: maximum LIVE resting maker orders one non-liquidation taker walk may touch — filled, STP
/// cancelled or stopped at, or cancelled by the maker K9 / frozen-account guard. Stale lazy-queue ids
/// are not counted (see `match_order`).
///
/// `placeOrder` gas is flat (`PLACE_ORDER_GAS`), so without this one call could walk the whole book
/// — every maker a distinct account to load, settle and flush. At the cap a FOK, or a GTC that is
/// submitted or moved (`modifyOrder`), is REJECTED before the walk writes, with
/// [`TOUCH_CAP_REJECT`] ("split the order"); an IOC or market order fills up to the cap and its
/// remainder EXPIRES (`OrderExpired`, reason `Tif`); a fired conditional fills up to the cap and
/// stays armed for the rest (`algo::fire`). A liquidation close is exempt — it has its own cap,
/// [`MAX_LIQUIDATION_MAKER_ACCOUNTS`]. Same value as `MAX_BATCH_PLACE` and
/// `MAX_BAND_EXPIRIES_PER_UPDATE`; real flow sits far below it (HL replay: p99 6 live makers).
pub(crate) const MAX_TAKER_MAKER_TOUCHES: u32 = 64;

/// The reject a submitted or moved GTC, or a FOK, raises at [`MAX_TAKER_MAKER_TOUCHES`]. Not in the
/// batch reason table, so a batch item reports it as `Other` (255). The number is pinned to the
/// constant by test.
pub(crate) const TOUCH_CAP_REJECT: &str =
    "placeOrder: order would match more than 64 resting orders; split it into smaller orders";

use crate::{
    account::signing::{
        authenticate_and_burn, authenticate_and_burn_hashed, put,
        refuse_unless_key_permits_book_cancel, refuse_unless_key_permits_market,
        write_signed_header,
    },
        batch::{self, PerpBatchTag},
    errors::{perp_err, perp_invariant_err, perp_overflow},
    interface::IPerpDex::{
        self, batchCancelOrdersCall, batchCancelOrdersSignedCall, batchPlaceOrdersCall,
        batchPlaceOrdersSignedCall, cancelOrderCall, cancelOrderSignedCall, getBookLevelCall,
        getBookPricesCall, getMarketFeeTotalCall, getOpenInterestCall, getOpenOrdersCall,
        getOpenOrdersReturn,
        getOrderCall, getOrderReturn, getOrderTpslCall, getOrderTpslReturn, placeOrderCall,
        placeOrderSignedCall, placeOrderWithTpslCall, placeOrderWithTpslSignedCall, PlaceItem,
    },
    math::calc_value,
    risk::record_mid_price_sample_for_best_quote_change,
    storage,
    types::{
        AttachedTpsl, CancelReason, ExpiryReason, Order, OrderEntry, OrderKind, OrderStatus,
        OrderType, Side, StpMode, TimeInForce,
    },
    PERP_DEX_ADDRESS,
    PerpError,
};

mod entry;
pub use entry::*;

mod batch_ops;
pub use batch_ops::*;

mod query;
pub use query::*;

mod order;
pub(crate) use order::*;

mod matching;
use matching::*;

mod resting;
pub(crate) use resting::*;

mod cancel;
pub(crate) use cancel::*;

mod cancel_all;
pub use cancel_all::*;

mod modify;
pub use modify::*;

mod modify_order;
pub use modify_order::*;

mod attached;
pub(crate) use attached::*;

mod fok;
use fok::*;

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
pub(crate) mod tests;
