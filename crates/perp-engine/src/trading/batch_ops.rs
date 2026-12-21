use super::*;

// ── Batch cancel (Phase 1) ───────────────────────────────────────────────────
//
// The shell lives in `crate::batch`: pre-decode length reading, the up-front gas bound, the
// numeric reason codes, the 34-byte status records and the item driver — all selector-agnostic,
// so `batchPlaceOrders` (Phase 2) reuses them with a different per-item closure.
//
// `cancel_order_core` is reused VERBATIM: no forked matching, settlement or margin logic. All four
// of its genuine rejects (order not found / not owner / not cancellable / unknown market) are pure
// reads, which is why cancel is the clean unit to build the shell on — a rejected item marks no
// typed-store key dirty, contributes zero keys to the block delta, and is invisible to the
// commitment.
//
// The batch contract (see the `batch` module docs; T4): a per-item reject decided before the item
// writes is a `Rejected` record and the loop carries on; an item that fails after it started
// writing (an engine fault — the cancel path's `[INVARIANT]` stale-BBO guard, say) reverts the
// WHOLE call, `batch item {k}: …`, with no statuses and no logs. Everything else that reverts the
// whole call is checked before the loop and is pre-write (validate-then-apply): bad calldata,
// `N == 0`, `N > MAX_BATCH_CANCEL`, gas (in `run_perp_dex_call`), `depth() > 1` (likewise), and —
// for the signed variant — signature/recvWindow/api-key/replay failures.

/// `batchCancelOrders(bytes32[] orderIds) returns (bytes statuses)`
///
/// Cancels each id in strict calldata order on behalf of `caller`. Returns the index-aligned status
/// blob; see [`batch`] for the record layout.
pub fn run_batch_cancel_orders<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    // Defensive pre-decode length read, repeated here on purpose: the gas path in
    // `run_perp_dex_call` must not be the only thing that distrusts the declared length word, since
    // `abi_decode_validate` reserves capacity for it before looking at the calldata size.
    batch::CANCEL_DIRECT_LAYOUT.checked_len(input_bytes)?;
    let args = batchCancelOrdersCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("batchCancelOrders: invalid calldata"))?;
    let ids = args.orderIds;
    // MAX is enforced on the DECODED length (authoritative), so a legal-but-non-minimal encoding
    // cannot fail a valid batch.
    batch::check_batch_len(ids.len(), batch::MAX_BATCH_CANCEL, "batchCancelOrders")?;

    let run = batch::drive_batch(
        context,
        caller,
        ids.len(),
        |k| ids[k].0,
        |ctx, k| {
            cancel_order_core(caller, ids[k].0, ctx).map(|_| (PerpBatchTag::Accepted, ids[k].0))
        },
    )?;
    Ok(Bytes::from(batchCancelOrdersCall::abi_encode_returns(
        &Bytes::from(run.statuses),
    )))
}

/// `batchCancelOrdersSigned(address account, uint8 keyId, uint64 timestamp, uint64 recvWindow, bytes32[] orderIds, bytes signature) returns (bytes statuses)`
///
/// ONE ed25519 signature authorises the whole batch. Canonical fixed-layout message, big-endian:
///
/// ```text
/// "perpdex_v1_batch_cancel"(23) || account(20) || keyId(1) || timestamp(8) || recvWindow(8)
///   || N(4) || N x orderId(32)
/// ```
///
/// `N` is inside the digest, so the batch's size, content and order cannot be tampered with.
pub fn run_batch_cancel_orders_signed<H: PerpHost>(
    input_bytes: &[u8],
    context: &mut H,
) -> Result<Bytes, PerpError> {
    batch::CANCEL_SIGNED_LAYOUT.checked_len(input_bytes)?;
    let args = batchCancelOrdersSignedCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("batchCancelOrdersSigned: invalid calldata"))?;
    let ids = args.orderIds;
    batch::check_batch_len(
        ids.len(),
        batch::MAX_BATCH_CANCEL,
        "batchCancelOrdersSigned",
    )?;

    // Same validation ORDER as the other signed entry points: api key → recvWindow → expiry →
    // verify. Every step below is a pure read, so any failure reverts the whole call write-clean.
    let api_key = storage::load_api_key(context, args.account, args.keyId)?
        .ok_or_else(|| perp_err("batchCancelOrdersSigned: no api key registered for account"))?;

    check_recv_window(context, args.timestamp, args.recvWindow)
        .map_err(|e| perp_err(format!("batchCancelOrdersSigned: {e}")))?;

    check_api_key_expiry(context, &api_key)
        .map_err(|e| perp_err(format!("batchCancelOrdersSigned: {e}")))?;

    let pubkey = api_key.pubkey;
    let msg = batch_cancel_message(
        context.chain_id(),
        args.account,
        args.keyId,
        args.timestamp,
        args.recvWindow,
        &ids,
    );
    verify_ed25519(&pubkey, &msg, &args.signature)
        .map_err(|e| perp_err(format!("batchCancelOrdersSigned: {e}")))?;

    // Replay guard is MANDATORY here, as on every signed selector: check before the loop
    // (duplicate → whole-call revert, pre-write) and burn immediately after verification,
    // UNCONDITIONALLY, before the first item runs. A batch needs it the most, because it returns
    // Ok on PARTIAL acceptance — an unburned signature would let a partially-accepted (or even an
    // all-rejected) batch be resubmitted and partly re-execute. The burn is a sticky write, so it
    // also survives a whole-transaction revert (a post-write item failure).
    let sig_hash: [u8; 32] = keccak256(args.signature.as_ref()).0;
    if storage::is_signature_seen(context, &sig_hash)? {
        return Err(perp_err(
            "batchCancelOrdersSigned: duplicate signature (already submitted)",
        ));
    }
    // ── last pre-loop fault has passed; the first write happens here ──
    storage::mark_signature_seen(context, &sig_hash, args.timestamp)?;
    gc_seen_buckets_best_effort(context)?;

    let account = args.account;
    let run = batch::drive_batch(
        context,
        account,
        ids.len(),
        |k| ids[k].0,
        |ctx, k| {
            // v46 D (spec Q57): the target's market in the key's scope — a write-clean reject,
            // reason 5.
            refuse_unless_key_permits_book_cancel(ctx, &api_key, account, &ids[k].0)?;
            cancel_order_core(account, ids[k].0, ctx).map(|_| (PerpBatchTag::Accepted, ids[k].0))
        },
    )?;
    Ok(Bytes::from(
        batchCancelOrdersSignedCall::abi_encode_returns(&Bytes::from(run.statuses)),
    ))
}

/// Canonical batch-cancel digest preimage — `HEADER` below is the header width, and the closing
/// `debug_assert_eq!` ties the total to it, so neither size is restated here:
/// `"perpdex_v1_batch_cancel" || chainId(8) || account(20) || keyId(1) || timestamp(8)
///  || recvWindow(8) || N(4) || N x orderId(32)`, all integers big-endian.
///
/// `N` is the DECODED id count, so a tampered length cannot be made to verify.
pub(crate) fn batch_cancel_message(
    chain_id: u64,
    account: Address,
    key_id: u8,
    timestamp: u64,
    recv_window: u64,
    ids: &[FixedBytes<32>],
) -> Vec<u8> {
    const TAG: &[u8; 23] = b"perpdex_v1_batch_cancel";
    const HEADER: usize = 23 + 8 + 20 + 1 + 8 + 8 + 4; // + chainId(8)
    let mut msg = Vec::with_capacity(HEADER + ids.len() * 32);
    msg.extend_from_slice(TAG);
    msg.extend_from_slice(&chain_id.to_be_bytes());
    msg.extend_from_slice(account.as_slice());
    msg.push(key_id);
    msg.extend_from_slice(&timestamp.to_be_bytes());
    msg.extend_from_slice(&recv_window.to_be_bytes());
    msg.extend_from_slice(&(ids.len() as u32).to_be_bytes());
    for id in ids {
        msg.extend_from_slice(id.as_slice());
    }
    msg
}

// ── Batch place (Phase 2) ────────────────────────────────────────────────────
//
// Same shell as batch cancel (`crate::batch`), same contract (a write-clean reject is per item, a
// post-write failure reverts the whole call), and `place_order_core` is reused unchanged — no
// forked matching, margin or settlement logic. Two things are specific to placement:
//
// 1. **orderId / nonce.** `save_order` has NO collision guard, so the id rule must be exact. The
//    direct path keeps using the per-user nonce chain, but it cannot call `peek_order_id` per item:
//    the bump is only persisted at the end, so every peek would hand back the SAME id. Instead the
//    base nonce is read once, item `k` derives from `base + ids_consumed_before_k`
//    ([`derive_order_id`], byte-identical math to the single-order path), and the nonce is committed
//    ONCE, advanced by exactly the number of items that consumed an id. **An id is consumed iff the
//    item was accepted.** A rejected item consumes nothing, so ids come out gapless and no later
//    batch can re-derive a live one. An item that fails after writing reverts the whole call, nonce
//    included, so the id it derived is free again — and safe to re-derive later, because nothing
//    written under it survived. The signed path never touches the nonce at all: `orderId[k] =
//    keccak256(signature || u32BE(k))`, distinct per index and bound to the one signature (the
//    single-order `keccak256(signature)` would collide across the N items); a signed id never
//    re-derives, because the signature stays burned.
//
// 2. **Two accepted tags.** `place_order_core` returns the taker order's final status:
//    `Open`/`PartiallyFilled` ⇒ it rests ⇒ [`PerpBatchTag::Accepted`]; anything terminal (fully
//    `Filled`, or an IOC/FOK/market remainder that `Expired`) ⇒ [`PerpBatchTag::Filled`], i.e. no
//    resting record was left. The `Trade` / `PositionChanged` logs carry the detail.
//
// A rejected item is log-clean as well as write-clean: after Phase 0 the `OrderPlaced` log is
// buffered and flushed at the first apply, which every genuine reject precedes.

/// `batchPlaceOrders(PlaceItem[] orders) returns (bytes statuses)`
///
/// Places each item in strict calldata order on behalf of `caller`; each item matches the book as
/// left by the previous one. Returns the index-aligned status blob; see [`batch`] for the record
/// layout. The `orderId` field is the placed id for an accepted item and ZERO for a rejected one
/// (no id was consumed, so none exists).
pub fn run_batch_place_orders<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    // Defensive pre-decode length read, repeated here on purpose (see `run_batch_cancel_orders`):
    // `abi_decode_validate` reserves capacity for the declared length before looking at the
    // calldata size, and one `PlaceItem` is 256 bytes, so the bound is 8× tighter than cancel's.
    batch::PLACE_DIRECT_LAYOUT.checked_len(input_bytes)?;
    let args = batchPlaceOrdersCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("batchPlaceOrders: invalid calldata"))?;
    let orders = args.orders;
    batch::check_batch_len(orders.len(), batch::MAX_BATCH_PLACE, "batchPlaceOrders")?;

    // Read the nonce ONCE. Nothing inside the loop can bump it: `load/save_user_nonce` is touched
    // only by `peek_order_id`/`commit_order_nonce`, whose other caller is the liquidation close —
    // and no liquidation can run from a placement (the auto-liq sweep lives in
    // `run_update_index_price`).
    let base_nonce = storage::load_user_nonce(context, caller)?;
    let mut ids_consumed = 0u64;
    // Q1: the batch-wide maker-touch budget (`batch::MAX_BATCH_MAKER_TOUCHES`).
    let mut touch_left = batch::MAX_BATCH_MAKER_TOUCHES;
    let run = batch::drive_batch(
        context,
        caller,
        orders.len(),
        // A rejected placement consumed no id: report zero.
        |_| [0u8; 32],
        |ctx, k| {
            let nonce = base_nonce
                .checked_add(ids_consumed)
                .ok_or_else(|| perp_overflow("placeOrder: order nonce"))?;
            let order_id = derive_order_id(caller, nonce);
            let tag = place_batch_item(ctx, caller, order_id, &orders[k], &mut touch_left)?;
            // Reached only on acceptance — a reject returned above and consumed no id.
            ids_consumed += 1;
            Ok((tag, order_id))
        },
    )?;
    debug_assert_eq!(run.accepted as u64, ids_consumed);
    commit_batch_order_nonce(context, caller, base_nonce, ids_consumed)?;
    Ok(Bytes::from(batchPlaceOrdersCall::abi_encode_returns(
        &Bytes::from(run.statuses),
    )))
}

/// `batchPlaceOrdersSigned(address account, uint8 keyId, uint64 timestamp, uint64 recvWindow, PlaceItem[] orders, bytes signature) returns (bytes statuses)`
///
/// ONE ed25519 signature authorises the whole batch. Canonical fixed-layout message, big-endian:
///
/// ```text
/// "perpdex_v1_batch_order"(22) || account(20) || keyId(1) || timestamp(8) || recvWindow(8)
///   || N(4) || N x [ marketId(8) || side(1) || price(8) || quantity(8) || orderType(1) || tif(1)
///                    || clientOrderId(16) ]
/// ```
///
/// `N` is inside the digest, so the batch's size, content and order cannot be tampered with.
/// Order ids are `keccak256(signature || u32BE(k))` — the per-user nonce is NOT used or advanced.
pub fn run_batch_place_orders_signed<H: PerpHost>(
    input_bytes: &[u8],
    context: &mut H,
) -> Result<Bytes, PerpError> {
    batch::PLACE_SIGNED_LAYOUT.checked_len(input_bytes)?;
    let args = batchPlaceOrdersSignedCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("batchPlaceOrdersSigned: invalid calldata"))?;
    let orders = args.orders;
    batch::check_batch_len(
        orders.len(),
        batch::MAX_BATCH_PLACE,
        "batchPlaceOrdersSigned",
    )?;

    // Same validation ORDER as every other signed entry point: api key → recvWindow → expiry →
    // verify → replay. Every step below is a pure read, so any failure reverts the whole call
    // write-clean.
    let api_key = storage::load_api_key(context, args.account, args.keyId)?
        .ok_or_else(|| perp_err("batchPlaceOrdersSigned: no api key registered for account"))?;

    check_recv_window(context, args.timestamp, args.recvWindow)
        .map_err(|e| perp_err(format!("batchPlaceOrdersSigned: {e}")))?;

    check_api_key_expiry(context, &api_key)
        .map_err(|e| perp_err(format!("batchPlaceOrdersSigned: {e}")))?;

    let pubkey = api_key.pubkey;
    let msg = batch_place_message(
        context.chain_id(),
        args.account,
        args.keyId,
        args.timestamp,
        args.recvWindow,
        &orders,
    );
    verify_ed25519(&pubkey, &msg, &args.signature)
        .map_err(|e| perp_err(format!("batchPlaceOrdersSigned: {e}")))?;
    // Verification already proved the length; re-taken as a fixed array so per-item id derivation
    // needs no allocation.
    let signature: [u8; 64] = args
        .signature
        .as_ref()
        .try_into()
        .map_err(|_| perp_err("batchPlaceOrdersSigned: signature must be 64 bytes"))?;

    // Replay guard is MANDATORY (see `run_batch_cancel_orders_signed`): a batch returns Ok on
    // partial acceptance, so an unburned signature would let a partially-accepted batch be
    // resubmitted and partly re-execute; the burn is sticky, so it survives a whole revert too. It
    // is also what keeps the signed id derivation collision-free across calls — the same signature
    // can never run twice.
    let sig_hash: [u8; 32] = keccak256(signature).0;
    if storage::is_signature_seen(context, &sig_hash)? {
        return Err(perp_err(
            "batchPlaceOrdersSigned: duplicate signature (already submitted)",
        ));
    }
    // ── last pre-loop fault has passed; the first write happens here ──
    storage::mark_signature_seen(context, &sig_hash, args.timestamp)?;
    gc_seen_buckets_best_effort(context)?;

    let account = args.account;
    // Q1: the batch-wide maker-touch budget, as on the direct path.
    let mut touch_left = batch::MAX_BATCH_MAKER_TOUCHES;
    let run = batch::drive_batch(
        context,
        account,
        orders.len(),
        // A rejected placement reports zero, as on the direct path.
        |_| [0u8; 32],
        |ctx, k| {
            // v46 D (spec Q57): the item's market in the key's scope — a write-clean reject,
            // reason 39.
            refuse_unless_key_permits_market(&api_key, orders[k].marketId, "placeOrder")?;
            let order_id = signed_batch_order_id(&signature, k as u32);
            let tag = place_batch_item(ctx, account, order_id, &orders[k], &mut touch_left)?;
            Ok((tag, order_id))
        },
    )?;
    Ok(Bytes::from(batchPlaceOrdersSignedCall::abi_encode_returns(
        &Bytes::from(run.statuses),
    )))
}

/// One batch item: `place_order_core` verbatim, plus the status → tag mapping.
///
/// `touch_left` is what the batch's maker-touch budget (`batch::MAX_BATCH_MAKER_TOUCHES`) has
/// left. The item gets the ordinary per-taker budget while that is the smaller, else what is left
/// under the batch's own reject string. EVERY item spends what its walk touched, accepted or
/// rejected: a reject after the walk (the cap's own, an unfillable FOK, a taker margin / tier
/// refusal, a refused GTC rest) writes nothing, but it did load and settle-compute up to 64 live
/// makers, and the budget bounds that compute. Were a rejected item free, a batch of 64 items that
/// each walk 64 makers and then reject would walk 4096 — the case the batch total exists to stop.
///
/// Shared with `modifyOrders(Signed)`'s new orders (`trading::modify`).
pub(super) fn place_batch_item<H: PerpHost>(
    context: &mut H,
    account: Address,
    order_id: [u8; 32],
    item: &PlaceItem,
    touch_left: &mut u32,
) -> Result<PerpBatchTag, PerpError> {
    let budget = if *touch_left >= MAX_TAKER_MAKER_TOUCHES {
        TouchBudget::SINGLE
    } else {
        TouchBudget {
            limit: *touch_left,
            reject_msg: batch::BATCH_TOUCH_CAP_REJECT,
        }
    };
    let mut touches = 0u32;
    let placed = place_order_core(
        account,
        order_id,
        item.marketId,
        item.side,
        item.price,
        item.quantity,
        item.orderType,
        item.tif,
        item.clientOrderId.0,
        item.flags,
        PlacementOrigin::Submitted,
        budget,
        &mut touches,
        context,
    );
    // Charged BEFORE the `?`: a rejected item pays for its walk too (see above).
    debug_assert!(touches <= budget.limit);
    *touch_left -= touches;
    let placed = placed?;
    Ok(if placed.status.is_terminal() {
        // Fully filled, or an IOC/FOK/market remainder that expired: accepted, but nothing rests.
        PerpBatchTag::Filled
    } else {
        PerpBatchTag::Accepted
    })
}

/// Persists the batch's single nonce advance: `base + accepted`.
///
/// Only accepted items consumed an id. A rejected item wrote nothing under its derived id, and an
/// item that failed after writing reverted the whole call — this advance included — so nothing
/// written under its id survives and a later batch may safely re-derive it.
///
/// Skips the write entirely when nothing was consumed, so an all-rejected batch contributes zero
/// keys to the block delta (a redundant same-value write would still mark the key dirty).
pub(super) fn commit_batch_order_nonce<H: PerpHost>(
    context: &mut H,
    account: Address,
    base_nonce: u64,
    accepted: u64,
) -> Result<(), PerpError> {
    if accepted == 0 {
        return Ok(());
    }
    // checked, NOT saturating: at `base_nonce == u64::MAX` a saturating add would clamp and leave
    // the nonce on a value already spent, so the next placement would re-derive a LIVE order id and
    // `save_order` (no collision guard) would silently overwrite it. Same guard the per-item
    // derivation in the loop uses, same message.
    let next = base_nonce
        .checked_add(accepted)
        .ok_or_else(|| perp_overflow("placeOrder: order nonce"))?;
    commit_order_nonce(context, account, next)
}

/// Signed-batch order id: `keccak256(signature(64) || k(4, big-endian))`.
///
/// Distinct per index and bound to the one signature. The single-order signed path uses the raw
/// `keccak256(signature)`, which would give all N items of a batch the SAME id.
/// `modifyOrdersSigned` derives its new orders' ids the same way, `k` the index in `newOrders`: a
/// signature is burned once whatever selector it was sent to, so the two cannot collide.
pub(super) fn signed_batch_order_id(signature: &[u8; 64], k: u32) -> [u8; 32] {
    let mut buf = [0u8; 68];
    buf[..64].copy_from_slice(signature);
    buf[64..].copy_from_slice(&k.to_be_bytes());
    keccak256(buf).0
}

/// Canonical batch-place digest preimage — `HEADER` and `ITEM` below are the widths, and the
/// closing `debug_assert_eq!` ties the total to them, so neither is restated here:
/// `"perpdex_v1_batch_order" || chainId(8) || account(20) || keyId(1) || timestamp(8)
///  || recvWindow(8) || N(4)
///  || N x [ marketId(8) || side(1) || price(8) || quantity(8) || orderType(1) || tif(1)
///           || clientOrderId(16) || flags(1) ]`, all integers big-endian.
///
/// `N` is the DECODED item count, so neither the length nor any field of any item can be tampered
/// with. The digest packs the items TIGHTLY — it is NOT the ABI encoding, which pads every field
/// to a word (`batch::PLACE_ITEM_ENCODED_LEN`). That contrast is the point of saying so; the two
/// numbers live on `ITEM` and that constant.
pub(crate) fn batch_place_message(
    chain_id: u64,
    account: Address,
    key_id: u8,
    timestamp: u64,
    recv_window: u64,
    orders: &[PlaceItem],
) -> Vec<u8> {
    const TAG: &[u8; 22] = b"perpdex_v1_batch_order";
    const HEADER: usize = 22 + 8 + 20 + 1 + 8 + 8 + 4; // + chainId(8)
    const ITEM: usize = PLACE_ITEM_MESSAGE_LEN;
    let mut msg = Vec::with_capacity(HEADER + orders.len() * ITEM);
    msg.extend_from_slice(TAG);
    msg.extend_from_slice(&chain_id.to_be_bytes());
    msg.extend_from_slice(account.as_slice());
    msg.push(key_id);
    msg.extend_from_slice(&timestamp.to_be_bytes());
    msg.extend_from_slice(&recv_window.to_be_bytes());
    msg.extend_from_slice(&(orders.len() as u32).to_be_bytes());
    for o in orders {
        put_place_item(&mut msg, o);
    }
    debug_assert_eq!(msg.len(), HEADER + orders.len() * ITEM);
    msg
}

/// Width of one [`PlaceItem`] in a signed digest: marketId(8) + side(1) + price(8) + quantity(8) +
/// orderType(1) + tif(1) + clientOrderId(16) + flags(1). Tightly packed — NOT the ABI encoding's
/// `batch::PLACE_ITEM_ENCODED_LEN`.
pub(crate) const PLACE_ITEM_MESSAGE_LEN: usize = 44;

/// Appends one [`PlaceItem`] to a signed digest, [`PLACE_ITEM_MESSAGE_LEN`] bytes, integers
/// big-endian: the ONE item writer of `batchPlaceOrdersSigned` ([`batch_place_message`]) and
/// `modifyOrdersSigned` (`trading::modify::modify_message`), so the two digests cannot disagree on
/// what an order is.
pub(super) fn put_place_item(msg: &mut Vec<u8>, o: &PlaceItem) {
    let start = msg.len();
    msg.extend_from_slice(&o.marketId.to_be_bytes());
    msg.push(o.side);
    msg.extend_from_slice(&o.price.to_be_bytes());
    msg.extend_from_slice(&o.quantity.to_be_bytes());
    msg.push(o.orderType);
    msg.push(o.tif);
    msg.extend_from_slice(&o.clientOrderId.0);
    msg.push(o.flags);
    debug_assert_eq!(msg.len() - start, PLACE_ITEM_MESSAGE_LEN);
}
