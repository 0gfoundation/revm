//! Batch-call shell shared by every `batch*` selector: pre-decode array-length reading, the
//! up-front dynamic gas bound, the numeric reason-code / tag vocabulary, the index-aligned status
//! blob encoder, and the item driver.
//!
//! Everything here is selector-agnostic on purpose — Phase 1 (`batchCancelOrders`) and Phase 2
//! (`batchPlaceOrders`) share it verbatim; only the per-item closure differs. v46's
//! `modifyOrders(Signed)` (`trading::modify`) is one more user of the same driver: ONE run over its
//! cancels then its new orders, in one working set, under the same contract below — with its own
//! two-array pre-decode reader ([`ModifyLayout`]), gas ([`modify_gas`]) and length gate
//! ([`check_modify_lens`]). v47's `updateIndexPrices` takes only the pre-decode reader and the gas
//! from here: it runs no driver, and what a failed item does is its own rule
//! (`risk::run_update_index_prices`).
//!
//! # The batch contract (T4, owner decision 4)
//!
//! * An item that fails BEFORE its first write — a genuine business reject, decided
//!   validate-then-apply — is a per-item `Rejected` record, and the loop carries on.
//! * An item that fails AFTER it started writing — an engine fault: an `[INVARIANT]`, an
//!   arithmetic guard, a post-write failure — reverts the WHOLE transaction: [`drive_batch`]
//!   returns the item's error, and the call shell's checkpoint (taken before the working set is
//!   attached) rolls back every item and detaches the unflushed working set. The revert string
//!   names the item ([`batch_item_error`]). No statuses, no logs.
//! * A `Fatal` propagates, as everywhere.
//!
//! Until T4 the second case was ABORT-FORWARD: the item was recorded `Aborted` (tag 3), the tail
//! `NotAttempted` (tag 4), and the call returned `Ok` with the faulted item's partial writes kept.
//! That was born under commit-only perp state (#23), when a propagated `Err` would have truncated
//! item 0's logs while its perp writes stayed live, so a whole-batch revert was unimplementable.
//! The undo backstop (T3) made it sound, and T4 adopted it. Both tags are retired.
//!
//! No per-item savepoint is opened (the folded working-set count is not monotonic across a flush,
//! T3), so a post-write failure cannot be confined to its item: it is the whole call or nothing.
//! Note that `perp_invariant_err` is `PerpError::Reject` with an `[INVARIANT] ` prefix, **not**
//! `Fatal`: a write-clean invariant is a per-item `Rejected` (reason 254), a post-write one a
//! whole revert.

use crate::{fork::PerpFork, host::PerpHost};
use primitives::Address;

use crate::{
        errors::perp_err,
    interface::IPerpDex::{
        batchCancelOrdersCall, batchCancelOrdersSignedCall, batchPlaceOrdersCall,
        batchPlaceOrdersSignedCall, modifyOrdersCall, modifyOrdersSignedCall,
        updateIndexPricesCall,
    },
    storage, CANCEL_ORDER_GAS, PLACE_ORDER_GAS, UPDATE_INDEX_PRICE_GAS,
    PerpError,
};
use alloy_sol_types::SolCall;

// ── Limits & gas ──────────────────────────────────────────────────────────────

/// Maximum number of ids accepted by `batchCancelOrders` / `batchCancelOrdersSigned`.
///
/// Enforced on the **decoded** length (authoritative), never on the pre-decode length word, so a
/// legal-but-non-minimal encoding can never fail a valid batch.
pub const MAX_BATCH_CANCEL: usize = 256;

/// Maximum number of orders accepted by `batchPlaceOrders` / `batchPlaceOrdersSigned`.
///
/// Lower than [`MAX_BATCH_CANCEL`] because a placement can sweep the book: this is the
/// latency/DoS knob, not a gas knob. Enforced on the **decoded** length, exactly like the cancel cap.
pub const MAX_BATCH_PLACE: usize = 64;

/// Maximum number of markets one `updateIndexPrices` names (v47), enforced on the **decoded**
/// length like the caps above. Each market runs its own sweeps on its own budgets, so this bounds
/// the work of one oracle transaction; 16 is also the most markets an account can hold
/// (`MAX_USER_MARKETS`).
pub const MAX_BATCH_PRICE_MARKETS: usize = 16;

/// Q1: maximum LIVE resting maker orders ALL the items of one `batchPlaceOrders(Signed)` may touch
/// together. Each item is also held to the per-taker `MAX_TAKER_MAKER_TOUCHES` (64); an item gets
/// `min(64, what the batch has left)`, and EVERY item uses up what its walk touched — a rejected
/// one included, since a reject after the walk (the cap's own, a FOK that cannot fill, a taker
/// margin refusal) writes nothing but did the walk's compute. Without it a full batch could touch
/// 64 × 64 makers under one flat per-item gas charge.
///
/// At the batch limit an item behaves as at its own: a crossing GTC / FOK item is `Rejected`
/// ([`BATCH_TOUCH_CAP_REJECT`], reason `Other`), a crossing IOC / market item fills up to what is
/// left and expires the rest, and an item that crosses nothing is unaffected.
pub const MAX_BATCH_MAKER_TOUCHES: u32 = 256;

/// The reject a GTC / FOK batch item raises when the BATCH's touch budget, not its own, runs out.
/// Not in the reason table (reason `Other`). The number is pinned to the constant by test.
pub(crate) const BATCH_TOUCH_CAP_REJECT: &str =
    "placeOrder: batch would match more than 256 resting orders in total; split the batch";

/// Fixed width of one status record in the returned blob: `tag(1) || orderId(32) || reason(1)`.
pub const BATCH_STATUS_RECORD_LEN: usize = 34;

/// Envelope gas of a batch call — calldata scan, statuses encode, signature verification. This is
/// also the batch selectors' entry in the `SELECTORS` table, i.e. the **floor** used by the early
/// `gas_cost > gas_limit` check; the real charge is [`batch_gas`].
pub const BASE_BATCH_GAS: u64 = 20_000;

/// Up-front gas for a batch: `BASE_BATCH_GAS + n * unit`.
///
/// `n` comes from an attacker-controlled calldata word, so the arithmetic is **saturating**: a huge
/// `n` saturates to `u64::MAX` and fails the `> gas_limit` check instead of wrapping into a small
/// number that would pass it.
#[inline]
pub fn batch_gas(n: usize, unit: u64) -> u64 {
    BASE_BATCH_GAS.saturating_add((n as u64).saturating_mul(unit))
}

// ── Pre-decode array length ───────────────────────────────────────────────────

/// Where a dynamic-array argument lives in a selector's calldata, so its length can be read
/// **before** ABI decoding (the gas decision in `run_perp_dex_call` happens pre-decode).
#[derive(Clone, Copy, Debug)]
pub struct BatchArrayLayout {
    /// 0-based index of the argument's head word, counted after the 4-byte selector.
    pub head_word: usize,
    /// Canonical byte offset (relative to the end of the selector) the argument's tail must sit at.
    /// For the first dynamic argument of a standard encoder this is `head_words * 32`.
    pub tail_offset: usize,
    /// Encoded size of ONE element, i.e. the stride of the array body. Only valid for arrays whose
    /// element type is **static** (then the body is `len * elem_size` bytes inline): `bytes32` is
    /// 32, and an 8-field static struct such as `PlaceItem` is 8 * 32 = 256. A dynamic element type
    /// would have an offset table instead, so this bound would not hold — do not add one.
    pub elem_size: usize,
}

/// `batchCancelOrders(bytes32[])` — one head word, tail immediately after it.
pub const CANCEL_DIRECT_LAYOUT: BatchArrayLayout = BatchArrayLayout {
    head_word: 0,
    tail_offset: 0x20,
    elem_size: 32,
};

/// `batchCancelOrdersSigned(address,uint8,uint64,uint64,bytes32[],bytes)` — six head words; the
/// `orderIds` head is word 4 and, being the first dynamic argument, its tail starts at 6*32 = 0xc0.
pub const CANCEL_SIGNED_LAYOUT: BatchArrayLayout = BatchArrayLayout {
    head_word: 4,
    tail_offset: 0xc0,
    elem_size: 32,
};

/// Encoded width of one `PlaceItem`: `marketId, side, price, quantity, orderType, tif,
/// clientOrderId, flags` — eight **static** fields, so it encodes as 8 words inline with no offset
/// table.
pub const PLACE_ITEM_ENCODED_LEN: usize = 8 * 32;

/// `batchPlaceOrders(PlaceItem[])` — one head word, tail immediately after it, 256-byte stride.
pub const PLACE_DIRECT_LAYOUT: BatchArrayLayout = BatchArrayLayout {
    head_word: 0,
    tail_offset: 0x20,
    elem_size: PLACE_ITEM_ENCODED_LEN,
};

/// `batchPlaceOrdersSigned(address,uint8,uint64,uint64,PlaceItem[],bytes)` — six head words; the
/// `orders` head is word 4 and, being the first dynamic argument, its tail starts at 6*32 = 0xc0.
pub const PLACE_SIGNED_LAYOUT: BatchArrayLayout = BatchArrayLayout {
    head_word: 4,
    tail_offset: 0xc0,
    elem_size: PLACE_ITEM_ENCODED_LEN,
};

impl BatchArrayLayout {
    /// Reads the array's declared length without decoding, rejecting anything the calldata cannot
    /// actually back.
    ///
    /// 1. bounds-check the head word;
    /// 2. require the head offset to be **canonical** (`tail_offset`, full 32-byte compare) — a
    ///    non-canonical but ABI-legal layout is rejected rather than mis-read;
    /// 3. require the length to fit `u32` and, crucially, **to be backed by real calldata bytes**:
    ///    `alloy-sol-types`' `DynSeqToken::decode_from` calls `vec_try_with_capacity(len)` on this
    ///    attacker-controlled word *before* reading any element, so a ~100-byte call carrying a huge
    ///    length word is a memory-DoS vector. The gas path is not allowed to be the only thing that
    ///    distrusts this word, so the same check gates the decode. The backing bound uses this
    ///    layout's [`elem_size`](Self::elem_size) stride, so a 256-byte-per-item `PlaceItem[]`
    ///    needs 8× as many real bytes as a `bytes32[]` of the same declared length.
    pub fn checked_len(&self, input: &[u8]) -> Result<usize, PerpError> {
        let head_start = 4 + self.head_word * 32;
        let head = input
            .get(head_start..head_start + 32)
            .ok_or_else(|| perp_err("batch: truncated calldata (array head)"))?;
        let mut canonical = [0u8; 32];
        canonical[24..].copy_from_slice(&(self.tail_offset as u64).to_be_bytes());
        if head != canonical.as_slice() {
            return Err(perp_err("batch: non-canonical array offset"));
        }

        let len_start = 4 + self.tail_offset;
        let len_word = input
            .get(len_start..len_start + 32)
            .ok_or_else(|| perp_err("batch: truncated calldata (array length)"))?;
        if len_word[..28] != [0u8; 28] {
            return Err(perp_err("batch: array length out of range"));
        }
        let len = u32::from_be_bytes(len_word[28..32].try_into().unwrap()) as usize;

        let need = len
            .checked_mul(self.elem_size)
            .and_then(|body| body.checked_add(len_start + 32))
            .ok_or_else(|| perp_err("batch: array length out of range"))?;
        if input.len() < need {
            return Err(perp_err("batch: array length exceeds calldata"));
        }
        Ok(len)
    }
}

/// Where the two dynamic arrays of a modify selector live (v46 B, `docs/perpdex-v46-spec.md`
/// §7.1): `cancelOrderIds` (`bytes32[]`) and then `newOrders` (`PlaceItem[]`), so both lengths can
/// be read **before** ABI decoding, each through [`BatchArrayLayout::checked_len`].
///
/// The first array is read as any batch array (its canonical tail sits right after the head). The
/// second one's canonical tail is built FROM the first one's length — `first_tail + 0x20 + 32·Nc`,
/// the end of the first array's body — so a canonical encoder's layout is the only one accepted
/// and the second length word is held to the calldata exactly like the first.
#[derive(Clone, Copy, Debug)]
pub struct ModifyLayout {
    /// 0-based head word of `cancelOrderIds`, counted after the selector.
    pub cancel_head_word: usize,
    /// 0-based head word of `newOrders`.
    pub orders_head_word: usize,
    /// Canonical offset of `cancelOrderIds`' tail: the head's size, `head_words * 32`.
    pub cancel_tail_offset: usize,
}

/// `modifyOrders(uint8,bytes32[],PlaceItem[])` — three head words (`mode`, then the two array
/// offsets); `cancelOrderIds` is the first dynamic argument, its tail at 3*32 = 0x60.
pub const MODIFY_DIRECT_LAYOUT: ModifyLayout = ModifyLayout {
    cancel_head_word: 1,
    orders_head_word: 2,
    cancel_tail_offset: 0x60,
};

/// `modifyOrdersSigned(address,uint8,uint64,uint64,uint8,bytes32[],PlaceItem[],bytes)` — eight
/// head words; `cancelOrderIds` (word 5) is the first dynamic argument, its tail at 8*32 = 0x100;
/// `newOrders` is word 6.
pub const MODIFY_SIGNED_LAYOUT: ModifyLayout = ModifyLayout {
    cancel_head_word: 5,
    orders_head_word: 6,
    cancel_tail_offset: 0x100,
};

impl ModifyLayout {
    /// `(Nc, Np)`, the two declared lengths, read without decoding and each backed by real
    /// calldata bytes (see [`BatchArrayLayout::checked_len`] for why that gates the decode too).
    pub fn checked_lens(&self, input: &[u8]) -> Result<(usize, usize), PerpError> {
        let nc = BatchArrayLayout {
            head_word: self.cancel_head_word,
            tail_offset: self.cancel_tail_offset,
            elem_size: 32,
        }
        .checked_len(input)?;
        // `checked_len` proved `0x20 + 32·Nc` bytes past the first tail exist, so this cannot
        // overflow; checked anyway, like every calldata-derived size here.
        let orders_tail = nc
            .checked_mul(32)
            .and_then(|body| body.checked_add(self.cancel_tail_offset + 0x20))
            .ok_or_else(|| perp_err("batch: array length out of range"))?;
        let np = BatchArrayLayout {
            head_word: self.orders_head_word,
            tail_offset: orders_tail,
            elem_size: PLACE_ITEM_ENCODED_LEN,
        }
        .checked_len(input)?;
        Ok((nc, np))
    }
}

/// The two array lengths of `updateIndexPrices(uint64[],uint64[],uint64)`, `(marketIds,
/// indexPrices)`: three head words, then the arrays in that order. Read like a modify's
/// ([`ModifyLayout::checked_lens`]): canonical offsets only, each length backed by calldata.
pub fn price_batch_lens(input: &[u8]) -> Result<(usize, usize), PerpError> {
    const IDS_TAIL: usize = 0x60;
    let ids = BatchArrayLayout { head_word: 0, tail_offset: IDS_TAIL, elem_size: 32 }
        .checked_len(input)?;
    // `checked_len` proved `0x20 + 32·ids` bytes past the first tail exist: no overflow.
    let prices_tail = IDS_TAIL + 0x20 + 32 * ids;
    let prices = BatchArrayLayout { head_word: 1, tail_offset: prices_tail, elem_size: 32 }
        .checked_len(input)?;
    Ok((ids, prices))
}

/// Up-front gas of a modify: `BASE_BATCH_GAS + Nc * CANCEL_ORDER_GAS + Np * PLACE_ORDER_GAS`
/// (spec Q27) — one batch envelope, each item at its single-order selector's price. Saturating,
/// like [`batch_gas`].
#[inline]
pub fn modify_gas(nc: usize, np: usize) -> u64 {
    BASE_BATCH_GAS
        .saturating_add((nc as u64).saturating_mul(CANCEL_ORDER_GAS))
        .saturating_add((np as u64).saturating_mul(PLACE_ORDER_GAS))
}

/// The up-front gas of the dynamic-cost batch selectors, computed from the **pre-decode** array
/// length; `None` for every other selector.
///
/// `None` is also returned when the length word cannot be trusted ([`BatchArrayLayout::checked_len`]
/// failed) **or when it exceeds the selector's `MAX_BATCH_*` cap**. In both cases only the envelope
/// floor is charged and the batch handler turns the very same defensive read (or
/// [`check_batch_len`]) into a clean `Error(string)` revert — no work happens on either path, so
/// per-item gas must not be billed for it. Without the cap check an `N = 257` cancel batch would be
/// charged `20_000 + 257 * 80_000 ≈ 20.6M` gas for a call that reverts having done nothing.
///
/// The cap is applied to the PRE-DECODE length only to size the charge; the authoritative
/// enforcement stays on the DECODED length in [`check_batch_len`] (a legal-but-non-minimal encoding
/// can therefore never fail a valid batch).
///
/// The per-item unit is taken straight from the single call's cost (`CANCEL_ORDER_GAS`,
/// `PLACE_ORDER_GAS`, `UPDATE_INDEX_PRICE_GAS`) — never a re-invented number.
///
/// `_fork`: no fork has repriced a batch yet. A fork that changes a per-item price must change it
/// here as well as in the selector table, or a batch keeps the old price; the wrapped path
/// (`asSubAccount`) then follows, since it asks this function.
pub fn batch_dynamic_gas(selector: [u8; 4], _fork: PerpFork, input: &[u8]) -> Option<u64> {
    // v46 B: the modify selectors bill both lists (spec Q27), under the same rules — the floor
    // only when either length word is untrustworthy or over its cap.
    let modify = if selector == modifyOrdersCall::SELECTOR {
        Some(MODIFY_DIRECT_LAYOUT)
    } else if selector == modifyOrdersSignedCall::SELECTOR {
        Some(MODIFY_SIGNED_LAYOUT)
    } else {
        None
    };
    if let Some(layout) = modify {
        let (nc, np) = layout.checked_lens(input).ok()?;
        if nc > MAX_BATCH_CANCEL || np > MAX_BATCH_PLACE {
            return None;
        }
        return Some(modify_gas(nc, np));
    }
    // v47: one unit per market; the floor also when the two lengths differ, which reverts before
    // any work.
    if selector == updateIndexPricesCall::SELECTOR {
        let (ids, prices) = price_batch_lens(input).ok()?;
        return (ids == prices && ids <= MAX_BATCH_PRICE_MARKETS)
            .then(|| batch_gas(ids, UPDATE_INDEX_PRICE_GAS));
    }
    let (layout, unit, max) = if selector == batchCancelOrdersCall::SELECTOR {
        (CANCEL_DIRECT_LAYOUT, CANCEL_ORDER_GAS, MAX_BATCH_CANCEL)
    } else if selector == batchCancelOrdersSignedCall::SELECTOR {
        (CANCEL_SIGNED_LAYOUT, CANCEL_ORDER_GAS, MAX_BATCH_CANCEL)
    } else if selector == batchPlaceOrdersCall::SELECTOR {
        (PLACE_DIRECT_LAYOUT, PLACE_ORDER_GAS, MAX_BATCH_PLACE)
    } else if selector == batchPlaceOrdersSignedCall::SELECTOR {
        (PLACE_SIGNED_LAYOUT, PLACE_ORDER_GAS, MAX_BATCH_PLACE)
    } else {
        return None;
    };
    let n = layout.checked_len(input).ok()?;
    if n > max {
        // Over the cap: the call reverts in `check_batch_len` having done ZERO work — bill the
        // envelope floor, not N items.
        return None;
    }
    Some(batch_gas(n, unit))
}

/// Pre-loop length gate on the **decoded** array: an empty or oversized batch reverts the whole
/// call. Both faults are pre-write (validate-then-apply), so the call's undo backstop has nothing
/// to roll back.
pub fn check_batch_len(n: usize, max: usize, what: &str) -> Result<(), PerpError> {
    if n == 0 {
        return Err(perp_err(format!("{what}: empty batch")));
    }
    if n > max {
        return Err(perp_err(format!("{what}: batch too large (max {max})")));
    }
    Ok(())
}

/// The modify selectors' length gate (spec Q26), on the **decoded** lengths like
/// [`check_batch_len`]: at least one item in all, at most [`MAX_BATCH_CANCEL`] cancels and at most
/// [`MAX_BATCH_PLACE`] new orders; either list may be empty. Pre-write.
pub fn check_modify_lens(nc: usize, np: usize, what: &str) -> Result<(), PerpError> {
    if nc == 0 && np == 0 {
        return Err(perp_err(format!("{what}: empty batch")));
    }
    if nc > MAX_BATCH_CANCEL {
        return Err(perp_err(format!("{what}: too many cancels (max {MAX_BATCH_CANCEL})")));
    }
    if np > MAX_BATCH_PLACE {
        return Err(perp_err(format!("{what}: too many orders (max {MAX_BATCH_PLACE})")));
    }
    Ok(())
}

// ── Status vocabulary ─────────────────────────────────────────────────────────

/// Byte 0 of a status record.
///
/// 3 and 4 were `Aborted` / `NotAttempted` until T4 (abort-forward); retired, never reused. A
/// post-write item failure now reverts the whole call, so no record is written for it.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PerpBatchTag {
    /// Genuine per-item reject — decided before the item's first write (write-clean and
    /// log-clean), the loop continued.
    Rejected = 0,
    /// Accepted and still LIVE: the cancel removed the order, or the placement **rests** in the book
    /// (`Open` / `PartiallyFilled`). For a placement the `orderId` field is the id it rests under.
    Accepted = 1,
    /// Accepted and TERMINAL — `batchPlaceOrders` only: the placement reached a terminal status and
    /// left no resting record, i.e. it fully filled (`Filled`) or its remainder `Expired` — an
    /// IOC / market remainder, or that of any order self-trade prevention stopped (a GTC
    /// included). The rule is exactly `OrderStatus::is_terminal()`; which flavour it was, and the
    /// fill prices/quantities, come from the `Trade` / `PositionChanged` / `OrderExpired` logs (a
    /// terminal order is deleted from the order map, so `getOrder` cannot answer it). Never
    /// produced by `batchCancelOrders`.
    Filled = 2,
}

/// Byte 33 of a status record — the numeric reason. **Never** an error string: batch results must
/// not carry `format!`/`{:?}` output.
///
/// The user-reject bands are **partitioned by path**, so a client only ever sees its own selector's
/// band:
///   `0` none · `1..=15` cancel-path rejects · `16..=63` place-path rejects ·
///   `253..=255` path-independent engine codes (arith guard / invariant / catch-all).
/// That is why `PlaceUnknownMarket` is 16 rather than reusing
/// [`UnknownMarket`](Self::UnknownMarket) = 4 — the two selectors never share a reject code.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PerpBatchReason {
    /// No reason — the item was accepted.
    None = 0,
    /// `cancelOrder: order not found`
    OrderNotFound = 1,
    /// `cancelOrder: not owner`
    NotOwner = 2,
    /// `cancelOrder: order not cancellable`
    NotCancellable = 3,
    /// `cancelOrder: unknown market`
    UnknownMarket = 4,
    /// `cancelOrder: api key not permitted for this market`
    /// (`account::signing::CANCEL_KEY_MARKET_REJECT`) — a signed cancel item
    /// (`batchCancelOrdersSigned`, `modifyOrdersSigned`) whose TARGET's market is outside the
    /// signing key's whitelist (v46 D). Decided after the absent / foreign / conditional checks
    /// (1–3), which keep their codes.
    ///
    /// ⚠️ ABI CHANGE (v46, D): a new reason value a status decoder must learn.
    KeyMarketNotPermitted = 5,
    /// `placeOrder: unknown market`
    PlaceUnknownMarket = 16,
    /// `placeOrder: market halted` (`trading::MARKET_HALTED_REJECT`) — the market's EFFECTIVE
    /// trading status (its own or the global one, whichever is stricter) is halted.
    ///
    /// ⚠️ RENAMED (emergency stop): `MarketNotActive`, for `placeOrder: market not active` — the
    /// former `updateMarket(active = false)`. Same code, same cause; only the text moved.
    MarketHalted = 17,
    /// `placeOrder: invalid side`
    InvalidSide = 18,
    /// `placeOrder: invalid orderType`
    InvalidOrderType = 19,
    /// `placeOrder: invalid tif`
    InvalidTif = 20,
    /// `placeOrder: quantity below minimum`
    QuantityBelowMinimum = 21,
    /// `placeOrder: quantity exceeds maximum`
    QuantityAboveMaximum = 22,
    /// `placeOrder: quantity not multiple of step_size`
    QuantityStepSize = 23,
    /// `placeOrder: limit order price must be > 0`
    PriceZero = 24,
    /// `placeOrder: price exceeds maximum`
    PriceAboveMaximum = 25,
    /// `placeOrder: price not multiple of tick_size`
    PriceTickSize = 26,
    /// `placeOrder: PostOnly order would match`
    PostOnlyWouldMatch = 27,
    /// `placeOrder: FOK order cannot be fully filled`
    FokUnfillable = 28,
    /// `placeOrder: insufficient perp wallet for margin` — the resting-margin reject in
    /// `rest_in_book`, and the taker's fills+rest / post-auto-cancel wallet-cover reject in
    /// `finalize_compute` — its cross twin `placeOrder: -2019 Margin is insufficient. The available
    /// balance does not cover the order` (`trading::CROSS_INSUFFICIENT_MARGIN_REJECT`, an order on
    /// a position CROSSED in force), and J6's `trading::ISOLATED_SILO_CASH_REJECT`.
    InsufficientMargin = 29,
    /// `placeOrder: open would breach maintenance margin` — the K9 open-into-insolvency guard — and
    /// its account-level twin, the cross J1 refusal (`trading::CROSS_MAINTENANCE_REJECT`).
    OpenIntoInsolvency = 30,
    /// `placeOrder: fee recipient not initialised`
    FeeRecipientNotSet = 31,
    /// `placeOrder: tif not allowed for market order` — the `(orderType, tif)` pair is not a
    /// product: FOK or PostOnly on a MARKET order. Distinct from [`Self::InvalidTif`], which means
    /// the tif byte itself is out of range.
    TifNotAllowedForOrderType = 32,
    /// `placeOrder: max open orders reached` — the item would REST (GTC / PostOnly) and its owner
    /// already holds `algo::MAX_OPEN_ORDERS_PER_MARKET` open orders in that market (book orders on
    /// both sides, earlier items of this batch included, plus untriggered conditionals).
    MaxOpenOrders = 33,
    /// `placeOrder: invalid self-trade prevention mode` — `flags` bits 3:2 = `0b11`, the reserved
    /// mode. Distinct from an unknown bit (which lands in [`Self::Other`]): the bit IS known, its
    /// value is not.
    InvalidStpMode = 34,
    /// `placeOrder: -2023 User in liquidation mode now. …` (`trading::IN_LIQUIDATION_REJECT`) — the
    /// owner's account is in liquidation and the item is not reduce-only (owner decision Q11).
    ///
    /// ⚠️ ABI CHANGE (cross P2): a new reason value a status decoder must learn. Set by cross
    /// liquidation (P3), reachable since the cross flip.
    UserInLiquidation = 35,
    /// `placeOrder: market is reduce-only; only reduce-only orders are accepted`
    /// (`trading::MARKET_REDUCE_ONLY_REJECT`) — the market's EFFECTIVE trading status is
    /// reduce-only and the item does not carry the reduce-only flag.
    ///
    /// ⚠️ ABI CHANGE (emergency stop): a new reason value a status decoder must learn.
    MarketReduceOnly = 36,
    /// `placeOrder: notional below minimum` (`trading::MIN_NOTIONAL_REJECT`) — the item does not
    /// carry the reduce-only flag and is worth less than the market's minimum order notional
    /// (`getMarketMinNotional`), valued at the less aggressive of its limit and the mark (a
    /// market item at the mark), capped at `maxPrice`. Every item of a batch is valued against the
    /// same mark: nothing in a batch can move it.
    ///
    /// ⚠️ ABI CHANGE (v44, V4): a new reason value a status decoder must learn.
    NotionalBelowMinimum = 37,
    /// `placeOrder: market price is stale; only reduce-only orders are accepted`
    /// (`trading::MARKET_PRICE_STALE_REJECT`) — the item's own market is STALE (its mark's window
    /// more than `STALE_PRICE_INTERVALS` × `priceUpdateInterval` old, or never pushed;
    /// `getPriceStaleness`) and the item does not carry the reduce-only flag, nor is it a
    /// non-resting order that only closes (IOC / FOK / market, closing side, quantity ≤ the
    /// position). Judged after the market status and the side / type / tif decode, before every
    /// size and price check (v46 C).
    ///
    /// ⚠️ ABI CHANGE (v46, C): a new reason value a status decoder must learn.
    MarketPriceStale = 38,
    /// `placeOrder: api key not permitted for this market`
    /// (`account::signing::PLACE_KEY_MARKET_REJECT`) — a signed place item
    /// (`batchPlaceOrdersSigned`, `modifyOrdersSigned`) on a market outside the signing key's
    /// whitelist (v46 D). Checked first in the item, before every placement rule.
    ///
    /// ⚠️ ABI CHANGE (v46, D): a new reason value a status decoder must learn.
    PlaceKeyMarketNotPermitted = 39,
    /// `placeOrder: a cross market's price is stale; only reduce-only orders are accepted`
    /// (`trading::CROSS_MARKET_PRICE_STALE_REJECT`) — the owner holds a CROSSED position or book
    /// orders on a STALE market that is not halted, so every item without the reduce-only flag is
    /// refused, on any market and whatever its margin type, unless it only closes (as for 38).
    /// Judged after `-2023` (35); an item on a stale market of its own reports 38 first (v46 C).
    /// Re-judged per item: an earlier item that removed the stale exposure lets the later ones
    /// pass.
    ///
    /// ⚠️ ABI CHANGE (v46, C): a new reason value a status decoder must learn.
    CrossMarketPriceStale = 40,
    /// An arithmetic overflow: `arithmetic overflow (<site>)` (`perp_core::error::perp_overflow`,
    /// matched by its prefix before any other text test, so a site name can never bleed into another
    /// code). The legacy structural texts (`… overflow` / `… underflow` / `exceeds i64…`) are kept
    /// for the remaining caps (`perp wallet: …`). Path-independent, hence the engine band.
    ///
    /// ⚠️ Intended change (T2, H11b): the texts that used to read `… exceeds u64` — `math: value`,
    /// `math: trading fee`, `math: assuming price`, `math: position initial margin`, `math: initial
    /// margin` (gone since E13), `math: entry price`, `math: bankruptcy price` and the getAccount*
    /// narrowing — fell through to [`Self::Other`] (255) and report this code now. Every other
    /// overflow text was already 253.
    ArithmeticGuard = 253,
    /// An `[INVARIANT] `-prefixed error (`perp_invariant_err`) raised BEFORE the item's first
    /// write, so it is a per-item [`PerpBatchTag::Rejected`]. One raised after a write reverts the
    /// whole call instead (no record), which is where most invariants fire.
    Invariant = 254,
    /// Anything not in the table above.
    Other = 255,
}

/// Maps an item error onto its numeric reason code.
///
/// This is a **reporting-only** mapping: it never decides control flow. Whether an item is a
/// per-item reject or reverts the whole call is decided at runtime from the perp write counter
/// (see [`drive_batch`]), exactly so that this table cannot silently change semantics. An unrecognised
/// message degrades to [`PerpBatchReason::Other`]; `reason_code_table_is_pinned` in the trading
/// tests pins each mapping so a message rename fails loudly instead of silently.
pub fn reason_code(err: &PerpError) -> PerpBatchReason {
    let msg = match err {
        PerpError::Reject(msg) => msg.as_str(),
        _ => return PerpBatchReason::Other,
    };
    if msg.starts_with("[INVARIANT] ") {
        return PerpBatchReason::Invariant;
    }
    // An arithmetic overflow (`perp_overflow`), by its prefix and BEFORE the `placeOrder: ` strip and
    // the cancel-path `contains` tests: its site text ("placeOrder: total buy qty") must never be
    // read as another code.
    if msg.starts_with(perp_core::error::OVERFLOW_REJECT_PREFIX) {
        return PerpBatchReason::ArithmeticGuard;
    }
    // Place path FIRST, and by prefix: every reject `place_order_core` raises is prefixed
    // `placeOrder: `, and some of its texts ("unknown market") also appear on the cancel path. The
    // strip_prefix arm returns unconditionally, so the two bands can never bleed into each other.
    if let Some(rest) = msg.strip_prefix("placeOrder: ") {
        return place_reason(rest);
    }
    // v46 D: the signed cancel's scope refusal, matched exactly (it contains none of the four
    // `contains` strings below, and must never be read as one of them).
    if msg == crate::account::signing::CANCEL_KEY_MARKET_REJECT {
        return PerpBatchReason::KeyMarketNotPermitted;
    }
    // Cancel path (`cancel_order_core`): all four are pure reads, hence write-clean.
    if msg.contains("order not found") {
        PerpBatchReason::OrderNotFound
    } else if msg.contains("not owner") {
        PerpBatchReason::NotOwner
    } else if msg.contains("order not cancellable") {
        PerpBatchReason::NotCancellable
    } else if msg.contains("unknown market") {
        PerpBatchReason::UnknownMarket
    } else if is_arith_guard(msg) {
        // Settlement's own guards ("settlement: … overflow", "perp wallet: …", …) are reachable from
        // the place path without the `placeOrder: ` prefix.
        PerpBatchReason::ArithmeticGuard
    } else {
        PerpBatchReason::Other
    }
}

/// Place-path reason table, applied to the message with its `placeOrder: ` prefix stripped.
fn place_reason(rest: &str) -> PerpBatchReason {
    match rest {
        "unknown market" => PerpBatchReason::PlaceUnknownMarket,
        r if Some(r) == crate::trading::MARKET_HALTED_REJECT.strip_prefix("placeOrder: ") => {
            PerpBatchReason::MarketHalted
        }
        r if Some(r)
            == crate::trading::MARKET_REDUCE_ONLY_REJECT.strip_prefix("placeOrder: ") =>
        {
            PerpBatchReason::MarketReduceOnly
        }
        "invalid side" => PerpBatchReason::InvalidSide,
        "invalid orderType" => PerpBatchReason::InvalidOrderType,
        "invalid tif" => PerpBatchReason::InvalidTif,
        "tif not allowed for market order" => PerpBatchReason::TifNotAllowedForOrderType,
        "quantity below minimum" => PerpBatchReason::QuantityBelowMinimum,
        "quantity exceeds maximum" => PerpBatchReason::QuantityAboveMaximum,
        "quantity not multiple of step_size" => PerpBatchReason::QuantityStepSize,
        "limit order price must be > 0" => PerpBatchReason::PriceZero,
        "price exceeds maximum" => PerpBatchReason::PriceAboveMaximum,
        "price not multiple of tick_size" => PerpBatchReason::PriceTickSize,
        "PostOnly order would match" => PerpBatchReason::PostOnlyWouldMatch,
        "FOK order cannot be fully filled" => PerpBatchReason::FokUnfillable,
        "insufficient perp wallet for margin" => PerpBatchReason::InsufficientMargin,
        // Its cross twin (an order on a position CROSSED in force), with Binance's `-2019`.
        r if Some(r)
            == crate::trading::CROSS_INSUFFICIENT_MARGIN_REJECT.strip_prefix("placeOrder: ") =>
        {
            PerpBatchReason::InsufficientMargin
        }
        // J6 (cross margin): the isolated silo's cash is not in the wallet — the same cause.
        r if Some(r)
            == crate::trading::ISOLATED_SILO_CASH_REJECT.strip_prefix("placeOrder: ") =>
        {
            PerpBatchReason::InsufficientMargin
        }
        "open would breach maintenance margin" => PerpBatchReason::OpenIntoInsolvency,
        // J1 (cross margin): the account-level twin of the K9 guard above — the same cause.
        r if Some(r)
            == crate::trading::CROSS_MAINTENANCE_REJECT.strip_prefix("placeOrder: ") =>
        {
            PerpBatchReason::OpenIntoInsolvency
        }
        "fee recipient not initialised" => PerpBatchReason::FeeRecipientNotSet,
        "max open orders reached" => PerpBatchReason::MaxOpenOrders,
        "invalid self-trade prevention mode" => PerpBatchReason::InvalidStpMode,
        r if Some(r) == crate::trading::IN_LIQUIDATION_REJECT.strip_prefix("placeOrder: ") => {
            PerpBatchReason::UserInLiquidation
        }
        r if Some(r) == crate::trading::MIN_NOTIONAL_REJECT.strip_prefix("placeOrder: ") => {
            PerpBatchReason::NotionalBelowMinimum
        }
        // v46 C: the stale-price guard, the item's own market and the account-wide rule.
        r if Some(r)
            == crate::trading::MARKET_PRICE_STALE_REJECT.strip_prefix("placeOrder: ") =>
        {
            PerpBatchReason::MarketPriceStale
        }
        r if Some(r)
            == crate::trading::CROSS_MARKET_PRICE_STALE_REJECT.strip_prefix("placeOrder: ") =>
        {
            PerpBatchReason::CrossMarketPriceStale
        }
        // v46 D: a signed item on a market outside its key's whitelist.
        r if Some(r)
            == crate::account::signing::PLACE_KEY_MARKET_REJECT.strip_prefix("placeOrder: ") =>
        {
            PerpBatchReason::PlaceKeyMarketNotPermitted
        }
        other if is_arith_guard(other) => PerpBatchReason::ArithmeticGuard,
        _ => PerpBatchReason::Other,
    }
}

/// A checked-arithmetic guard message: an `arithmetic overflow (<site>)` ([`reason_code`] already
/// returns on that prefix; it is repeated here so the predicate is complete on its own), or one of
/// the legacy structural texts the remaining caps still use (`perp wallet: balance overflow`,
/// `… exceeds i64::MAX`). Reporting-only, like the whole table.
fn is_arith_guard(msg: &str) -> bool {
    msg.starts_with(perp_core::error::OVERFLOW_REJECT_PREFIX)
        || msg.ends_with("overflow")
        || msg.ends_with("underflow")
        || msg.contains("exceeds i64")
}

/// Index-aligned status blob: `n` fixed-width [`BATCH_STATUS_RECORD_LEN`]-byte records in input
/// order.
#[derive(Debug)]
pub struct BatchStatusBlob(Vec<u8>);

impl BatchStatusBlob {
    /// Allocates for exactly `n` records. `n` is already bounded by `MAX_BATCH_*` here.
    pub fn with_capacity(n: usize) -> Self {
        Self(Vec::with_capacity(n * BATCH_STATUS_RECORD_LEN))
    }

    /// Appends one record: `tag(1) || order_id(32) || reason(1)`.
    pub fn push(&mut self, tag: PerpBatchTag, order_id: &[u8; 32], reason: PerpBatchReason) {
        self.0.push(tag as u8);
        self.0.extend_from_slice(order_id);
        self.0.push(reason as u8);
    }

    /// Number of records appended so far.
    pub fn len(&self) -> usize {
        self.0.len() / BATCH_STATUS_RECORD_LEN
    }

    /// True when no record has been appended.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The raw blob.
    pub fn into_bytes(self) -> Vec<u8> {
        self.0
    }
}

// ── Driver ────────────────────────────────────────────────────────────────────

/// What [`drive_batch`] observed, on top of the encoded blob.
///
/// `accepted` exists for callers that must reconcile a resource against "how many items really
/// happened": `batchPlaceOrders` advances the per-user order nonce by exactly the number of ids
/// the batch consumed, which is the accepted count. Cancel ignores it.
#[derive(Debug)]
pub struct BatchRun {
    /// The index-aligned status blob, `n * BATCH_STATUS_RECORD_LEN` bytes.
    pub statuses: Vec<u8>,
    /// How many items returned `Ok` (tags [`PerpBatchTag::Accepted`] / [`PerpBatchTag::Filled`]).
    pub accepted: usize,
}

/// The error the whole call reverts with when item `k` (0-based, calldata order) failed with
/// `Reject(msg)` after it had started writing (amendment A8): `batch item {k}: {msg}`, so a caller
/// can tell WHICH item failed (there is no statuses blob on a revert). An `[INVARIANT] ` prefix
/// stays first — `[INVARIANT] batch item {k}: {rest}` — because that prefix is how a revert reads
/// as an engine bug. Any other variant passes through untouched.
pub(crate) fn batch_item_error(k: usize, e: PerpError) -> PerpError {
    const INVARIANT: &str = "[INVARIANT] ";
    match e {
        PerpError::Reject(msg) => PerpError::Reject(match msg.strip_prefix(INVARIANT) {
            Some(rest) => format!("{INVARIANT}batch item {k}: {rest}"),
            None => format!("batch item {k}: {msg}"),
        }),
        other => other,
    }
}

/// Runs `n` items in strict calldata order and encodes an index-aligned status blob.
///
/// * `Ok((tag, id))` → that tag, reason `None`.
/// * `Err(Reject)` with the perp write counter **unchanged** → a genuine per-item reject: record
///   `Rejected` (with `echo_id(k)` and the numeric reason) and continue. Nothing inside an item
///   rolls back and `perp_write_count` is never decremented within an item, which is what makes
///   the delta a sound witness: a reject that wrote nothing contributes zero keys to the block
///   delta and is invisible to the commitment.
/// * `Err(Reject)` with the counter **bumped** → the item wrote and then failed: return
///   [`batch_item_error`]`(k, e)` at once, with no flush. The call shell's checkpoint, taken
///   before [`storage::begin_batch_ws`], reverts every item of the call and detaches the unflushed
///   working set (the store's `Undo::BatchBegin`); a signed batch's sticky signature burn is
///   re-applied and survives (owner decision 4). The shell counts it as a write-then-revert
///   (`PERP_WRITE_THEN_REVERT_COUNT`, naming the batch selector).
/// * Any other `Err` (`Fatal`, a shell-only variant) → propagated untouched, the same no-flush exit.
///
/// `echo_id(k)` supplies the id recorded for a `Rejected` item: `batchCancelOrders` echoes the
/// input `orderIds[k]`, `batchPlaceOrders` zero (a rejected placement consumed no id).
///
/// The witness is `perp_write_count`, NOT `perp_undo_len`: the latter misses working-set writes
/// (recorded only at the attach), dedups snapshot keys within the shared epoch, and counts
/// touched / settle marks, which are not writes.
pub fn drive_batch<H, EchoFn, ItemFn>(
    context: &mut H,
    initiator: Address,
    n: usize,
    echo_id: EchoFn,
    mut run_item: ItemFn,
) -> Result<BatchRun, PerpError>
where
    H: PerpHost,
    EchoFn: Fn(usize) -> [u8; 32],
    ItemFn: FnMut(&mut H, usize) -> Result<(PerpBatchTag, [u8; 32]), PerpError>,
{
    // A batch acts for exactly ONE initiator: hold its account/position/order-lists in a
    // batch-scoped local working-set so per-item reads/writes stay cache-local, flushed to the main
    // store ONCE below. Orderbook + all non-initiator state are NOT hoisted (they route to main
    // through the un-owned accessor path). Net write-set is identical → commitment byte-identical.
    storage::begin_batch_ws(context, initiator);
    let mut blob = BatchStatusBlob::with_capacity(n);
    let mut accepted = 0usize;
    for k in 0..n {
        // Runtime write-clean witness, snapshotted per item (NOT a string match on the error).
        let writes_before = context.perp_write_count();
        match run_item(context, k) {
            Ok((tag, order_id)) => {
                accepted += 1;
                blob.push(tag, &order_id, PerpBatchReason::None);
            }
            // Write-clean: HL-style per-item reject, the batch carries on.
            Err(e @ PerpError::Reject(_)) if context.perp_write_count() == writes_before => {
                blob.push(PerpBatchTag::Rejected, &echo_id(k), reason_code(&e));
            }
            // After its first write (or not a Reject at all): the WHOLE call reverts. No flush —
            // see the doc above.
            Err(e) => return Err(batch_item_error(k, e)),
        }
    }
    debug_assert_eq!(blob.len(), n, "status blob must stay index-aligned");
    // Reached only when EVERY item ran to an outcome (accepted, or rejected write-clean): flush the
    // initiator's working-set into the main store. Rejected items are write-clean, so nothing to
    // restore. The early return above skips this on purpose: the shell rolls the call back to its
    // savepoint, taken before `begin_batch_ws`, which detaches the unflushed working set.
    storage::flush_batch_ws(context);
    Ok(BatchRun { statuses: blob.into_bytes(), accepted })
}
