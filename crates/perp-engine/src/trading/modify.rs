//! `modifyOrders` / `modifyOrdersSigned` (v46 B, `docs/perpdex-v46-spec.md` §2.3, §5.3–§5.5): ONE
//! call cancels a list of the caller's book orders, THEN places a list of new orders, with nothing
//! in between. New orders get new ids and join the back of their level's queue (Binance: a modified
//! order "will be reordered in the match queue").
//!
//! Built from the batch machinery verbatim — no forked cancel, matching or margin logic:
//!
//! * one [`batch::drive_batch`] run over `Nc + Np` items in ONE batch working set: item `k < Nc` is
//!   [`cancel_order_core`] on `cancelOrderIds[k]`, item `k ≥ Nc` is `place_batch_item` on
//!   `newOrders[k − Nc]`. So the T4 contract holds unchanged: a write-clean reject is a record, a
//!   failure after an item started writing reverts the whole call (`batch item {k}: …`, `k` over
//!   the combined list). The cancels run first, so the margin and the order slots they free are
//!   what the new orders are judged against, an old order cannot meet its own replacement (STP,
//!   PostOnly), and the cancel path's precondition holds — no match has run in the call yet, so the
//!   BBO cache is live (`remove_from_book_after_cancel`);
//! * the ids of the batch selectors: the direct path's per-user nonce chain committed once by the
//!   accepted new orders, the signed path's `keccak256(signature ‖ u32BE(k))`;
//! * the batch's maker-touch budget, shared by the new orders.
//!
//! What is its own:
//!
//! * `mode` ([`ModifyMode`]): `STOP_ON_FAILURE` runs a write-free PRE-CHECK of every verdict that
//!   is constant for the call — each cancel target is the account's live book order, no id twice,
//!   and each new order passes the static placement checks — and reverts the whole call on the
//!   first failure, so a "move my order" whose original just filled places nothing.
//!   `ALLOW_FAILURE` skips it: a gone target is a tag-0 cancel record and the new orders run
//!   anyway. A verdict the pre-check cannot know in advance (PostOnly would cross, FOK, margin, the
//!   caps) is a tag-0 place record in both modes, and the cancels stand (validate-then-apply
//!   forbids undoing them).
//! * the mid-price samples for the basis window are DEFERRED to the end of the call
//!   (`risk::record_mid_price_sample_for_best_quote_change`): the cancels-first transient book —
//!   on a thin book often one-sided — must not become price2's newest observation.
//! * two status blobs, `(cancelStatuses, placeStatuses)`, the batch selectors' 34-byte records,
//!   each index-aligned to its own input array.

use super::*;
use crate::interface::IPerpDex::{
    modifyOrdersCall, modifyOrdersReturn, modifyOrdersSignedCall, modifyOrdersSignedReturn,
};
use crate::types::ApiKey;

/// A modify's `mode` (`docs/perpdex-v46-spec.md` Q19). The wire values are
/// [`crate::interface::MODIFY_MODE_STOP_ON_FAILURE`] (0) and
/// [`crate::interface::MODIFY_MODE_ALLOW_FAILURE`] (1); any other byte is refused
/// (`<sel>: invalid mode`), so a later round can add a value additively.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ModifyMode {
    /// If any cancel target is not one of the account's live book orders, or any new order fails a
    /// static placement check, the call reverts and nothing is cancelled or placed.
    StopOnFailure,
    /// A gone cancel target is a tag-0 record (reasons 1–4) and the new orders are placed anyway,
    /// each judged on its own.
    AllowFailure,
}

impl ModifyMode {
    /// The mode a wire byte names; `None` for an unknown value.
    pub(crate) fn from_u8(mode: u8) -> Option<Self> {
        match mode {
            crate::interface::MODIFY_MODE_STOP_ON_FAILURE => Some(Self::StopOnFailure),
            crate::interface::MODIFY_MODE_ALLOW_FAILURE => Some(Self::AllowFailure),
            _ => None,
        }
    }
}

/// `modifyOrders(uint8 mode, bytes32[] cancelOrderIds, PlaceItem[] newOrders) returns (bytes
/// cancelStatuses, bytes placeStatuses)` — see the module docs and the ABI.
pub fn run_modify_orders<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    // Defensive pre-decode length reads, repeated here on purpose (see `run_batch_cancel_orders`):
    // `abi_decode_validate` reserves capacity for a declared length before looking at the calldata
    // size, so both length words are held to the calldata first.
    batch::MODIFY_DIRECT_LAYOUT.checked_lens(input_bytes)?;
    let args = modifyOrdersCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("modifyOrders: invalid calldata"))?;
    let mode = decode_modify(
        "modifyOrders",
        args.mode,
        args.cancelOrderIds.len(),
        args.newOrders.len(),
    )?;
    let (cancel_statuses, place_statuses) = modify_core(
        context,
        "modifyOrders",
        caller,
        mode,
        &args.cancelOrderIds,
        &args.newOrders,
        None,
    )?;
    Ok(Bytes::from(modifyOrdersCall::abi_encode_returns(&modifyOrdersReturn {
        cancelStatuses: Bytes::from(cancel_statuses),
        placeStatuses: Bytes::from(place_statuses),
    })))
}

/// `modifyOrdersSigned(address account, uint8 keyId, uint64 timestamp, uint64 recvWindow, uint8
/// mode, bytes32[] cancelOrderIds, PlaceItem[] newOrders, bytes signature) returns (bytes
/// cancelStatuses, bytes placeStatuses)` — `modifyOrders` for `account`, authenticated by ONE
/// ed25519 signature over [`modify_message`].
///
/// Every calldata refusal (the lengths, the caps, the mode) comes BEFORE the key; then the shared
/// signed preamble and the sticky burn ([`crate::account::signing::authenticate_and_burn`]); every
/// refusal from the `STOP_ON_FAILURE` pre-check on comes after the burn — the key's market scope
/// over both lists included (v46 D, spec Q58: a pre-check revert under `STOP_ON_FAILURE`, a tag-0
/// record with reason 5 / 39 under `ALLOW_FAILURE`). Order ids are `keccak256(signature ‖
/// u32BE(k))`, `k` the index in `newOrders`; the nonce is not touched.
pub fn run_modify_orders_signed<H: PerpHost>(
    input_bytes: &[u8],
    context: &mut H,
) -> Result<Bytes, PerpError> {
    batch::MODIFY_SIGNED_LAYOUT.checked_lens(input_bytes)?;
    let args = modifyOrdersSignedCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("modifyOrdersSigned: invalid calldata"))?;
    let mode = decode_modify(
        "modifyOrdersSigned",
        args.mode,
        args.cancelOrderIds.len(),
        args.newOrders.len(),
    )?;
    let msg = modify_message(
        context.chain_id(),
        args.account,
        args.keyId,
        args.timestamp,
        args.recvWindow,
        args.mode,
        &args.cancelOrderIds,
        &args.newOrders,
    );
    let api_key = crate::account::signing::authenticate_and_burn(
        context,
        "modifyOrdersSigned",
        args.account,
        args.keyId,
        args.timestamp,
        args.recvWindow,
        &msg,
        &args.signature,
    )?;
    // ── the signature is spent: every refusal from here on comes after the burn ──
    // Verification proved the length; re-taken as a fixed array for the per-item id derivation.
    let signature: [u8; 64] = args
        .signature
        .as_ref()
        .try_into()
        .map_err(|_| perp_err("modifyOrdersSigned: signature must be 64 bytes"))?;
    // v46 D (spec Q58): the key's market scope joins both lists' checks — the pre-check and the
    // item closures in `modify_core`.
    let (cancel_statuses, place_statuses) = modify_core(
        context,
        "modifyOrdersSigned",
        args.account,
        mode,
        &args.cancelOrderIds,
        &args.newOrders,
        Some(SignedBy { signature: &signature, key: &api_key }),
    )?;
    Ok(Bytes::from(modifyOrdersSignedCall::abi_encode_returns(
        &modifyOrdersSignedReturn {
            cancelStatuses: Bytes::from(cancel_statuses),
            placeStatuses: Bytes::from(place_statuses),
        },
    )))
}

/// The calldata checks after the decode (spec Q19, Q26), on the DECODED lengths: the caps and the
/// emptiness, then the mode. All pure; on the signed path they precede the key.
fn decode_modify(sel: &str, mode: u8, nc: usize, np: usize) -> Result<ModifyMode, PerpError> {
    batch::check_modify_lens(nc, np, sel)?;
    ModifyMode::from_u8(mode).ok_or_else(|| perp_err(format!("{sel}: invalid mode")))
}

/// What the signed path hands [`modify_core`]: the spent signature, which derives the new orders'
/// ids, and the verified key, whose market scope binds both lists (v46 D, spec Q58).
#[derive(Clone, Copy)]
struct SignedBy<'a> {
    signature: &'a [u8; 64],
    key: &'a ApiKey,
}

/// Steps 3–9 of spec §5.3, shared by both selectors: the `STOP_ON_FAILURE` pre-check, the one
/// driver run (cancels, then new orders), the Q25 post-condition, the direct path's nonce commit,
/// and the deferred mid samples. Returns `(cancelStatuses, placeStatuses)`.
///
/// `signed` is `Some` on the signed path: its signature derives the new orders' ids (the nonce is
/// neither read nor written), and its key's market scope binds every cancel target and every new
/// order — in the pre-check under `STOP_ON_FAILURE`, and in each item (reasons 5 / 39).
fn modify_core<H: PerpHost>(
    context: &mut H,
    sel: &str,
    account: Address,
    mode: ModifyMode,
    cancel_ids: &[FixedBytes<32>],
    new_orders: &[PlaceItem],
    signed: Option<SignedBy<'_>>,
) -> Result<(Vec<u8>, Vec<u8>), PerpError> {
    let key = signed.map(|s| s.key);
    if mode == ModifyMode::StopOnFailure {
        precheck(context, sel, account, key, cancel_ids, new_orders)?;
    }

    let nc = cancel_ids.len();
    // The direct path's base nonce, read once: nothing in the loop can bump it (see
    // `run_batch_place_orders`). The signed path never touches it.
    let base_nonce = match signed {
        None => storage::load_user_nonce(context, account)?,
        Some(_) => 0,
    };
    let mut ids_consumed = 0u64;
    // Q1: the batch-wide maker-touch budget, shared by the new orders.
    let mut touch_left = batch::MAX_BATCH_MAKER_TOUCHES;

    // Q33: from here to the end of the items, a best-quote change only NOTES its market.
    storage::begin_deferred_mid_samples(context);
    let run = batch::drive_batch(
        context,
        account,
        nc + new_orders.len(),
        // A cancel record echoes its id; a rejected placement consumed no id and reports zero.
        |k| if k < nc { cancel_ids[k].0 } else { [0u8; 32] },
        |ctx, k| {
            if k < nc {
                let id = cancel_ids[k].0;
                // v46 D (spec Q58): the target's market in the key's scope — reason 5.
                if let Some(key) = key {
                    refuse_unless_key_permits_book_cancel(ctx, key, account, &id)?;
                }
                return cancel_order_core(account, id, ctx).map(|_| (PerpBatchTag::Accepted, id));
            }
            let j = k - nc;
            // v46 D (spec Q58): the new order's market in the key's scope — reason 39.
            if let Some(key) = key {
                refuse_unless_key_permits_market(key, new_orders[j].marketId, "placeOrder")?;
            }
            let order_id = match signed {
                None => derive_order_id(
                    account,
                    base_nonce
                        .checked_add(ids_consumed)
                        .ok_or_else(|| perp_overflow("placeOrder: order nonce"))?,
                ),
                Some(s) => signed_batch_order_id(s.signature, j as u32),
            };
            let tag = place_batch_item(ctx, account, order_id, &new_orders[j], &mut touch_left)?;
            // Reached only on acceptance — a reject returned above and consumed no id.
            ids_consumed += 1;
            Ok((tag, order_id))
        },
    );
    // Closed on EVERY exit of the driver, so nothing after the call can be deferred by mistake (the
    // shell's `begin_perp_call` clears it too).
    let noted = storage::take_deferred_mid_samples(context);
    let run = run?;

    let split = nc * batch::BATCH_STATUS_RECORD_LEN;
    let mut cancel_statuses = run.statuses;
    let place_statuses = cancel_statuses.split_off(split);

    // Q25: under STOP_ON_FAILURE every pre-checked cancel landed. Unreachable while the pre-check
    // holds (a cancel cannot change another target's state); a fault must not silently weaken the
    // mode's promise, so it reverts the whole call.
    if mode == ModifyMode::StopOnFailure
        && cancel_statuses
            .chunks(batch::BATCH_STATUS_RECORD_LEN)
            .any(|r| r[0] != PerpBatchTag::Accepted as u8)
    {
        return Err(perp_invariant_err(format!("{sel}: a pre-checked cancel failed")));
    }

    if signed.is_none() {
        commit_batch_order_nonce(context, account, base_nonce, ids_consumed)?;
    }
    crate::risk::record_deferred_mid_samples(context, &noted)?;
    Ok((cancel_statuses, place_statuses))
}

/// The `STOP_ON_FAILURE` pre-check (spec Q20): pure reads, before any write. Every verdict here is
/// constant for the whole call — nothing a user call does moves the mark, the trading status, the
/// market or the liquidation flag — so it agrees with what the item would meet in the loop.
///
/// In calldata order, cancels before orders, the first failure reverts the call:
/// * cancel item `k`: on the signed path the key's scope over the target's market (v46 D, spec
///   Q57–Q58: after `order not found` / `not owner` / an untriggered conditional, which keep their
///   texts) — `<sel>: cancel item {k}: cancelOrder: api key not permitted for this market`; then
///   [`check_cancellable`] (exists, the account's, not an untriggered conditional, live, its market
///   known) — `<sel>: cancel item {k}: <cancelOrder text>`; then not an id already listed —
///   `<sel>: cancel item {k}: duplicate order id` (`k` the later occurrence);
/// * order item `k`: on the signed path the key's scope over its `marketId` — `<sel>: order item
///   {k}: placeOrder: api key not permitted for this market`; then [`precheck_place_item`] —
///   `<sel>: order item {k}: <placeOrder text>`.
///
/// The key's scope is constant for the call (nothing in it re-registers the key), so a scope miss
/// is decided here under `STOP_ON_FAILURE`, as Q20's rule wants.
fn precheck<H: PerpHost>(
    context: &mut H,
    sel: &str,
    account: Address,
    key: Option<&ApiKey>,
    cancel_ids: &[FixedBytes<32>],
    new_orders: &[PlaceItem],
) -> Result<(), PerpError> {
    #[cfg(test)]
    if test_hooks::skip_cancel_precheck() {
        return precheck_orders(context, sel, account, key, new_orders);
    }
    // ≤ 256 ids; a BTreeSet keeps the check deterministic and O(n log n).
    let mut seen = std::collections::BTreeSet::new();
    for (k, id) in cancel_ids.iter().enumerate() {
        if let Some(key) = key {
            refuse_unless_key_permits_book_cancel(context, key, account, &id.0)
                .map_err(|e| item_refusal(sel, "cancel", k, e))?;
        }
        check_cancellable(context, account, &id.0).map_err(|e| item_refusal(sel, "cancel", k, e))?;
        if !seen.insert(id.0) {
            return Err(perp_err(format!("{sel}: cancel item {k}: duplicate order id")));
        }
    }
    precheck_orders(context, sel, account, key, new_orders)
}

fn precheck_orders<H: PerpHost>(
    context: &mut H,
    sel: &str,
    account: Address,
    key: Option<&ApiKey>,
    new_orders: &[PlaceItem],
) -> Result<(), PerpError> {
    for (k, item) in new_orders.iter().enumerate() {
        if let Some(key) = key {
            refuse_unless_key_permits_market(key, item.marketId, "placeOrder")
                .map_err(|e| item_refusal(sel, "order", k, e))?;
        }
        precheck_place_item(context, account, item).map_err(|e| item_refusal(sel, "order", k, e))?;
    }
    Ok(())
}

/// A pre-check refusal: `<sel>: <list> item {k}: <the item's text>`. An `[INVARIANT] ` prefix stays
/// first, as in [`batch::batch_item_error`]; any other variant (a `Fatal`) passes through.
fn item_refusal(sel: &str, list: &str, k: usize, e: PerpError) -> PerpError {
    const INVARIANT: &str = "[INVARIANT] ";
    match e {
        PerpError::Reject(msg) => PerpError::Reject(match msg.strip_prefix(INVARIANT) {
            Some(rest) => format!("{INVARIANT}{sel}: {list} item {k}: {rest}"),
            None => format!("{sel}: {list} item {k}: {msg}"),
        }),
        other => other,
    }
}

/// The canonical `modifyOrdersSigned` digest preimage (spec Q32), all integers big-endian:
///
/// ```text
/// "perpdex_v1_modify"(17) || chainId(8) || account(20) || keyId(1) || timestamp(8)
///   || recvWindow(8) || mode(1) || Nc(4) || Nc x orderId(32) || Np(4) || Np x item(44)
/// ```
///
/// `item` is `batchPlaceOrdersSigned`'s 44-byte item ([`put_place_item`]). Both counts are in the
/// digest, so the size, the content, the order and the boundary between the two lists cannot be
/// tampered with; `mode` is signed, so a relayer cannot turn `STOP_ON_FAILURE` into
/// `ALLOW_FAILURE`. `71 + 32·Nc + 44·Np` bytes.
#[allow(clippy::too_many_arguments)]
pub(crate) fn modify_message(
    chain_id: u64,
    account: Address,
    key_id: u8,
    timestamp: u64,
    recv_window: u64,
    mode: u8,
    cancel_ids: &[FixedBytes<32>],
    new_orders: &[PlaceItem],
) -> Vec<u8> {
    const TAG: &[u8; 17] = b"perpdex_v1_modify";
    // + chainId(8), account(20), keyId(1), timestamp(8), recvWindow(8), mode(1), Nc(4), Np(4).
    const HEADER: usize = 17 + 8 + 20 + 1 + 8 + 8 + 1 + 4 + 4;
    let len = HEADER + cancel_ids.len() * 32 + new_orders.len() * PLACE_ITEM_MESSAGE_LEN;
    let mut msg = Vec::with_capacity(len);
    msg.extend_from_slice(TAG);
    msg.extend_from_slice(&chain_id.to_be_bytes());
    msg.extend_from_slice(account.as_slice());
    msg.push(key_id);
    msg.extend_from_slice(&timestamp.to_be_bytes());
    msg.extend_from_slice(&recv_window.to_be_bytes());
    msg.push(mode);
    msg.extend_from_slice(&(cancel_ids.len() as u32).to_be_bytes());
    for id in cancel_ids {
        msg.extend_from_slice(id.as_slice());
    }
    msg.extend_from_slice(&(new_orders.len() as u32).to_be_bytes());
    for o in new_orders {
        put_place_item(&mut msg, o);
    }
    debug_assert_eq!(msg.len(), len, "modifyOrdersSigned message layout");
    debug_assert_eq!(HEADER, 71);
    msg
}

/// Test-only hooks (`docs/perpdex-v46-spec.md` §7.2 B test 11).
#[cfg(test)]
pub(crate) mod test_hooks {
    use core::cell::Cell;

    std::thread_local! {
        static SKIP_CANCEL_PRECHECK: Cell<bool> = const { Cell::new(false) };
    }

    /// While the guard lives, the `STOP_ON_FAILURE` pre-check skips its CANCEL half on this
    /// thread — the fault the Q25 post-condition exists for: a cancel that fails after a passed
    /// pre-check.
    pub(crate) fn skip_cancel_precheck_guard() -> Guard {
        SKIP_CANCEL_PRECHECK.with(|c| c.set(true));
        Guard(())
    }

    pub(super) fn skip_cancel_precheck() -> bool {
        SKIP_CANCEL_PRECHECK.with(|c| c.get())
    }

    /// RAII guard of [`skip_cancel_precheck_guard`].
    #[must_use = "the hook lasts only while the guard lives"]
    pub(crate) struct Guard(());

    impl Drop for Guard {
        fn drop(&mut self) {
            SKIP_CANCEL_PRECHECK.with(|c| c.set(false));
        }
    }
}
