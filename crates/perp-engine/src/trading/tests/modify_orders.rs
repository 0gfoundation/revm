//! v46 B — `modifyOrders` / `modifyOrdersSigned` (`docs/perpdex-v46-spec.md` §2.3, §5.3–§5.5,
//! §6.4, §7.2 B): ONE call cancels a list of the caller's book orders, then places a list of new
//! orders, in one batch working set; `STOP_ON_FAILURE` pre-checks every verdict that is constant
//! for the call and reverts write-clean on the first failure; the mid-price samples are taken once,
//! after the call.

use super::batch_cancel::{decode_statuses, expect, register_key, Status, SIGNED_RECV, SIGNED_TS};
use super::*;
use crate::{
    batch::{PerpBatchReason, PerpBatchTag, BASE_BATCH_GAS},
    interface::IPerpDex::{
        asSubAccountCall, batchCancelOrdersCall, batchPlaceOrdersCall, createSubAccountCall,
        getBookLevelCall, modifyOrdersCall, modifyOrdersSignedCall, OrderCancelled, OrderPlaced,
        PlaceItem,
    },
    interface::{MODIFY_MODE_ALLOW_FAILURE as ALLOW, MODIFY_MODE_STOP_ON_FAILURE as STOP},
    types::{Order, OrderType, Side, TimeInForce},
    CANCEL_ORDER_GAS, PLACE_ORDER_GAS,
};
use ed25519_dalek::{Signer, SigningKey};
use primitives::{keccak256, Log};

/// Above the largest modify charge (`20_000 + 256·80_000 + 64·200_000` = 33_300_000).
const GAS: u64 = 40_000_000;
/// A second market (a copy of the default one) for the cross-market cases.
const MARKET_2: u64 = 2;
/// Copies of the default market, HALTED and REDUCE-ONLY by their own status.
const HALTED_MARKET: u64 = 3;
const REDUCE_ONLY_MARKET: u64 = 4;
const RO: u8 = 1;

// ── helpers ────────────────────────────────────────────────────────────────────────────────────

fn item(market_id: u64, side: u8, price: u64, qty: u64, tif: u8, flags: u8) -> PlaceItem {
    PlaceItem {
        marketId: market_id,
        side,
        price,
        quantity: qty,
        orderType: 0,
        tif,
        clientOrderId: FixedBytes::default(),
        flags,
    }
}

/// A GTC limit of `QTY` on the default market.
fn gtc(side: u8, price: u64) -> PlaceItem {
    item(MARKET_ID, side, price, QTY, 0, 0)
}

fn ids_of(ids: &[[u8; 32]]) -> Vec<FixedBytes<32>> {
    ids.iter().map(|i| FixedBytes(*i)).collect()
}

fn modify_input(mode: u8, ids: &[[u8; 32]], items: &[PlaceItem]) -> Vec<u8> {
    modifyOrdersCall { mode, cancelOrderIds: ids_of(ids), newOrders: items.to_vec() }.abi_encode()
}

/// A modify that landed: both blobs, the gas it was charged, its logs.
#[derive(Debug)]
struct Modified {
    cancels: Vec<Status>,
    places: Vec<Status>,
    gas: u64,
    logs: Vec<Log>,
}

/// One call through the shell: `Ok` the landed modify, `Err` the revert reason (and its gas).
fn send(ctx: &mut TestCtx, caller: Address, input: &[u8]) -> Result<Modified, (String, u64)> {
    let _ = JournalTr::take_logs(ctx.journal_mut());
    let out = run_perp_dex_call(input, GAS, caller, U256::ZERO, false, ctx)
        .expect("a modify must succeed or revert cleanly, not hard-fail");
    let logs = JournalTr::take_logs(ctx.journal_mut());
    if out.reverted {
        assert!(logs.is_empty(), "a reverted modify logged");
        return Err((super::batch_cancel::revert_reason(&out), out.gas_used));
    }
    let r = modifyOrdersCall::abi_decode_returns(&out.bytes).unwrap();
    Ok(Modified {
        cancels: decode_statuses(&r.cancelStatuses),
        places: decode_statuses(&r.placeStatuses),
        gas: out.gas_used,
        logs,
    })
}

fn modify(
    ctx: &mut TestCtx,
    caller: Address,
    mode: u8,
    ids: &[[u8; 32]],
    items: &[PlaceItem],
) -> Result<Modified, (String, u64)> {
    send(ctx, caller, &modify_input(mode, ids, items))
}

fn nonce(ctx: &mut TestCtx, user: Address) -> u64 {
    storage::load_user_nonce(ctx, user).unwrap()
}

fn writes(ctx: &mut TestCtx) -> u64 {
    JournalTr::perp_write_count(ctx.journal_mut())
}

fn rests(ctx: &mut TestCtx, id: [u8; 32]) -> bool {
    storage::load_order(ctx, &id).unwrap().is_some()
}

/// The FIFO of one price level, through `getBookLevel`.
fn level(ctx: &mut TestCtx, side: u8, price: u64) -> Vec<[u8; 32]> {
    let input = getBookLevelCall { marketId: MARKET_ID, side, price }.abi_encode();
    let out = run_perp_dex_call(&input, GAS, CAROL, U256::ZERO, true, ctx).unwrap();
    assert!(!out.reverted);
    getBookLevelCall::abi_decode_returns(&out.bytes).unwrap().into_iter().map(|i| i.0).collect()
}

/// An UNTRIGGERED conditional order of `owner` under `id` (its record only — the cancel path
/// refuses it before it looks anywhere else).
fn conditional(ctx: &mut TestCtx, id: [u8; 32], owner: Address) {
    let order = Order {
        owner: owner.0 .0,
        market_id: MARKET_ID,
        side: Side::Sell,
        price: PRICE,
        quantity: QTY,
        filled: 0,
        order_type: OrderType::Market,
        tif: TimeInForce::Gtc,
        status: OrderStatus::Open,
        reduce_only: true,
        trigger_price: PRICE - 10 * TICK,
        trigger_up: false,
        close_position: false,
        stp: Default::default(),
        position_generation: 0,
        trail_bps: 0,
        attached: Default::default(),
    };
    storage::save_order(ctx, &id, &order).unwrap();
}

/// Copies of the default market: [`MARKET_2`] (normal), [`HALTED_MARKET`], [`REDUCE_ONLY_MARKET`].
fn more_markets(ctx: &mut TestCtx) {
    for (id, status) in [
        (MARKET_2, crate::types::TRADING_STATUS_NORMAL),
        (HALTED_MARKET, crate::types::TRADING_STATUS_HALTED),
        (REDUCE_ONLY_MARKET, crate::types::TRADING_STATUS_REDUCE_ONLY),
    ] {
        let mut m = storage::load_market(ctx, MARKET_ID).unwrap().unwrap();
        m.market_id = id;
        m.status = status;
        storage::save_market(ctx, &m).unwrap();
    }
}

fn world() -> TestCtx {
    let mut ctx = make_ctx();
    setup(&mut ctx);
    more_markets(&mut ctx);
    let _ = JournalTr::take_logs(ctx.journal_mut());
    ctx
}

fn accepted(id: [u8; 32]) -> Status {
    expect(PerpBatchTag::Accepted, id, PerpBatchReason::None)
}

fn rejected(id: [u8; 32], reason: PerpBatchReason) -> Status {
    expect(PerpBatchTag::Rejected, id, reason)
}

fn cancel_reasons(logs: &[Log]) -> Vec<([u8; 32], u8)> {
    logs.iter()
        .filter(|l| l.data.topics().first() == Some(&OrderCancelled::SIGNATURE_HASH))
        .map(|l| {
            let e = OrderCancelled::decode_raw_log(l.data.topics(), &l.data.data).unwrap();
            (e.orderId.0, e.reason)
        })
        .collect()
}

fn placed_ids(logs: &[Log]) -> Vec<[u8; 32]> {
    logs.iter()
        .filter(|l| l.data.topics().first() == Some(&OrderPlaced::SIGNATURE_HASH))
        .map(|l| OrderPlaced::decode_raw_log(l.data.topics(), &l.data.data).unwrap().orderId.0)
        .collect()
}

// ── signed helpers ─────────────────────────────────────────────────────────────────────────────

fn sk() -> SigningKey {
    SigningKey::from_bytes(&[0x4b; 32])
}

/// ALICE's signed modify at the block's second, and its signature.
fn signed_input(mode: u8, ids: &[[u8; 32]], items: &[PlaceItem]) -> (Vec<u8>, [u8; 64]) {
    signed_input_as(mode, mode, ids, items)
}

/// Signed over `signed_mode`, sent with `sent_mode` (a relayer's tampering when they differ).
fn signed_input_as(
    signed_mode: u8,
    sent_mode: u8,
    ids: &[[u8; 32]],
    items: &[PlaceItem],
) -> (Vec<u8>, [u8; 64]) {
    let ids = ids_of(ids);
    let msg = crate::trading::modify_message(
        TEST_CHAIN_ID,
        ALICE,
        0,
        SIGNED_TS,
        SIGNED_RECV,
        signed_mode,
        &ids,
        items,
    );
    let sig = sk().sign(&msg).to_bytes();
    let input = modifyOrdersSignedCall {
        account: ALICE,
        keyId: 0,
        timestamp: SIGNED_TS,
        recvWindow: SIGNED_RECV,
        mode: sent_mode,
        cancelOrderIds: ids,
        newOrders: items.to_vec(),
        signature: sig.to_vec().into(),
    }
    .abi_encode();
    (input, sig)
}

fn signed_world() -> TestCtx {
    let mut ctx = world();
    register_key(&mut ctx, ALICE, &sk());
    ctx
}

fn seen(ctx: &mut TestCtx, sig: &[u8; 64]) -> bool {
    storage::is_signature_seen(ctx, &keccak256(sig).0).unwrap()
}

// ── §7.2 B test 1: the order of operations, the ids, the queue ──────────────────────────────────

/// STOP_ON_FAILURE, every item good: the cancels land first, in calldata order, then the new
/// orders; the direct ids are the nonce chain advanced by the accepted new orders; the old ids are
/// gone; a new order joins the BACK of its level, behind another user's order at that price; the
/// charge is the batch rule over both lists.
#[test]
fn a_modify_cancels_then_places_and_the_new_orders_queue_at_the_back() {
    let mut ctx = world();
    let a = place(&mut ctx, ALICE, 0, PRICE - TICK, QTY, 0, 0);
    let b = place(&mut ctx, ALICE, 0, PRICE - 2 * TICK, QTY, 0, 0);
    let bobs = place(&mut ctx, BOB, 0, PRICE - 3 * TICK, QTY, 0, 0);
    let base = nonce(&mut ctx, ALICE);

    let new = [gtc(0, PRICE - 3 * TICK), gtc(0, PRICE - 4 * TICK)];
    let m = modify(&mut ctx, ALICE, STOP, &[a, b], &new).unwrap();
    let (n0, n1) = (derive_order_id(ALICE, base), derive_order_id(ALICE, base + 1));
    assert_eq!(m.cancels, vec![accepted(a), accepted(b)]);
    assert_eq!(m.places, vec![accepted(n0), accepted(n1)]);
    assert_eq!(m.gas, BASE_BATCH_GAS + 2 * CANCEL_ORDER_GAS + 2 * PLACE_ORDER_GAS);
    assert_eq!(nonce(&mut ctx, ALICE), base + 2, "advanced by the accepted new orders");
    assert!(!rests(&mut ctx, a) && !rests(&mut ctx, b), "the old ids are gone");
    assert!(rests(&mut ctx, n0) && rests(&mut ctx, n1));
    assert_eq!(level(&mut ctx, 0, PRICE - 3 * TICK), vec![bobs, n0], "behind BOB's order");
    // The logs: both cancels (reason 0, the owner's request) before the first new order.
    assert_eq!(cancel_reasons(&m.logs), vec![(a, 0), (b, 0)]);
    assert_eq!(placed_ids(&m.logs), vec![n0, n1]);
    let first_placed = m
        .logs
        .iter()
        .position(|l| l.data.topics().first() == Some(&OrderPlaced::SIGNATURE_HASH))
        .unwrap();
    let last_cancel = m
        .logs
        .iter()
        .rposition(|l| l.data.topics().first() == Some(&OrderCancelled::SIGNATURE_HASH))
        .unwrap();
    assert!(last_cancel < first_placed, "cancels first");
}

/// The signed twin: the new orders' ids are `keccak256(signature ‖ u32BE(k))`, the nonce is not
/// touched, the signature is spent, and the same bytes again are a duplicate.
#[test]
fn a_signed_modify_derives_ids_from_the_signature_and_leaves_the_nonce() {
    let mut ctx = signed_world();
    let a = place(&mut ctx, ALICE, 0, PRICE - TICK, QTY, 0, 0);
    let base = nonce(&mut ctx, ALICE);
    let items = [gtc(0, PRICE - 2 * TICK), gtc(1, PRICE + 2 * TICK)];
    let (input, sig) = signed_input(STOP, &[a], &items);
    let m = send(&mut ctx, CAROL, &input).unwrap();
    let id = |k: u32| {
        let mut buf = [0u8; 68];
        buf[..64].copy_from_slice(&sig);
        buf[64..].copy_from_slice(&k.to_be_bytes());
        keccak256(buf).0
    };
    assert_eq!(m.cancels, vec![accepted(a)]);
    assert_eq!(m.places, vec![accepted(id(0)), accepted(id(1))]);
    assert_eq!(m.gas, BASE_BATCH_GAS + CANCEL_ORDER_GAS + 2 * PLACE_ORDER_GAS);
    assert_eq!(nonce(&mut ctx, ALICE), base, "the nonce is not touched");
    assert!(seen(&mut ctx, &sig));
    let (reason, _) = send(&mut ctx, CAROL, &input).unwrap_err();
    assert_eq!(reason, "modifyOrdersSigned: duplicate signature (already submitted)");
}

// ── §7.2 B tests 2 and 3: STOP_ON_FAILURE refuses write-clean ───────────────────────────────────

/// The cancel-replace race the mode exists for: a target filled earlier in the block. The whole
/// call reverts with the cancel's text and its index, writing nothing (direct) or only the burn
/// (signed); the other target still rests.
#[test]
fn stop_on_failure_places_nothing_when_a_target_already_filled() {
    for signed in [false, true] {
        let mut ctx = signed_world();
        let a = place(&mut ctx, ALICE, 0, PRICE - TICK, QTY, 0, 0);
        let b = place(&mut ctx, ALICE, 0, PRICE - 2 * TICK, QTY, 0, 0);
        place(&mut ctx, BOB, 1, PRICE - TICK, QTY, 0, 1); // BOB's IOC takes `a`
        assert!(!rests(&mut ctx, a));
        let base = nonce(&mut ctx, ALICE);
        let items = [gtc(0, PRICE - 3 * TICK)];
        let w = writes(&mut ctx);
        let sticky = JournalTr::perp_sticky_write_count(ctx.journal_mut());
        let (input, sig) = if signed {
            signed_input(STOP, &[b, a], &items)
        } else {
            (modify_input(STOP, &[b, a], &items), [0u8; 64])
        };
        let caller = if signed { CAROL } else { ALICE };
        let (reason, gas) = send(&mut ctx, caller, &input).unwrap_err();
        let sel = if signed { "modifyOrdersSigned" } else { "modifyOrders" };
        assert_eq!(reason, format!("{sel}: cancel item 1: cancelOrder: order not found"));
        assert_eq!(gas, BASE_BATCH_GAS + 2 * CANCEL_ORDER_GAS + PLACE_ORDER_GAS, "billed in full");
        assert!(rests(&mut ctx, b), "the other target still rests");
        assert_eq!(nonce(&mut ctx, ALICE), base);
        // Only the burn: every write the call made is a sticky (replay-guard) one.
        let burned = JournalTr::perp_sticky_write_count(ctx.journal_mut()) - sticky;
        assert_eq!(writes(&mut ctx) - w, burned, "nothing but the burn is written");
        if signed {
            assert!(seen(&mut ctx, &sig), "the signature is spent");
            assert!(burned > 0);
        } else {
            assert_eq!(writes(&mut ctx), w, "nothing written");
        }
    }
}

/// Every pre-check refusal: its exact text, `k` its index in its own list, the first failure in
/// calldata order (cancels before orders), nothing written.
#[test]
fn every_stop_on_failure_refusal_reverts_write_clean_with_its_text() {
    let missing = [0x11; 32];
    let cond = [0x22; 32];
    type Arrange = fn(&mut TestCtx);
    /// `(name, arrangement, picks from the id pool, new orders, the refusal)`.
    type Case = (&'static str, Arrange, Vec<usize>, Vec<PlaceItem>, &'static str);
    let none: Arrange = |_| {};
    let cases: Vec<Case> = vec![
        (
            "duplicate id",
            none,
            vec![0, 1, 0],
            vec![],
            "modifyOrders: cancel item 2: duplicate order id",
        ),
        (
            "unknown id (first failure wins over a later duplicate)",
            none,
            vec![0, 3, 0],
            vec![],
            "modifyOrders: cancel item 1: cancelOrder: order not found",
        ),
        (
            "another account's id",
            none,
            vec![2],
            vec![],
            "modifyOrders: cancel item 0: cancelOrder: not owner",
        ),
        (
            "an untriggered conditional's id",
            none,
            vec![4],
            vec![],
            "modifyOrders: cancel item 0: cancelOrder: order not cancellable (an untriggered \
             conditional order — use cancelAlgoOrder)",
        ),
        (
            "cancels before orders",
            none,
            vec![0, 3],
            vec![gtc(0, PRICE + 1)],
            "modifyOrders: cancel item 1: cancelOrder: order not found",
        ),
        (
            "a bad tick",
            none,
            vec![0],
            vec![gtc(0, PRICE - 5 * TICK), gtc(0, PRICE + 1)],
            "modifyOrders: order item 1: placeOrder: price not multiple of tick_size",
        ),
        (
            "a halted market",
            none,
            vec![0],
            vec![item(HALTED_MARKET, 0, PRICE - TICK, QTY, 0, 0)],
            "modifyOrders: order item 0: placeOrder: market halted",
        ),
        (
            "a plain order on a reduce-only market",
            none,
            vec![0],
            vec![item(REDUCE_ONLY_MARKET, 0, PRICE - TICK, QTY, 0, 0)],
            "modifyOrders: order item 0: placeOrder: market is reduce-only; only reduce-only \
             orders are accepted",
        ),
        (
            "below the minimum notional",
            |c| {
                let mut m = storage::load_market(c, MARKET_ID).unwrap().unwrap();
                m.min_notional = 1_000_000_000;
                storage::save_market(c, &m).unwrap();
            },
            vec![0],
            vec![gtc(0, PRICE - 5 * TICK)],
            "modifyOrders: order item 0: placeOrder: notional below minimum",
        ),
        (
            "an account in liquidation",
            |c| {
                let flag = crate::types::LIQ_FLAG_IN_LIQUIDATION;
                storage::mutate_account(c, ALICE, |a| a.liq_flags |= flag).unwrap();
            },
            vec![0],
            vec![gtc(0, PRICE - 5 * TICK)],
            "modifyOrders: order item 0: placeOrder: -2023 User in liquidation mode now. Only \
             reduce-only and closePosition orders are accepted",
        ),
    ];
    for (name, arrange, picks, items, want) in cases {
        let mut ctx = world();
        let a = place(&mut ctx, ALICE, 0, PRICE - TICK, QTY, 0, 0);
        let b = place(&mut ctx, ALICE, 0, PRICE - 2 * TICK, QTY, 0, 0);
        let bobs = place(&mut ctx, BOB, 1, PRICE + TICK, QTY, 0, 0);
        conditional(&mut ctx, cond, ALICE);
        arrange(&mut ctx);
        let pool = [a, b, bobs, missing, cond];
        let ids: Vec<[u8; 32]> = picks.iter().map(|&i| pool[i]).collect();
        let base = nonce(&mut ctx, ALICE);
        let w = writes(&mut ctx);
        let (reason, _) = modify(&mut ctx, ALICE, STOP, &ids, &items)
            .err()
            .unwrap_or_else(|| panic!("[{name}] was accepted"));
        assert_eq!(reason, want, "[{name}]");
        assert_eq!(writes(&mut ctx), w, "[{name}] wrote");
        assert!(rests(&mut ctx, a) && rests(&mut ctx, b), "[{name}] a target moved");
        assert_eq!(nonce(&mut ctx, ALICE), base, "[{name}]");
    }
}

/// The signed path: the calldata refusals (an invalid mode, an empty call) come BEFORE the key and
/// spend nothing; a pre-check refusal comes AFTER the burn, under its own selector name; a mode the
/// relayer rewrote fails verification.
#[test]
fn signed_refusals_spend_the_signature_only_after_the_preamble() {
    let mut ctx = signed_world();
    let a = place(&mut ctx, ALICE, 0, PRICE - TICK, QTY, 0, 0);
    let items = [gtc(0, PRICE - 2 * TICK)];

    for (mode, ids, items, want) in [
        (7u8, vec![a], items.to_vec(), "modifyOrdersSigned: invalid mode"),
        (STOP, vec![], vec![], "modifyOrdersSigned: empty batch"),
    ] {
        let (input, sig) = signed_input(mode, &ids, &items);
        let w = writes(&mut ctx);
        assert_eq!(send(&mut ctx, CAROL, &input).unwrap_err().0, want);
        assert_eq!(writes(&mut ctx), w);
        assert!(!seen(&mut ctx, &sig), "{want}: spent");
    }

    let (input, sig) = signed_input_as(STOP, ALLOW, &[a], &items);
    assert_eq!(
        send(&mut ctx, CAROL, &input).unwrap_err().0,
        "modifyOrdersSigned: signature verification failed",
        "a relayer cannot turn STOP_ON_FAILURE into ALLOW_FAILURE"
    );
    assert!(!seen(&mut ctx, &sig));

    let (input, sig) = signed_input(STOP, &[a, a], &items);
    let (w, sticky) = (writes(&mut ctx), JournalTr::perp_sticky_write_count(ctx.journal_mut()));
    assert_eq!(
        send(&mut ctx, CAROL, &input).unwrap_err().0,
        "modifyOrdersSigned: cancel item 1: duplicate order id"
    );
    assert!(seen(&mut ctx, &sig), "a pre-check refusal comes after the burn");
    let burned = JournalTr::perp_sticky_write_count(ctx.journal_mut()) - sticky;
    assert_eq!(writes(&mut ctx) - w, burned, "only the burn is written");
    assert!(rests(&mut ctx, a));
    assert_eq!(
        send(&mut ctx, CAROL, &input).unwrap_err().0,
        "modifyOrdersSigned: duplicate signature (already submitted)"
    );
}

// ── v46 D: the key's market scope over both lists (§7.2 B tests 3 and 4, spec Q58) ─────────────

/// [`signed_world`] with ALICE's slot-0 key scoped to [`MARKET_ID`] (v46 D).
fn scoped_world() -> TestCtx {
    let mut ctx = signed_world();
    let mut k = crate::types::ApiKey::legacy(sk().verifying_key().to_bytes(), 0);
    k.markets = vec![MARKET_ID];
    storage::save_api_key(&mut ctx, ALICE, 0, k).unwrap();
    ctx
}

/// ALICE's GTC bid on [`MARKET_2`], placed by a direct modify; its id.
fn rest_on_market_2(ctx: &mut TestCtx, price: u64) -> [u8; 32] {
    let m = modify(ctx, ALICE, ALLOW, &[], &[item(MARKET_2, 0, price, QTY, 0, 0)]).unwrap();
    m.places[0].order_id
}

/// **STOP_ON_FAILURE** (B test 3, Q58): a cancel target or a new order outside the key's
/// whitelist reverts the whole call after the burn, with its list and index — nothing cancelled or
/// placed. The scope comes after a target's `order not found` (Q57) and before a new order's
/// static checks.
#[test]
fn stop_on_failure_refuses_a_list_item_outside_the_key_scope() {
    let mut ctx = scoped_world();
    let a = place(&mut ctx, ALICE, 0, PRICE - TICK, QTY, 0, 0);
    let b = rest_on_market_2(&mut ctx, PRICE - TICK);
    let pre = "modifyOrdersSigned: ";
    for (ids, items, want) in [
        (
            vec![a, b],
            vec![gtc(0, PRICE - 2 * TICK)],
            "cancel item 1: cancelOrder: api key not permitted for this market",
        ),
        (
            vec![a],
            vec![gtc(0, PRICE - 2 * TICK), item(MARKET_2, 0, PRICE - 2 * TICK, QTY, 0, 0)],
            "order item 1: placeOrder: api key not permitted for this market",
        ),
        (vec![[0x11; 32], b], vec![], "cancel item 0: cancelOrder: order not found"),
        (
            vec![a],
            vec![item(MARKET_2, 0, PRICE + 1, QTY, 0, 0)],
            "order item 0: placeOrder: api key not permitted for this market",
        ),
    ] {
        let (input, sig) = signed_input(STOP, &ids, &items);
        let (w, base) = (writes(&mut ctx), nonce(&mut ctx, ALICE));
        let sticky = JournalTr::perp_sticky_write_count(ctx.journal_mut());
        assert_eq!(send(&mut ctx, CAROL, &input).unwrap_err().0, format!("{pre}{want}"));
        assert!(seen(&mut ctx, &sig), "{want}: the refusal comes after the burn");
        assert!(writes(&mut ctx) > w);
        let burned = JournalTr::perp_sticky_write_count(ctx.journal_mut()) - sticky;
        assert_eq!(writes(&mut ctx) - w, burned, "{want}: only the burn is written");
        assert!(rests(&mut ctx, a) && rests(&mut ctx, b), "{want}: nothing was cancelled");
        assert_eq!(nonce(&mut ctx, ALICE), base);
    }
}

/// **ALLOW_FAILURE** (B test 4, Q58): such items are tag-0 records — reason 5 for a cancel, 39
/// for a new order — and the items inside the whitelist land.
#[test]
fn allow_failure_records_the_items_outside_the_key_scope() {
    let mut ctx = scoped_world();
    let a = place(&mut ctx, ALICE, 0, PRICE - TICK, QTY, 0, 0);
    let b = rest_on_market_2(&mut ctx, PRICE - TICK);
    let items = [gtc(0, PRICE - 2 * TICK), item(MARKET_2, 0, PRICE - 2 * TICK, QTY, 0, 0)];
    let (input, sig) = signed_input(ALLOW, &[b, a], &items);
    let m = send(&mut ctx, CAROL, &input).unwrap();
    let mut buf = [0u8; 68];
    buf[..64].copy_from_slice(&sig);
    let first = keccak256(buf).0;
    assert_eq!(
        m.cancels,
        vec![rejected(b, PerpBatchReason::KeyMarketNotPermitted), accepted(a)]
    );
    assert_eq!(
        m.places,
        vec![accepted(first), rejected([0; 32], PerpBatchReason::PlaceKeyMarketNotPermitted)]
    );
    assert!(rests(&mut ctx, b) && !rests(&mut ctx, a) && rests(&mut ctx, first));
    assert_eq!(cancel_reasons(&m.logs), vec![(a, 0)]);
}

// ── §7.2 B test 4: ALLOW_FAILURE ────────────────────────────────────────────────────────────────

/// The same cases become tag-0 records — reasons 1 (unknown), 2 (another account's), 3 (a
/// conditional), 1 again for a duplicate at its second occurrence — the remaining cancels land,
/// and the new orders are placed or refused each on its own.
#[test]
fn allow_failure_records_gone_targets_and_places_anyway() {
    let mut ctx = world();
    let a = place(&mut ctx, ALICE, 0, PRICE - TICK, QTY, 0, 0);
    let b = place(&mut ctx, ALICE, 0, PRICE - 2 * TICK, QTY, 0, 0);
    let bobs = place(&mut ctx, BOB, 1, PRICE + TICK, QTY, 0, 0);
    let (missing, cond) = ([0x11; 32], [0x22; 32]);
    conditional(&mut ctx, cond, ALICE);
    let base = nonce(&mut ctx, ALICE);

    let items = [
        gtc(0, PRICE - 3 * TICK),
        gtc(0, PRICE + 1),
        item(HALTED_MARKET, 0, PRICE - TICK, QTY, 0, 0),
        item(REDUCE_ONLY_MARKET, 0, PRICE - TICK, QTY, 0, 0),
        gtc(0, PRICE - 4 * TICK),
    ];
    let m = modify(&mut ctx, ALICE, ALLOW, &[missing, a, bobs, cond, a, b], &items).unwrap();
    assert_eq!(
        m.cancels,
        vec![
            rejected(missing, PerpBatchReason::OrderNotFound),
            accepted(a),
            rejected(bobs, PerpBatchReason::NotOwner),
            rejected(cond, PerpBatchReason::NotCancellable),
            rejected(a, PerpBatchReason::OrderNotFound),
            accepted(b),
        ]
    );
    let zero = [0u8; 32];
    assert_eq!(
        m.places,
        vec![
            accepted(derive_order_id(ALICE, base)),
            rejected(zero, PerpBatchReason::PriceTickSize),
            rejected(zero, PerpBatchReason::MarketHalted),
            rejected(zero, PerpBatchReason::MarketReduceOnly),
            accepted(derive_order_id(ALICE, base + 1)),
        ]
    );
    assert_eq!(nonce(&mut ctx, ALICE), base + 2, "only the accepted new orders consumed ids");
    assert!(rests(&mut ctx, bobs) && rests(&mut ctx, cond), "the refused targets are untouched");
    assert_eq!(cancel_reasons(&m.logs), vec![(a, 0), (b, 0)]);
}

/// §7.2 B test 14: ALLOW_FAILURE with every item refused writes nothing and commits no nonce.
#[test]
fn an_all_refused_allow_failure_modify_writes_nothing() {
    let mut ctx = world();
    place(&mut ctx, ALICE, 0, PRICE - TICK, QTY, 0, 0);
    let base = nonce(&mut ctx, ALICE);
    let w = writes(&mut ctx);
    let m = modify(&mut ctx, ALICE, ALLOW, &[[0x11; 32]], &[gtc(0, PRICE + 1)]).unwrap();
    assert_eq!(m.cancels, vec![rejected([0x11; 32], PerpBatchReason::OrderNotFound)]);
    assert_eq!(m.places, vec![rejected([0; 32], PerpBatchReason::PriceTickSize)]);
    assert_eq!(writes(&mut ctx), w, "an all-refused modify wrote");
    assert_eq!(nonce(&mut ctx, ALICE), base);
    assert!(m.logs.is_empty());
}

// ── §7.2 B tests 5 and 6: released margin and order slots ───────────────────────────────────────

/// An account whose available balance covers only its current ladder re-quotes all of it in one
/// modify — in the same market and in another one — while placing the new ladder first (a
/// `batchPlaceOrders` before the `batchCancelOrders`) is refused for margin.
#[test]
fn the_released_margin_funds_the_new_ladder() {
    let ladder = |c: &mut TestCtx| -> Vec<[u8; 32]> {
        let ids = (1..=3).map(|k| place(c, ALICE, 0, PRICE - k * TICK, QTY, 0, 0)).collect();
        set_available(c, ALICE, 0);
        ids
    };
    for market in [MARKET_ID, MARKET_2] {
        let new: Vec<PlaceItem> =
            (4..=6).map(|k| item(market, 0, PRICE - k * TICK, QTY, 0, 0)).collect();

        let mut ctx = world();
        let old = ladder(&mut ctx);
        let m = modify(&mut ctx, ALICE, STOP, &old, &new).unwrap();
        assert!(m.cancels.iter().chain(&m.places).all(|s| s.tag == PerpBatchTag::Accepted as u8));

        let mut ctx = world();
        let old = ladder(&mut ctx);
        let out = run_perp_dex_call(
            &batchPlaceOrdersCall { orders: new.clone() }.abi_encode(),
            GAS,
            ALICE,
            U256::ZERO,
            false,
            &mut ctx,
        )
        .unwrap();
        let statuses =
            decode_statuses(&batchPlaceOrdersCall::abi_decode_returns(&out.bytes).unwrap());
        assert!(
            statuses.iter().all(|s| s.reason == PerpBatchReason::InsufficientMargin as u8),
            "market {market}: placing first is refused for margin: {statuses:?}"
        );
        let out = run_perp_dex_call(
            &batchCancelOrdersCall { orderIds: ids_of(&old) }.abi_encode(),
            GAS,
            ALICE,
            U256::ZERO,
            false,
            &mut ctx,
        )
        .unwrap();
        assert!(!out.reverted);
    }
}

/// At the per-market open-order cap (200) a plain placement is refused, but a modify of 10 for 10
/// fits: its cancels free the slots first. The reduce-only cap (10 resting per market) likewise.
#[test]
fn the_freed_order_slots_admit_the_new_orders() {
    use crate::trading::algo::MAX_OPEN_ORDERS_PER_MARKET;
    use crate::trading::reduce_only::{MAX_REDUCE_ONLY_ORDERS_PER_MARKET, REDUCE_ONLY_CAP_REJECT};

    let mut ctx = world();
    fund(&mut ctx, ALICE, 1_000_000_000);
    let held: Vec<[u8; 32]> = (0..MAX_OPEN_ORDERS_PER_MARKET)
        .map(|_| place(&mut ctx, ALICE, 0, PRICE / 2, QTY, 0, 0))
        .collect();
    let input = placeOrderCall {
        marketId: MARKET_ID,
        side: 0,
        price: PRICE / 2,
        quantity: QTY,
        orderType: 0,
        tif: 0,
        clientOrderId: FixedBytes::default(),
        flags: 0,
    };
    let err = run_place_order(&input.abi_encode(), ALICE, &mut ctx).unwrap_err();
    assert_eq!(err.to_string(), "placeOrder: max open orders reached");
    let new: Vec<PlaceItem> = (1..=10).map(|k| gtc(0, PRICE / 2 - k * TICK)).collect();
    let m = modify(&mut ctx, ALICE, STOP, &held[..10], &new).unwrap();
    assert!(m.places.iter().all(|s| s.tag == PerpBatchTag::Accepted as u8), "{:?}", m.places);

    // The reduce-only cap: ALICE long 20, 10 reduce-only sells resting.
    let mut ctx = world();
    fund(&mut ctx, ALICE, 100_000_000);
    fund(&mut ctx, BOB, 100_000_000);
    place(&mut ctx, BOB, 1, PRICE, 20 * QTY, 0, 0);
    place(&mut ctx, ALICE, 0, PRICE, 20 * QTY, 0, 1);
    assert_eq!(pos(&mut ctx, ALICE).amount, (20 * QTY) as i64);
    let ro: Vec<[u8; 32]> = (1..=MAX_REDUCE_ONLY_ORDERS_PER_MARKET as u64)
        .map(|k| {
            let input = placeOrderCall {
                marketId: MARKET_ID,
                side: 1,
                price: PRICE + k * TICK,
                quantity: QTY,
                orderType: 0,
                tif: 0,
                clientOrderId: FixedBytes::default(),
                flags: RO,
            };
            run_place_order(&input.abi_encode(), ALICE, &mut ctx).unwrap()[..32].try_into().unwrap()
        })
        .collect();
    let one_more = item(MARKET_ID, 1, PRICE + 20 * TICK, QTY, 0, RO);
    let m = modify(&mut ctx, ALICE, ALLOW, &[], std::slice::from_ref(&one_more)).unwrap();
    let capped = vec![rejected([0; 32], PerpBatchReason::Other)];
    assert_eq!(m.places, capped, "{REDUCE_ONLY_CAP_REJECT}");
    let m = modify(&mut ctx, ALICE, STOP, &ro[..2], &[one_more.clone(), one_more]).unwrap();
    assert!(m.places.iter().all(|s| s.tag == PerpBatchTag::Accepted as u8), "{:?}", m.places);
}

// ── §7.2 B test 7: self-trade prevention and PostOnly ───────────────────────────────────────────

/// A new order crossing the caller's REMAINING order cancels it (reason 9, EXPIRE_MAKER); one
/// crossing only a just-cancelled order meets nothing. A PostOnly that would cross is a tag-0
/// record (27) and the cancels stand, in both modes.
#[test]
fn stp_and_post_only_inside_a_modify() {
    let mut ctx = world();
    let stays = place(&mut ctx, ALICE, 1, PRICE + TICK, QTY, 0, 0);
    let goes = place(&mut ctx, ALICE, 1, PRICE + 2 * TICK, QTY, 0, 0);
    let m = modify(&mut ctx, ALICE, ALLOW, &[goes], &[gtc(0, PRICE + TICK)]).unwrap();
    assert_eq!(m.cancels, vec![accepted(goes)]);
    let want = vec![(goes, 0), (stays, 9)];
    assert_eq!(cancel_reasons(&m.logs), want, "STP cancels the remaining ask");

    let mut ctx = world();
    let goes = place(&mut ctx, ALICE, 1, PRICE + TICK, QTY, 0, 0);
    let m = modify(&mut ctx, ALICE, STOP, &[goes], &[gtc(0, PRICE + TICK)]).unwrap();
    assert_eq!(cancel_reasons(&m.logs), vec![(goes, 0)], "the cancelled ask is not met");
    assert_eq!(m.places[0].tag, PerpBatchTag::Accepted as u8, "the bid rests");

    for mode in [STOP, ALLOW] {
        let mut ctx = world();
        place(&mut ctx, BOB, 1, PRICE + TICK, QTY, 0, 0);
        let goes = place(&mut ctx, ALICE, 0, PRICE - TICK, QTY, 0, 0);
        let post_only = item(MARKET_ID, 0, PRICE + TICK, QTY, 3, 0);
        let m = modify(&mut ctx, ALICE, mode, &[goes], &[post_only]).unwrap();
        assert_eq!(m.cancels, vec![accepted(goes)], "mode {mode}: the cancel stands");
        assert_eq!(m.places, vec![rejected([0; 32], PerpBatchReason::PostOnlyWouldMatch)]);
        assert!(!rests(&mut ctx, goes));
    }
}

// ── §7.2 B test 8: the maker-touch budget ────────────────────────────────────────────────────────

/// The new orders share the batch's 256-order maker-touch budget: four IOCs that each touch 64
/// resting asks use it up, and a fifth GTC that crosses is refused with the BATCH's text (reason
/// 255) — its own 64 would have let it fill.
#[test]
fn the_new_orders_share_the_batch_touch_budget() {
    let mut ctx = world();
    for u in [ALICE, BOB, CAROL] {
        fund(&mut ctx, u, 1_000_000_000);
    }
    for _ in 0..150 {
        place(&mut ctx, BOB, 1, PRICE, QTY, 0, 0);
        place(&mut ctx, CAROL, 1, PRICE, QTY, 0, 0);
    }
    let mut items: Vec<PlaceItem> =
        (0..4).map(|_| item(MARKET_ID, 0, PRICE, 64 * QTY, 1, 0)).collect();
    items.push(gtc(0, PRICE));
    let m = modify(&mut ctx, ALICE, ALLOW, &[], &items).unwrap();
    for s in &m.places[..4] {
        assert_eq!(s.tag, PerpBatchTag::Filled as u8, "each IOC fills its 64");
    }
    assert_eq!(m.places[4], rejected([0; 32], PerpBatchReason::Other));
    assert_eq!(pos(&mut ctx, ALICE).amount, (256 * QTY) as i64);
}

// ── §7.2 B tests 9 and 10: gas, calldata, empty lists ───────────────────────────────────────────

/// Only the floor is billed for a call the calldata alone proves cannot run — over a cap, an
/// untrustworthy length word, a non-canonical second offset — and each reverts write-clean. Through
/// `asSubAccount` the charge is the inner one plus 5_000, and the modify acts for the sub.
#[test]
fn the_gas_is_the_batch_rule_over_both_lists() {
    let mut ctx = world();
    let a = place(&mut ctx, ALICE, 0, PRICE - TICK, QTY, 0, 0);

    let too_many_cancels: Vec<[u8; 32]> =
        (0..257u32).map(|i| keccak256(i.to_be_bytes()).0).collect();
    let too_many_orders: Vec<PlaceItem> = (0..65).map(|_| gtc(0, PRICE - TICK)).collect();
    let good = modify_input(ALLOW, &[a], &[gtc(0, PRICE - 2 * TICK)]);
    // The second array's offset is head word 2 (bytes 4 + 64 .. 4 + 96): canonically 0xa0 here.
    let mut skewed = good.clone();
    assert_eq!(skewed[4 + 95], 0xa0);
    skewed[4 + 95] = 0xc0;
    skewed.extend_from_slice(&[0u8; 32]);
    let truncated = good[..4 + 0x60 + 0x20 + 32].to_vec();
    for (input, want) in [
        (modify_input(ALLOW, &too_many_cancels, &[]), "modifyOrders: too many cancels (max 256)"),
        (modify_input(ALLOW, &[], &too_many_orders), "modifyOrders: too many orders (max 64)"),
        (modify_input(ALLOW, &[], &[]), "modifyOrders: empty batch"),
        (modify_input(9, &[a], &[]), "modifyOrders: invalid mode"),
        (skewed, "batch: non-canonical array offset"),
        (truncated, "batch: truncated calldata (array length)"),
    ] {
        let w = writes(&mut ctx);
        let (reason, gas) = send(&mut ctx, ALICE, &input).unwrap_err();
        assert_eq!(reason, want);
        if want != "modifyOrders: invalid mode" {
            assert_eq!(gas, BASE_BATCH_GAS, "{want}: the floor only");
        }
        assert_eq!(writes(&mut ctx), w, "{want}: wrote");
    }
    assert!(rests(&mut ctx, a));

    // Through asSubAccount: the sub's own orders and nonce, inner charge + 5_000.
    let sub = {
        let out = run_perp_dex_call(
            &createSubAccountCall { name: "mm".into() }.abi_encode(),
            GAS,
            ALICE,
            U256::ZERO,
            false,
            &mut ctx,
        )
        .unwrap();
        createSubAccountCall::abi_decode_returns(&out.bytes).unwrap()
    };
    fund(&mut ctx, sub, WALLET);
    let sub_bid = place(&mut ctx, sub, 0, PRICE - 3 * TICK, QTY, 0, 0);
    let sub_nonce = nonce(&mut ctx, sub);
    let inner = modify_input(STOP, &[sub_bid], &[gtc(0, PRICE - 4 * TICK)]);
    let wrapped = asSubAccountCall { subAccount: sub, data: inner.into() }.abi_encode();
    let m = send(&mut ctx, ALICE, &wrapped).unwrap();
    assert_eq!(m.gas, 5_000 + BASE_BATCH_GAS + CANCEL_ORDER_GAS + PLACE_ORDER_GAS);
    assert_eq!(m.cancels, vec![accepted(sub_bid)]);
    assert_eq!(m.places, vec![accepted(derive_order_id(sub, sub_nonce))]);
    assert!(rests(&mut ctx, a), "the master's order is untouched");
}

/// Either list may be empty: a cancel-only and a place-only modify both work.
#[test]
fn a_cancel_only_and_a_place_only_modify_both_work() {
    let mut ctx = world();
    let a = place(&mut ctx, ALICE, 0, PRICE - TICK, QTY, 0, 0);
    let m = modify(&mut ctx, ALICE, STOP, &[a], &[]).unwrap();
    assert_eq!((m.cancels, m.places.len()), (vec![accepted(a)], 0));
    assert_eq!(m.gas, BASE_BATCH_GAS + CANCEL_ORDER_GAS);
    let base = nonce(&mut ctx, ALICE);
    let m = modify(&mut ctx, ALICE, STOP, &[], &[gtc(0, PRICE - TICK)]).unwrap();
    assert_eq!((m.cancels.len(), m.places), (0, vec![accepted(derive_order_id(ALICE, base))]));
    assert_eq!(m.gas, BASE_BATCH_GAS + PLACE_ORDER_GAS);
}

// ── §7.2 B tests 11 and 13: faults revert the whole call ────────────────────────────────────────

/// Q25: under STOP_ON_FAILURE a cancel that fails after a PASSED pre-check (forced here by skipping
/// the pre-check's cancel half) reverts the whole call as an `[INVARIANT]` — the earlier cancel is
/// undone with it.
#[test]
fn a_pre_checked_cancel_that_fails_is_an_invariant_revert() {
    let _guard = lock_tripwire_counter();
    let mut ctx = world();
    let a = place(&mut ctx, ALICE, 0, PRICE - TICK, QTY, 0, 0);
    let (reason, _) = {
        let _allow = crate::call::allow_backstop();
        let _skip = crate::trading::modify::test_hooks::skip_cancel_precheck_guard();
        modify(&mut ctx, ALICE, STOP, &[a, [0x11; 32]], &[gtc(0, PRICE - 2 * TICK)]).unwrap_err()
    };
    assert_eq!(reason, "[INVARIANT] modifyOrders: a pre-checked cancel failed");
    assert!(rests(&mut ctx, a), "the cancel that landed was rolled back");
    // ALLOW_FAILURE makes no such promise: the same call lands, the gone target a record.
    let m = modify(&mut ctx, ALICE, ALLOW, &[a, [0x11; 32]], &[]).unwrap();
    assert_eq!(m.cancels[1], rejected([0x11; 32], PerpBatchReason::OrderNotFound));
}

/// A fault AFTER a new order started writing (the post-flush failpoint on its fill) reverts the
/// WHOLE modify — its cancels included — with `batch item {k}`, `k` counted over the cancels then
/// the new orders.
#[test]
fn a_post_write_fault_in_a_new_order_reverts_the_cancels_too() {
    let _guard = lock_tripwire_counter();
    let mut ctx = world();
    place(&mut ctx, BOB, 1, PRICE, QTY, 0, 0);
    let a = place(&mut ctx, ALICE, 0, PRICE - TICK, QTY, 0, 0);
    let b = place(&mut ctx, ALICE, 0, PRICE - 2 * TICK, QTY, 0, 0);
    let before = snapshot_perp_state(&mut ctx, &[ALICE, BOB], &[a, b]);
    let delta_before = ctx.journal_ref().inner.clone().take_perp_delta();
    let base = nonce(&mut ctx, ALICE);
    let (reason, _) = {
        let _allow = crate::call::allow_backstop();
        let _fault = crate::trading::post_flush_fault::arm(ALICE);
        modify(&mut ctx, ALICE, ALLOW, &[a, b], &[gtc(0, PRICE)]).unwrap_err()
    };
    assert_eq!(reason, format!("batch item 2: {}", crate::trading::post_flush_fault::REASON));
    assert_eq!(snapshot_perp_state(&mut ctx, &[ALICE, BOB], &[a, b]), before);
    assert_eq!(ctx.journal_ref().inner.clone().take_perp_delta(), delta_before);
    assert_eq!(nonce(&mut ctx, ALICE), base);
}

// ── §7.2 B test 12: one mid sample, after the call ──────────────────────────────────────────────

fn basis(ctx: &mut TestCtx) -> crate::types::PriceBasisWindow {
    storage::load_price_basis_window(ctx, MARKET_ID).unwrap()
}

fn at(ctx: &mut TestCtx, t: u64) {
    ctx.block.timestamp = U256::from(t);
}

/// The caller is the only quoter. A modify that cancels its bid and its ask, then re-places both,
/// records exactly ONE sample — the final mid — and none of the one-sided intermediates; a modify
/// that leaves the book empty records nothing; two separate batches in one second (a cancel, then a
/// place) still record the first intermediate, as before.
#[test]
fn a_modify_samples_the_mid_once_from_the_final_book() {
    let mut ctx = world();
    at(&mut ctx, 100);
    // v46 C: the fixture's mark, re-stamped fresh at the new clock (it was set at the genesis
    // block).
    let mark = storage::load_mark_price(&mut ctx, MARKET_ID).unwrap();
    storage::save_mark_price(&mut ctx, MARKET_ID, mark).unwrap();
    let bid = place(&mut ctx, ALICE, 0, PRICE - TICK, QTY, 0, 0);
    let ask = place(&mut ctx, ALICE, 1, PRICE + TICK, QTY, 0, 0);
    let w0 = basis(&mut ctx);
    assert_eq!(w0.last_sample_ts, 100);

    at(&mut ctx, 101);
    let m = modify(
        &mut ctx,
        ALICE,
        STOP,
        &[bid, ask],
        &[gtc(0, PRICE - 2 * TICK), gtc(1, PRICE + 4 * TICK)],
    )
    .unwrap();
    let w1 = basis(&mut ctx);
    assert_eq!(w1.count, w0.count + 1, "exactly one sample");
    assert_eq!(w1.last_sample_ts, 101);
    assert_eq!(w1.last_mid_price, PRICE + TICK, "the FINAL mid ((P−2) + (P+4)) / 2");
    let (bid2, ask2) = (m.places[0].order_id, m.places[1].order_id);

    at(&mut ctx, 102);
    modify(&mut ctx, ALICE, STOP, &[bid2, ask2], &[]).unwrap();
    assert_eq!(basis(&mut ctx), w1, "a (0, 0) final book records nothing");

    // Unchanged behaviour outside a modify: a batch cancel samples the one-sided book it leaves.
    at(&mut ctx, 103);
    let bid3 = place(&mut ctx, ALICE, 0, PRICE - TICK, QTY, 0, 0);
    let _ask3 = place(&mut ctx, ALICE, 1, PRICE + 3 * TICK, QTY, 0, 0);
    at(&mut ctx, 104);
    let out = run_perp_dex_call(
        &batchCancelOrdersCall { orderIds: ids_of(&[bid3]) }.abi_encode(),
        GAS,
        ALICE,
        U256::ZERO,
        false,
        &mut ctx,
    )
    .unwrap();
    assert!(!out.reverted);
    let w = basis(&mut ctx);
    assert_eq!((w.last_sample_ts, w.last_mid_price), (104, PRICE + 3 * TICK), "the ask alone");
    // A batch place restoring the bid in the SAME second records nothing more: the second's
    // sample is its first best-quote change, the one-sided intermediate (B test 12).
    let out = run_perp_dex_call(
        &batchPlaceOrdersCall { orders: vec![gtc(0, PRICE - TICK)] }.abi_encode(),
        GAS,
        ALICE,
        U256::ZERO,
        false,
        &mut ctx,
    )
    .unwrap();
    assert!(!out.reverted);
    assert_eq!(basis(&mut ctx), w, "the first intermediate stands for second 104");
}
