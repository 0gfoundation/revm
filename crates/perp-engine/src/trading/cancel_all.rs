//! v44 V5a — the user's cancel-all (`docs/perpdex-v44-spec.md` §2.7 Q33–Q39, §5.7, §6.7):
//! `cancelAllOrders(marketId)` and its signed twin `cancelAllOrdersSigned`, both built on
//! [`crate::risk::cancel_all_orders_for_market`] — the walk liquidation and ADL already run — with
//! reason `User`.

use super::*;
use crate::interface::IPerpDex::{
    cancelAllOrdersCall, cancelAllOrdersReturn, cancelAllOrdersSignedCall,
    cancelAllOrdersSignedReturn,
};

/// `cancelAllOrders(uint64 marketId) returns (uint32 cancelledOrders, uint32 cancelledAlgoOrders)`
///
/// Cancels every open order the caller holds in the market — book orders on both sides and every
/// untriggered conditional — and returns the two counts. Allowed under every trading status and
/// the withdrawal pause (a cancel is always allowed), and through `asSubAccount`.
pub fn run_cancel_all_orders<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = cancelAllOrdersCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("cancelAllOrders: invalid calldata"))?;
    let (orders, algo) = cancel_all_core(context, caller, args.marketId, "cancelAllOrders")?;
    Ok(Bytes::from(cancelAllOrdersCall::abi_encode_returns(&cancelAllOrdersReturn {
        cancelledOrders: orders,
        cancelledAlgoOrders: algo,
    })))
}

/// `cancelAllOrdersSigned(address account, uint64 marketId, uint64 timestamp, uint64 recvWindow,
/// uint8 keyId, bytes signature) returns (uint32 cancelledOrders, uint32 cancelledAlgoOrders)`
///
/// The checks run in `cancelOrderSigned`'s order (spec Q34): the api key, the recv window, the
/// key's expiry, the signature, the duplicate probe — then the STICKY burn, the seen-bucket GC,
/// and the core. Every refusal of the core (an unknown market) comes after the burn, so the
/// signature is spent by submission, as on every signed selector.
pub fn run_cancel_all_orders_signed<H: PerpHost>(
    input_bytes: &[u8],
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = cancelAllOrdersSignedCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("cancelAllOrdersSigned: invalid calldata"))?;

    let api_key = storage::load_api_key(context, args.account, args.keyId)?
        .ok_or_else(|| perp_err("cancelAllOrdersSigned: no api key registered for account"))?;

    check_recv_window(context, args.timestamp, args.recvWindow)
        .map_err(|e| perp_err(format!("cancelAllOrdersSigned: {e}")))?;

    check_api_key_expiry(context, &api_key)
        .map_err(|e| perp_err(format!("cancelAllOrdersSigned: {e}")))?;

    let pubkey = api_key.pubkey;

    // Canonical fixed-layout message; the array literal and the closing assert carry the length.
    //   "perpdex_v1_mass_cancel" || chainId(8) || account(20) || marketId(8)
    //   || timestamp(8) || recvWindow(8) || keyId(1)
    // The prefix must not nest with any other signed prefix: `perpdex_v1_cancel_all` would start
    // with `perpdex_v1_cancel` (pinned by `signed_domain_prefixes_are_pairwise_distinct_and_non_nesting`).
    let mut msg = [0u8; 75];
    let mut c = write_signed_header(&mut msg, b"perpdex_v1_mass_cancel", context.chain_id());
    c = put(&mut msg, c, args.account.as_slice());
    c = put(&mut msg, c, &args.marketId.to_be_bytes());
    c = put(&mut msg, c, &args.timestamp.to_be_bytes());
    c = put(&mut msg, c, &args.recvWindow.to_be_bytes());
    c = put(&mut msg, c, &[args.keyId]);
    debug_assert_eq!(c, 75, "cancelAllOrdersSigned message layout");

    verify_ed25519(&pubkey, &msg, &args.signature)
        .map_err(|e| perp_err(format!("cancelAllOrdersSigned: {e}")))?;

    let sig_hash: [u8; 32] = keccak256(args.signature.as_ref()).0;
    if storage::is_signature_seen(context, &sig_hash)? {
        return Err(perp_err(
            "cancelAllOrdersSigned: duplicate signature (already submitted)",
        ));
    }

    // ── last pre-write fault has passed; the first write happens here ──
    //
    // Burned unconditionally, after verification and before the cancel — see the long note at
    // `run_place_order_signed`'s burn site for why submission (not success) spends a signed
    // authorization, and why the burn (a sticky write) survives the core's refusal.
    storage::mark_signature_seen(context, &sig_hash, args.timestamp)?;
    gc_seen_buckets_best_effort(context)?;

    // v46 D (spec Q57): the key's market scope, first after the burn.
    crate::account::signing::refuse_unless_key_permits_market(
        &api_key,
        args.marketId,
        "cancelAllOrdersSigned",
    )?;
    let (orders, algo) =
        cancel_all_core(context, args.account, args.marketId, "cancelAllOrdersSigned")?;
    Ok(Bytes::from(cancelAllOrdersSignedCall::abi_encode_returns(
        &cancelAllOrdersSignedReturn { cancelledOrders: orders, cancelledAlgoOrders: algo },
    )))
}

/// The shared core: the market must exist (a pure read), and an account with no open order there
/// gets `(0, 0)` with ZERO writes and ZERO events — an empty order list is a stored value, so the
/// walk must not run just to create keys for a fresh address (spec Q36).
fn cancel_all_core<H: PerpHost>(
    context: &mut H,
    account: Address,
    market_id: u64,
    who: &str,
) -> Result<(u32, u32), PerpError> {
    let market = storage::load_market_ref(context, market_id)?
        .ok_or_else(|| perp_err(format!("{who}: unknown market")))?;
    if !storage::has_open_orders(context, account, market_id)? {
        return Ok((0, 0));
    }
    crate::risk::cancel_all_orders_for_market(
        context,
        account,
        market_id,
        &market,
        CancelReason::User,
    )
}
