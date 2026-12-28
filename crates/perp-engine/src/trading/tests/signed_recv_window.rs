//! The recvWindow half of the replay guard, on EVERY signed selector.
//!
//! A signed call is kept from replaying by two checks: `check_recv_window` (the signed timestamp
//! must lie in `[T − min(recvWindow, 60), T + 5]` of the block clock `T`) and, after verification,
//! the duplicate probe on the signature's seen marker. The seen log keeps a marker only until its
//! page's bucket is `R` buckets behind the block (`storage::seen_log`, about 90–105 s), and it may
//! drop it then ONLY because every site runs the window check BEFORE the probe: a signature old
//! enough to be collected is refused as expired before its missing marker could matter (the safety
//! argument at the head of `storage/seen_log.rs`). Each signed site calls the check itself (the v46
//! ones through the shared `account::signing::authenticate_and_burn`), so each is pinned here, all
//! of them in one table — which is held to `call::SIGNED_SELECTORS`, so the next signed selector
//! cannot silently miss it:
//! * outside its window a signature is refused — `<selector>: timestamp expired (outside
//!   recvWindow)` or `<selector>: timestamp is in the future` — and nothing is written, the marker
//!   included; both edges of the window are inclusive;
//! * once the GC has collected its marker, a byte-identical resend is refused by the window and
//!   changes nothing;
//! * while the marker is still held, an expired resend is refused by the window, not as a
//!   duplicate — the window comes first.
//!
//! Before these, removing the window check from five of the ten sites (cancelOrderSigned,
//! placeAlgoOrderSigned, cancelAlgoOrderSigned, setLeverageSigned, transferToPerpSigned) left every
//! test green, and so did moving cancelOrderSigned's after its duplicate probe; without the check
//! a relayer could land the byte-identical calldata again once the GC had collected its marker
//! (reproduced for transferToPerpSigned in release: the perp wallet credited twice).

use super::batch_cancel::register_key;
use super::*;
use crate::account::signing::{put, write_signed_header};
use crate::interface::IPerpDex::{
    batchCancelOrdersSignedCall, batchPlaceOrdersSignedCall, cancelAlgoOrderSignedCall,
    cancelAllOrdersSignedCall, cancelOrderSignedCall, placeAlgoOrderSignedCall, placeOrderSignedCall, setLeverageSignedCall,
    setMarginTypeSignedCall, transferFromPerpSignedCall, transferToPerpSignedCall, PlaceItem,
    addPositionMarginSignedCall, modifyOrderSignedCall, modifyOrdersSignedCall,
    removePositionMarginSignedCall,
    placeOrderWithTpslSignedCall, revokeApiKeySignedCall,
};
use crate::storage::{SEEN_BUCKET_WIDTH_SECS as W, SEEN_RETENTION_BUCKETS as R};
use alloy_sol_types::SolError;
use ed25519_dalek::{Signer, SigningKey};
use primitives::{keccak256, Bytes};

/// The block clock of the first submission: the start of seen bucket 100.
const T0: u64 = 100 * W;
const RECV: u64 = 60;
const GAS: u64 = 30_000_000;

/// One signed submission: its calldata and the hash its seen marker is keyed on.
struct Signed {
    input: Vec<u8>,
    hash: [u8; 32],
}

/// The message `prefix || chainId || fields…`, signed by `sk`.
pub(super) fn sign(sk: &SigningKey, prefix: &[u8], fields: &[&[u8]]) -> Bytes {
    let len = prefix.len() + 8 + fields.iter().map(|f| f.len()).sum::<usize>();
    let mut msg = vec![0u8; len];
    let mut c = write_signed_header(&mut msg, prefix, TEST_CHAIN_ID);
    for f in fields {
        c = put(&mut msg, c, f);
    }
    assert_eq!(c, msg.len());
    sk.sign(&msg).to_bytes().to_vec().into()
}

fn signed(input: Vec<u8>, signature: &Bytes) -> Signed {
    Signed { input, hash: keccak256(signature.as_ref()).0 }
}

/// A selector of the table: its name (the revert prefix) and a builder of a well-formed call
/// signed by ALICE's key at `(timestamp, recvWindow)` — one that passes every check before the burn
/// when its timestamp is in the window.
struct Selector {
    name: &'static str,
    build: fn(&SigningKey, u64, u64) -> Signed,
}

fn place_order(sk: &SigningKey, ts: u64, recv: u64) -> Signed {
    let (price, qty) = (PRICE - TICK, QTY);
    let signature = sign(
        sk,
        b"perpdex_v1_order",
        &[
            ALICE.as_slice(),
            &MARKET_ID.to_be_bytes(),
            &[0],
            &price.to_be_bytes(),
            &qty.to_be_bytes(),
            &[0, 0],
            &[0u8; 16],
            &ts.to_be_bytes(),
            &recv.to_be_bytes(),
            &[0, 0],
        ],
    );
    let input = placeOrderSignedCall {
        account: ALICE,
        marketId: MARKET_ID,
        side: 0,
        price,
        quantity: qty,
        orderType: 0,
        tif: 0,
        clientOrderId: FixedBytes::default(),
        timestamp: ts,
        recvWindow: recv,
        keyId: 0,
        flags: 0,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

/// v47: [`place_order`] with a take-profit and a stop-loss.
fn place_order_with_tpsl(sk: &SigningKey, ts: u64, recv: u64) -> Signed {
    let (price, qty) = (PRICE - TICK, QTY);
    let (tp, sl) = (PRICE + 10 * TICK, PRICE - 10 * TICK);
    let signature = sign(
        sk,
        b"perpdex_v1_tpsl_order",
        &[
            ALICE.as_slice(),
            &MARKET_ID.to_be_bytes(),
            &[0],
            &price.to_be_bytes(),
            &qty.to_be_bytes(),
            &[0, 0],
            &[0u8; 16],
            &tp.to_be_bytes(),
            &sl.to_be_bytes(),
            &ts.to_be_bytes(),
            &recv.to_be_bytes(),
            &[0, 0],
        ],
    );
    let input = placeOrderWithTpslSignedCall {
        account: ALICE,
        marketId: MARKET_ID,
        side: 0,
        price,
        quantity: qty,
        orderType: 0,
        tif: 0,
        clientOrderId: FixedBytes::default(),
        tpTriggerPrice: tp,
        slTriggerPrice: sl,
        timestamp: ts,
        recvWindow: recv,
        keyId: 0,
        flags: 0,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

fn cancel_order(sk: &SigningKey, ts: u64, recv: u64) -> Signed {
    let order_id = [0x0c; 32];
    let signature = sign(
        sk,
        b"perpdex_v1_cancel",
        &[
            ALICE.as_slice(),
            &order_id,
            &MARKET_ID.to_be_bytes(),
            &ts.to_be_bytes(),
            &recv.to_be_bytes(),
            &[0],
        ],
    );
    let input = cancelOrderSignedCall {
        account: ALICE,
        orderId: order_id.into(),
        marketId: MARKET_ID,
        timestamp: ts,
        recvWindow: recv,
        keyId: 0,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

fn set_leverage(sk: &SigningKey, ts: u64, recv: u64) -> Signed {
    set_leverage_to(sk, 3, ts, recv)
}

fn set_leverage_to(sk: &SigningKey, leverage: u64, ts: u64, recv: u64) -> Signed {
    let signature = sign(
        sk,
        b"perpdex_v1_leverage",
        &[
            ALICE.as_slice(),
            &MARKET_ID.to_be_bytes(),
            &leverage.to_be_bytes(),
            &ts.to_be_bytes(),
            &recv.to_be_bytes(),
            &[0],
        ],
    );
    let input = setLeverageSignedCall {
        account: ALICE,
        marketId: MARKET_ID,
        leverage,
        timestamp: ts,
        recvWindow: recv,
        keyId: 0,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

fn set_margin_type(sk: &SigningKey, ts: u64, recv: u64) -> Signed {
    let signature = sign(
        sk,
        b"perpdex_v1_margintype",
        &[
            ALICE.as_slice(),
            &MARKET_ID.to_be_bytes(),
            &[1],
            &ts.to_be_bytes(),
            &recv.to_be_bytes(),
            &[0],
        ],
    );
    let input = setMarginTypeSignedCall {
        account: ALICE,
        marketId: MARKET_ID,
        marginType: 1,
        timestamp: ts,
        recvWindow: recv,
        keyId: 0,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

fn transfer_fields<'a>(amount: &'a [u8; 8], ts: &'a [u8; 8], recv: &'a [u8; 8]) -> [&'a [u8]; 5] {
    [ALICE.as_slice(), amount, ts, recv, &[0]]
}

fn transfer_to_perp(sk: &SigningKey, ts: u64, recv: u64) -> Signed {
    let amount = 1_000u64;
    let (a, t, w) = (amount.to_be_bytes(), ts.to_be_bytes(), recv.to_be_bytes());
    let signature = sign(sk, b"perpdex_v1_xfer_to", &transfer_fields(&a, &t, &w));
    let input = transferToPerpSignedCall {
        account: ALICE,
        amount,
        timestamp: ts,
        recvWindow: recv,
        keyId: 0,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

fn transfer_from_perp(sk: &SigningKey, ts: u64, recv: u64) -> Signed {
    let amount = 1_000u64;
    let (a, t, w) = (amount.to_be_bytes(), ts.to_be_bytes(), recv.to_be_bytes());
    let signature = sign(sk, b"perpdex_v1_xfer_from", &transfer_fields(&a, &t, &w));
    let input = transferFromPerpSignedCall {
        account: ALICE,
        amount,
        timestamp: ts,
        recvWindow: recv,
        keyId: 0,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

fn batch_place(sk: &SigningKey, ts: u64, recv: u64) -> Signed {
    let orders = vec![PlaceItem {
        marketId: MARKET_ID,
        side: 0,
        price: PRICE - 2 * TICK,
        quantity: QTY,
        orderType: 0,
        tif: 0,
        clientOrderId: FixedBytes::default(),
        flags: 0,
    }];
    let msg = batch_place_message(TEST_CHAIN_ID, ALICE, 0, ts, recv, &orders);
    let signature: Bytes = sk.sign(&msg).to_bytes().to_vec().into();
    let input = batchPlaceOrdersSignedCall {
        account: ALICE,
        keyId: 0,
        timestamp: ts,
        recvWindow: recv,
        orders,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

fn batch_cancel(sk: &SigningKey, ts: u64, recv: u64) -> Signed {
    let order_ids = vec![FixedBytes([0x0b; 32])];
    let msg = batch_cancel_message(TEST_CHAIN_ID, ALICE, 0, ts, recv, &order_ids);
    let signature: Bytes = sk.sign(&msg).to_bytes().to_vec().into();
    let input = batchCancelOrdersSignedCall {
        account: ALICE,
        keyId: 0,
        timestamp: ts,
        recvWindow: recv,
        orderIds: order_ids,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

fn place_algo(sk: &SigningKey, ts: u64, recv: u64) -> Signed {
    let order_type = crate::types::AlgoOrderType::StopMarket as u8;
    let trigger = PRICE - 10 * TICK;
    let signature = sign(
        sk,
        b"perpdex_v1_algo",
        &[
            ALICE.as_slice(),
            &[0],
            &MARKET_ID.to_be_bytes(),
            &[1, order_type],
            &trigger.to_be_bytes(),
            &0u64.to_be_bytes(),
            &QTY.to_be_bytes(),
            &[0, 0],
            &[0u8; 16],
            &[0],
            &ts.to_be_bytes(),
            &recv.to_be_bytes(),
            &[0],
        ],
    );
    let input = placeAlgoOrderSignedCall {
        account: ALICE,
        algoType: 0,
        marketId: MARKET_ID,
        side: 1,
        orderType: order_type,
        triggerPrice: trigger,
        price: 0,
        quantity: QTY,
        tif: 0,
        workingType: 0,
        clientAlgoId: FixedBytes::default(),
        flags: 0,
        timestamp: ts,
        recvWindow: recv,
        keyId: 0,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

fn cancel_algo(sk: &SigningKey, ts: u64, recv: u64) -> Signed {
    let algo_id = [0x0a; 32];
    let signature = sign(
        sk,
        b"perpdex_v1_algocancel",
        &[
            ALICE.as_slice(),
            &algo_id,
            &MARKET_ID.to_be_bytes(),
            &ts.to_be_bytes(),
            &recv.to_be_bytes(),
            &[0],
        ],
    );
    let input = cancelAlgoOrderSignedCall {
        account: ALICE,
        algoId: algo_id.into(),
        marketId: MARKET_ID,
        timestamp: ts,
        recvWindow: recv,
        keyId: 0,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

/// `cancelAllOrdersSigned` (v44 V5a): ALICE holds nothing, so it passes with `(0, 0)`.
fn cancel_all_orders(sk: &SigningKey, ts: u64, recv: u64) -> Signed {
    let signature = sign(
        sk,
        b"perpdex_v1_mass_cancel",
        &[ALICE.as_slice(), &MARKET_ID.to_be_bytes(), &ts.to_be_bytes(), &recv.to_be_bytes(), &[0]],
    );
    let input = cancelAllOrdersSignedCall {
        account: ALICE,
        marketId: MARKET_ID,
        timestamp: ts,
        recvWindow: recv,
        keyId: 0,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

/// `addPositionMarginSigned` / `removePositionMarginSigned` (v46 A1): ALICE holds no position, so
/// either passes the window and is refused after its burn (`… no open position`).
fn position_margin(sk: &SigningKey, add: bool, ts: u64, recv: u64) -> Signed {
    let amount = 1_000u64;
    let prefix: &[u8] = if add { b"perpdex_v1_margin_add" } else { b"perpdex_v1_margin_remove" };
    let signature = sign(
        sk,
        prefix,
        &[
            ALICE.as_slice(),
            &MARKET_ID.to_be_bytes(),
            &amount.to_be_bytes(),
            &ts.to_be_bytes(),
            &recv.to_be_bytes(),
            &[0],
        ],
    );
    let input = if add {
        addPositionMarginSignedCall {
            account: ALICE,
            marketId: MARKET_ID,
            amount,
            timestamp: ts,
            recvWindow: recv,
            keyId: 0,
            signature: signature.clone(),
        }
        .abi_encode()
    } else {
        removePositionMarginSignedCall {
            account: ALICE,
            marketId: MARKET_ID,
            amount,
            timestamp: ts,
            recvWindow: recv,
            keyId: 0,
            signature: signature.clone(),
        }
        .abi_encode()
    };
    signed(input, &signature)
}

fn add_position_margin(sk: &SigningKey, ts: u64, recv: u64) -> Signed {
    position_margin(sk, true, ts, recv)
}

fn remove_position_margin(sk: &SigningKey, ts: u64, recv: u64) -> Signed {
    position_margin(sk, false, ts, recv)
}

/// The slot `revokeApiKeySigned`'s row revokes (v46 A2): [`world`] registers ALICE's key in it as
/// well as in slot 0, so the revoke kills its own slot and every other row — and the collecting
/// calls, which sign with slot 0 — keeps a live key.
const REVOKE_KEY_ID: u8 = 1;

/// `revokeApiKeySigned` (v46 A2): slot [`REVOKE_KEY_ID`] revokes itself.
fn revoke_api_key(sk: &SigningKey, ts: u64, recv: u64) -> Signed {
    let signature = sign(
        sk,
        b"perpdex_v1_key_revoke",
        &[ALICE.as_slice(), &ts.to_be_bytes(), &recv.to_be_bytes(), &[REVOKE_KEY_ID]],
    );
    let input = revokeApiKeySignedCall {
        account: ALICE,
        timestamp: ts,
        recvWindow: recv,
        keyId: REVOKE_KEY_ID,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

/// `modifyOrdersSigned` (v46 B), ALLOW_FAILURE: one cancel of an unknown id (a tag-0 record) and
/// one resting bid — accepted.
fn modify(sk: &SigningKey, ts: u64, recv: u64) -> Signed {
    let ids = vec![FixedBytes([0x0d; 32])];
    let orders = vec![PlaceItem {
        marketId: MARKET_ID,
        side: 0,
        price: PRICE - 3 * TICK,
        quantity: QTY,
        orderType: 0,
        tif: 0,
        clientOrderId: FixedBytes::default(),
        flags: 0,
    }];
    let mode = crate::interface::MODIFY_MODE_ALLOW_FAILURE;
    let msg =
        crate::trading::modify_message(TEST_CHAIN_ID, ALICE, 0, ts, recv, mode, &ids, &orders);
    let signature: Bytes = sk.sign(&msg).to_bytes().to_vec().into();
    let input = modifyOrdersSignedCall {
        account: ALICE,
        keyId: 0,
        timestamp: ts,
        recvWindow: recv,
        mode,
        cancelOrderIds: ids,
        newOrders: orders,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

/// `modifyOrderSigned` (v47) of an unknown id: refused after the burn.
fn modify_one(sk: &SigningKey, ts: u64, recv: u64) -> Signed {
    let (order_id, price) = ([0x0e; 32], PRICE - 4 * TICK);
    let signature = sign(
        sk,
        b"perpdex_v1_single_modify",
        &[
            ALICE.as_slice(),
            &order_id,
            &price.to_be_bytes(),
            &QTY.to_be_bytes(),
            &[0],
            &[0; 16],
            &ts.to_be_bytes(),
            &recv.to_be_bytes(),
            &[0],
        ],
    );
    let input = modifyOrderSignedCall {
        account: ALICE,
        orderId: order_id.into(),
        price,
        totalQuantity: QTY,
        tpslMode: 0,
        tpTriggerPrice: 0,
        slTriggerPrice: 0,
        timestamp: ts,
        recvWindow: recv,
        keyId: 0,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

/// Every signed selector.
const SELECTORS: [Selector; 17] = [
    Selector { name: "placeOrderSigned", build: place_order },
    Selector { name: "cancelOrderSigned", build: cancel_order },
    Selector { name: "batchPlaceOrdersSigned", build: batch_place },
    Selector { name: "batchCancelOrdersSigned", build: batch_cancel },
    Selector { name: "placeAlgoOrderSigned", build: place_algo },
    Selector { name: "cancelAlgoOrderSigned", build: cancel_algo },
    Selector { name: "setLeverageSigned", build: set_leverage },
    Selector { name: "setMarginTypeSigned", build: set_margin_type },
    Selector { name: "transferToPerpSigned", build: transfer_to_perp },
    Selector { name: "transferFromPerpSigned", build: transfer_from_perp },
    Selector { name: "cancelAllOrdersSigned", build: cancel_all_orders },
    Selector { name: "addPositionMarginSigned", build: add_position_margin },
    Selector { name: "removePositionMarginSigned", build: remove_position_margin },
    Selector { name: "revokeApiKeySigned", build: revoke_api_key },
    Selector { name: "modifyOrdersSigned", build: modify },
    Selector { name: "placeOrderWithTpslSigned", build: place_order_with_tpsl },
    Selector { name: "modifyOrderSigned", build: modify_one },
];

/// The table is EVERY signed selector — the shell's own list, `call::SIGNED_SELECTORS` — so a new
/// signed selector cannot ship without its recvWindow / clock-skew rows here.
#[test]
fn the_table_is_exactly_the_shells_signed_selectors() {
    let sk = SigningKey::from_bytes(&[0x3c; 32]);
    let ours: std::collections::BTreeSet<[u8; 4]> = SELECTORS
        .iter()
        .map(|s| (s.build)(&sk, T0, RECV).input[..4].try_into().unwrap())
        .collect();
    let shell: std::collections::BTreeSet<[u8; 4]> =
        crate::call::SIGNED_SELECTORS.iter().copied().collect();
    assert_eq!(ours.len(), SELECTORS.len(), "a selector is in the table twice");
    assert_eq!(ours, shell, "the recvWindow table and call::SIGNED_SELECTORS differ");
}

/// The market and ALICE's key, at block time `T0`.
fn world() -> (TestCtx, SigningKey) {
    let mut ctx = make_ctx();
    setup(&mut ctx);
    let sk = SigningKey::from_bytes(&[0x3c; 32]);
    register_keys(&mut ctx, &sk);
    at(&mut ctx, T0);
    (ctx, sk)
}

/// ALICE's key in slot 0 and in [`REVOKE_KEY_ID`]. Re-run after a first submission so that a
/// `revokeApiKeySigned` that revoked its slot is judged again by the window and the duplicate
/// probe, which a missing key would pre-empt (the key check comes first). Re-registering the SAME
/// public key re-arms nothing that was submitted: its marker stays (spec §6.3).
fn register_keys(ctx: &mut TestCtx, sk: &SigningKey) {
    register_key(ctx, ALICE, sk);
    let key = crate::types::ApiKey::legacy(sk.verifying_key().to_bytes(), 0);
    storage::save_api_key(ctx, ALICE, REVOKE_KEY_ID, key).unwrap();
}

fn at(ctx: &mut TestCtx, t: u64) {
    ctx.block.timestamp = U256::from(t);
}

fn writes(ctx: &mut TestCtx) -> u64 {
    JournalTr::perp_write_count(ctx.journal_mut())
}

fn seen(ctx: &mut TestCtx, s: &Signed) -> bool {
    storage::is_signature_seen(ctx, &s.hash).unwrap()
}

/// Sends `s` through the shell (a relayer, CAROL); `Some(reason)` if it reverted.
fn send(ctx: &mut TestCtx, s: &Signed) -> Option<String> {
    let out = run_perp_dex_call(&s.input, GAS, CAROL, U256::ZERO, false, ctx)
        .expect("a signed call must not hard-fail");
    out.reverted.then(|| {
        alloy_sol_types::Revert::abi_decode(&out.bytes)
            .map(|r| r.reason)
            .unwrap_or_else(|_| String::from_utf8_lossy(&out.bytes).into_owned())
    })
}

/// `s` is refused with exactly `reason`, writes nothing at all (`perp_write_count` is revert-blind,
/// so a rolled-back write would still show), and leaves its marker as it was.
#[track_caller]
fn refused_write_clean(ctx: &mut TestCtx, s: &Signed, reason: &str) {
    let (before, was_seen) = (writes(ctx), seen(ctx, s));
    assert_eq!(send(ctx, s).as_deref(), Some(reason));
    assert_eq!(writes(ctx), before, "{reason}: a write");
    assert_eq!(seen(ctx, s), was_seen, "{reason}: the marker moved");
}

/// `s` passed the window: it was submitted (accepted, or refused after its burn) and its
/// signature is spent.
#[track_caller]
fn burned(ctx: &mut TestCtx, name: &str, s: &Signed) {
    assert!(!seen(ctx, s), "{name}: a fresh signature");
    if let Some(reason) = send(ctx, s) {
        assert!(!reason.contains("timestamp"), "{name}: refused by the window: {reason}");
    }
    assert!(seen(ctx, s), "{name}: the signature was not spent");
}

/// Outside its window a signature is refused before anything is written: older than the window
/// (capped at 60 s, and 0 meaning "this second only"), or more than 5 s ahead of the block.
#[test]
fn every_signed_selector_refuses_a_signature_outside_its_window_write_clean() {
    for sel in &SELECTORS {
        let (mut ctx, sk) = world();
        let expired = format!("{}: timestamp expired (outside recvWindow)", sel.name);
        let future = format!("{}: timestamp is in the future", sel.name);
        for (ts, recv) in [(T0 - RECV - 1, RECV), (T0 - 1, 0), (T0 - RECV - 1, u64::MAX)] {
            refused_write_clean(&mut ctx, &(sel.build)(&sk, ts, recv), &expired);
        }
        refused_write_clean(&mut ctx, &(sel.build)(&sk, T0 + 6, RECV), &future);
    }
}

/// Both edges are inclusive: a signature exactly `recvWindow` old, or exactly 5 s ahead, passes the
/// window (and is spent).
#[test]
fn every_signed_selector_admits_both_edges_of_its_window() {
    for sel in &SELECTORS {
        for ts in [T0 - RECV, T0 + 5] {
            let (mut ctx, sk) = world();
            burned(&mut ctx, sel.name, &(sel.build)(&sk, ts, RECV));
        }
    }
}

/// The replay the seen log's GC relies on the window to refuse: submitted at `T0`, its marker
/// collected `R` buckets later by another signed call, then the byte-identical calldata sent again
/// — refused as expired, nothing written.
#[test]
fn every_signed_selector_refuses_a_resend_after_the_gc_collected_its_marker() {
    let collect_at = (T0 / W + R) * W;
    for sel in &SELECTORS {
        let (mut ctx, sk) = world();
        let first = (sel.build)(&sk, T0, RECV);
        burned(&mut ctx, sel.name, &first);
        register_keys(&mut ctx, &sk);

        // One bucket short of collection the marker is held…
        at(&mut ctx, collect_at - W);
        burned(&mut ctx, "a collecting call", &set_leverage_to(&sk, 4, collect_at - W, RECV));
        assert!(seen(&mut ctx, &first), "{}: collected early", sel.name);
        // … and `R` buckets behind the block another signed call's GC collects it.
        at(&mut ctx, collect_at);
        burned(&mut ctx, "a collecting call", &set_leverage_to(&sk, 5, collect_at, RECV));
        assert!(!seen(&mut ctx, &first), "{}: the GC did not collect the marker", sel.name);

        let expired = format!("{}: timestamp expired (outside recvWindow)", sel.name);
        refused_write_clean(&mut ctx, &first, &expired);
    }
}

/// While the marker is still held, an expired resend is refused by the WINDOW, not as a duplicate:
/// every site checks the window before its duplicate probe.
#[test]
fn every_signed_selector_checks_its_window_before_its_duplicate_probe() {
    for sel in &SELECTORS {
        let (mut ctx, sk) = world();
        let first = (sel.build)(&sk, T0, RECV);
        burned(&mut ctx, sel.name, &first);
        register_keys(&mut ctx, &sk);
        assert_eq!(
            send(&mut ctx, &first),
            Some(format!("{}: duplicate signature (already submitted)", sel.name)),
            "inside the window, the resend is a duplicate"
        );
        at(&mut ctx, T0 + RECV + 1);
        assert!(seen(&mut ctx, &first), "{}: the marker is still held", sel.name);
        let expired = format!("{}: timestamp expired (outside recvWindow)", sel.name);
        refused_write_clean(&mut ctx, &first, &expired);
    }
}
