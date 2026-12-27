use super::*;

// ── Public entry-points ───────────────────────────────────────────────────────

/// `placeOrder(uint64 marketId, uint8 side, uint64 price, uint64 quantity, uint8 orderType, uint8 tif) returns (bytes32 orderId)`
pub fn run_place_order<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = placeOrderCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("placeOrder: invalid calldata"))?;

    let (order_id, bumped_nonce) = peek_order_id(context, caller)?;
    place_order_core(
        caller,
        order_id,
        args.marketId,
        args.side,
        args.price,
        args.quantity,
        args.orderType,
        args.tif,
        args.clientOrderId.0,
        args.flags,
        None,
        PlacementOrigin::Submitted,
        TouchBudget::SINGLE,
        &mut 0,
        context,
    )?;
    // Placement succeeded — persist the nonce bump (validate-then-apply: rejected placements above
    // returned early and left the nonce untouched).
    commit_order_nonce(context, caller, bumped_nonce)?;
    Ok(Bytes::from(placeOrderCall::abi_encode_returns(
        &FixedBytes(order_id),
    )))
}

/// `placeOrderSigned(address account, ..., uint64 timestamp, bytes signature) returns (bytes32 orderId)`
///
/// orderId = keccak256(signature). Replay protection lives in the seen-signature set (the #23
/// order-lifecycle redesign): delete-on-terminal removes a filled/cancelled order from the map, so
/// the order-id is no longer a durable replay witness — the seen-set is. A second submission of the
/// same signature hits the same seen marker and is rejected. The marker is indexed in the seen log
/// (`storage::seen_log`) and reclaimed a retention margin after the signature's recv window has
/// fully elapsed (a stale replay is rejected by `check_recv_window` first, so reclaiming the marker
/// is safe).
///
/// The signature is spent by SUBMISSION, not by success: a rejected placement has spent it just the
/// same, so it cannot be resubmitted once conditions change. See `authenticate_and_burn`.
pub fn run_place_order_signed<H: PerpHost>(
    input_bytes: &[u8],
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = placeOrderSignedCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("placeOrderSigned: invalid calldata"))?;

    // Canonical fixed-layout message. ⚠️ No total is quoted here on purpose: the array literal
    // below IS the length and the closing `debug_assert_eq!` enforces it, so a number in this
    // comment would be a second source of truth that nothing checks. It went stale three times —
    // once per field added — before it was removed.
    //   "perpdex_v1_order" || chainId(8) || account(20) || marketId(8) || side(1)
    //   || price(8) || quantity(8) || orderType(1) || tif(1) || clientOrderId(16)
    //   || timestamp(8) || recvWindow(8) || keyId(1) || flags(1)
    // `flags` is signed for the reason on the ABI: a signature that did not cover it could be
    // resubmitted with the reduce-only bit flipped either way.
    let mut msg = [0u8; 105];
    let mut c = write_signed_header(&mut msg, b"perpdex_v1_order", context.chain_id());
    c = put(&mut msg, c, args.account.as_slice());
    c = put(&mut msg, c, &args.marketId.to_be_bytes());
    c = put(&mut msg, c, &[args.side]);
    c = put(&mut msg, c, &args.price.to_be_bytes());
    c = put(&mut msg, c, &args.quantity.to_be_bytes());
    c = put(&mut msg, c, &[args.orderType, args.tif]);
    c = put(&mut msg, c, &args.clientOrderId.0);
    c = put(&mut msg, c, &args.timestamp.to_be_bytes());
    c = put(&mut msg, c, &args.recvWindow.to_be_bytes());
    c = put(&mut msg, c, &[args.keyId, args.flags]);
    debug_assert_eq!(c, msg.len(), "placeOrderSigned message layout");

    // The signed preamble: key → recvWindow → expiry → verify → duplicate probe, then the sticky
    // burn and the GC — every refusal below comes after the burn. See `authenticate_and_burn` for
    // why SUBMISSION, not success, spends a signed authorization: burning only on success left a
    // REJECTED placement replayable for the rest of its recv window (a FOK that could not fill, a
    // PostOnly that would have crossed, an insufficient-`available` reject all flip within
    // seconds), and made a relayer's idempotent re-send genuinely re-execute. That ordering was
    // inherited, not chosen: before delete-on-terminal the ORDER MAP was the replay witness and a
    // rejected placement wrote no order, so the id stayed free.
    //
    // orderId = keccak256(signature): the SAME hash keys the seen-signature replay set.
    let (api_key, order_id) = authenticate_and_burn_hashed(
        context,
        "placeOrderSigned",
        args.account,
        args.keyId,
        args.timestamp,
        args.recvWindow,
        &msg,
        &args.signature,
    )?;

    // v46 D (spec Q57): the key's market scope, first after the burn — the slot can be
    // re-registered wider, so a refused signature must not stay live.
    refuse_unless_key_permits_market(&api_key, args.marketId, "placeOrder")?;

    place_order_core(
        args.account,
        order_id,
        args.marketId,
        args.side,
        args.price,
        args.quantity,
        args.orderType,
        args.tif,
        args.clientOrderId.0,
        args.flags,
        None,
        PlacementOrigin::Submitted,
        TouchBudget::SINGLE,
        &mut 0,
        context,
    )?;

    Ok(Bytes::from(placeOrderSignedCall::abi_encode_returns(
        &FixedBytes(order_id),
    )))
}

/// `placeOrderWithTpsl(…placeOrder's eight arguments, uint64 tpTriggerPrice, uint64 slTriggerPrice)
/// returns (bytes32 orderId)` — `placeOrder` for an entry with TP/SL (v47,
/// [`crate::trading::attached`]): the same id, nonce and core.
pub fn run_place_order_with_tpsl<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = placeOrderWithTpslCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("placeOrderWithTpsl: invalid calldata"))?;

    let (order_id, bumped_nonce) = peek_order_id(context, caller)?;
    place_order_core(
        caller,
        order_id,
        args.marketId,
        args.side,
        args.price,
        args.quantity,
        args.orderType,
        args.tif,
        args.clientOrderId.0,
        args.flags,
        Some(TpslTriggers { tp: args.tpTriggerPrice, sl: args.slTriggerPrice }),
        PlacementOrigin::Submitted,
        TouchBudget::SINGLE,
        &mut 0,
        context,
    )?;
    commit_order_nonce(context, caller, bumped_nonce)?;
    Ok(Bytes::from(placeOrderWithTpslCall::abi_encode_returns(
        &FixedBytes(order_id),
    )))
}

/// `placeOrderWithTpslSigned(address account, …, bytes signature) returns (bytes32 orderId)` —
/// [`run_place_order_with_tpsl`] on the signed path. The id, the burn and the order of the checks
/// are [`run_place_order_signed`]'s, for the reasons given there.
pub fn run_place_order_with_tpsl_signed<H: PerpHost>(
    input_bytes: &[u8],
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = placeOrderWithTpslSignedCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("placeOrderWithTpslSigned: invalid calldata"))?;

    // Canonical fixed-layout message; the array literal and the closing assert carry the length.
    //   "perpdex_v1_tpsl_order" || chainId(8) || account(20) || marketId(8) || side(1)
    //   || price(8) || quantity(8) || orderType(1) || tif(1) || clientOrderId(16)
    //   || tpTriggerPrice(8) || slTriggerPrice(8) || timestamp(8) || recvWindow(8) || keyId(1)
    //   || flags(1)
    // The triggers are signed, so a relayer can neither move nor drop them; the prefix is its own,
    // so the message cannot be submitted as a plain order.
    let mut msg = [0u8; 126];
    let mut c = write_signed_header(&mut msg, b"perpdex_v1_tpsl_order", context.chain_id());
    c = put(&mut msg, c, args.account.as_slice());
    c = put(&mut msg, c, &args.marketId.to_be_bytes());
    c = put(&mut msg, c, &[args.side]);
    c = put(&mut msg, c, &args.price.to_be_bytes());
    c = put(&mut msg, c, &args.quantity.to_be_bytes());
    c = put(&mut msg, c, &[args.orderType, args.tif]);
    c = put(&mut msg, c, &args.clientOrderId.0);
    c = put(&mut msg, c, &args.tpTriggerPrice.to_be_bytes());
    c = put(&mut msg, c, &args.slTriggerPrice.to_be_bytes());
    c = put(&mut msg, c, &args.timestamp.to_be_bytes());
    c = put(&mut msg, c, &args.recvWindow.to_be_bytes());
    c = put(&mut msg, c, &[args.keyId, args.flags]);
    debug_assert_eq!(c, msg.len(), "placeOrderWithTpslSigned message layout");

    let (api_key, order_id) = authenticate_and_burn_hashed(
        context,
        "placeOrderWithTpslSigned",
        args.account,
        args.keyId,
        args.timestamp,
        args.recvWindow,
        &msg,
        &args.signature,
    )?;
    refuse_unless_key_permits_market(&api_key, args.marketId, "placeOrder")?;

    place_order_core(
        args.account,
        order_id,
        args.marketId,
        args.side,
        args.price,
        args.quantity,
        args.orderType,
        args.tif,
        args.clientOrderId.0,
        args.flags,
        Some(TpslTriggers { tp: args.tpTriggerPrice, sl: args.slTriggerPrice }),
        PlacementOrigin::Submitted,
        TouchBudget::SINGLE,
        &mut 0,
        context,
    )?;

    Ok(Bytes::from(placeOrderWithTpslSignedCall::abi_encode_returns(
        &FixedBytes(order_id),
    )))
}

/// `cancelOrderSigned(address account, bytes32 orderId, uint64 timestamp, bytes signature)`
///
/// Replay protection is the seen-signature set, same as every other signed entrypoint: the
/// signature is spent by SUBMISSION, so a resubmission is refused before `cancel_order_core` runs.
///
/// It used to rely on terminal-status idempotence alone — "an already-cancelled order cannot be
/// cancelled again". That held, but it was the ONE signed path whose safety came from a property
/// of the target rather than from the signature, so it read differently from its four siblings and
/// broke for a different reason than they would. It also left a genuine gap: a cancel signed for
/// an order that does not exist YET is rejected, and the signature stayed live, so the same
/// signature could cancel that order the moment it appeared. Explicit burn closes it and makes all
/// five paths one shape.
pub fn run_cancel_order_signed<H: PerpHost>(
    input_bytes: &[u8],
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = cancelOrderSignedCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("cancelOrderSigned: invalid calldata"))?;

    // Canonical fixed-layout message; the array literal and the closing assert carry the length.
    //   "perpdex_v1_cancel" || chainId(8) || account(20) || orderId(32) || marketId(8)
    //   || timestamp(8) || recvWindow(8) || keyId(1)
    // marketId is part of the signed message for ABI compatibility but otherwise ignored.
    let mut msg = [0u8; 102];
    let mut c = write_signed_header(&mut msg, b"perpdex_v1_cancel", context.chain_id());
    c = put(&mut msg, c, args.account.as_slice());
    c = put(&mut msg, c, args.orderId.as_slice());
    c = put(&mut msg, c, &args.marketId.to_be_bytes());
    c = put(&mut msg, c, &args.timestamp.to_be_bytes());
    c = put(&mut msg, c, &args.recvWindow.to_be_bytes());
    c = put(&mut msg, c, &[args.keyId]);
    debug_assert_eq!(c, msg.len(), "cancelOrderSigned message layout");

    // The signed preamble, then the burn — unconditionally, after verification and before the
    // cancel (see `authenticate_and_burn` for why submission, not success, spends a signed
    // authorization, and why the burn, a sticky write, survives the cancel's reject).
    //
    // Keyed on `keccak256(signature)` like the others. Note this is NOT the orderId here: the
    // cancel takes its target as an argument rather than deriving it, so the two namespaces are
    // unrelated and the `PFX_SEEN_SIG` prefix keeps them from aliasing.
    let api_key = authenticate_and_burn(
        context,
        "cancelOrderSigned",
        args.account,
        args.keyId,
        args.timestamp,
        args.recvWindow,
        &msg,
        &args.signature,
    )?;

    // v46 D (spec Q57): the TARGET's market must be in the key's scope; a target the core refuses
    // anyway (absent, another account's, a conditional) keeps the core's text.
    refuse_unless_key_permits_book_cancel(context, &api_key, args.account, &args.orderId.0)?;
    cancel_order_core(args.account, args.orderId.0, context)
}

/// `cancelOrder(bytes32 orderId, uint64 marketId)`
///
/// `marketId` is accepted for ABI compatibility but ignored — the order is
/// looked up globally by `orderId`.
pub fn run_cancel_order<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = cancelOrderCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("cancelOrder: invalid calldata"))?;
    cancel_order_core(caller, args.orderId.0, context)
}
