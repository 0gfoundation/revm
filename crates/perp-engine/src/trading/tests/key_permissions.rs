//! v46 D — API key permissions (`docs/perpdex-v46-spec.md` §2.5, §3.4, §5.7, §6.6, §7.2 D):
//! `registerApiKeyWithPermissions` registers a key with a TRANSFER grant bit and a market
//! whitelist; the whitelist binds every signed selector that touches a market, cancels included,
//! and the bit gates the two signed transfers — every refusal after the signature burn. The old
//! `registerApiKey` keeps its shape, gains the past-expiry refusal and stores the legacy scope.

use super::batch_cancel::{decode_statuses, revert_reason};
use super::*;
use crate::account::signing::{put, write_signed_header};
use crate::batch::{PerpBatchReason, PerpBatchTag};
use crate::interface::IPerpDex::{
    addPositionMarginCall, addPositionMarginSignedCall, asSubAccountCall,
    batchCancelOrdersSignedCall, batchPlaceOrdersSignedCall, cancelAlgoOrderSignedCall,
    cancelAllOrdersSignedCall, cancelOrderSignedCall, createSubAccountCall, drainDeferredWorkCall,
    getApiKeyPermissionsCall, getApiKeysCall, modifyOrderSignedCall, modifyOrdersSignedCall,
    placeAlgoOrderCall,
    placeAlgoOrderSignedCall, placeOrderSignedCall, placeOrderWithTpslSignedCall,
    registerApiKeyCall,
    registerApiKeyWithPermissionsCall, removePositionMarginSignedCall, revokeApiKeySignedCall,
    setLeverageSignedCall, setMarginTypeSignedCall, transferFromPerpSignedCall,
    transferToPerpSignedCall, AlgoOrderTriggered, ApiKeyPermissionsSet, ApiKeyRegistered,
    PlaceItem,
};
use crate::types::{AlgoOrderType, ApiKey, Order, OrderType, Side, TimeInForce};
use ed25519_dalek::{Signer, SigningKey};
use primitives::{keccak256, Bytes, Log};

/// The block clock, and every signature's timestamp.
const T: u64 = 1_000;
const GAS: u64 = 30_000_000;
/// The whitelisted market and the one outside the scoped key's whitelist (a copy of the default).
const MARKET_A: u64 = MARKET_ID;
const MARKET_B: u64 = 2;
/// ALICE's key slots: `registerApiKey`'s legacy key; TRANSFER + `[MARKET_A]`; TRANSFER + every
/// market; no TRANSFER + every market.
const LEGACY: u8 = 0;
const SCOPED: u8 = 1;
const OPEN: u8 = 2;
const NO_TRANSFER: u8 = 3;
const RO: u8 = 1;

// ── the world ──────────────────────────────────────────────────────────────────────────────────

fn sk(key_id: u8) -> SigningKey {
    SigningKey::from_bytes(&[0x40 + key_id; 32])
}

fn pubkey(key_id: u8) -> FixedBytes<32> {
    FixedBytes(sk(key_id).verifying_key().to_bytes())
}

/// The shell; `Err` the revert reason.
fn call(ctx: &mut TestCtx, caller: Address, input: &[u8]) -> Result<Bytes, String> {
    let out = run_perp_dex_call(input, GAS, caller, U256::ZERO, false, ctx)
        .expect("a call must succeed or revert cleanly, not hard-fail");
    if out.reverted {
        Err(revert_reason(&out))
    } else {
        Ok(out.bytes)
    }
}

#[track_caller]
fn ok(ctx: &mut TestCtx, caller: Address, input: &[u8]) -> Bytes {
    call(ctx, caller, input).unwrap_or_else(|e| panic!("unexpected revert: {e}"))
}

fn register_scoped_input(key_id: u8, permissions: u8, markets: &[u64]) -> Vec<u8> {
    registerApiKeyWithPermissionsCall {
        keyId: key_id,
        pubkey: pubkey(key_id),
        expiry: 0,
        permissions,
        marketIds: markets.to_vec(),
    }
    .abi_encode()
}

/// Two markets at a $100 mark, ALICE and BOB funded, the clock at [`T`], and ALICE's four keys,
/// each registered through its selector.
fn world() -> TestCtx {
    let mut ctx = make_ctx();
    setup(&mut ctx);
    let mut b = storage::load_market(&mut ctx, MARKET_ID).unwrap().unwrap();
    b.market_id = MARKET_B;
    storage::save_market(&mut ctx, &b).unwrap();
    // The clock first: a mark set as a fixture is "as of this block".
    ctx.block.timestamp = U256::from(T);
    for m in [MARKET_A, MARKET_B] {
        storage::save_mark_price(&mut ctx, m, PRICE).unwrap();
    }
    let legacy = registerApiKeyCall { keyId: LEGACY, pubkey: pubkey(LEGACY), expiry: 0 };
    ok(&mut ctx, ALICE, &legacy.abi_encode());
    ok(&mut ctx, ALICE, &register_scoped_input(SCOPED, 1, &[MARKET_A]));
    ok(&mut ctx, ALICE, &register_scoped_input(OPEN, 1, &[]));
    ok(&mut ctx, ALICE, &register_scoped_input(NO_TRANSFER, 0, &[]));
    let _ = JournalTr::take_logs(ctx.journal_mut());
    ctx
}

fn writes(ctx: &mut TestCtx) -> (u64, u64) {
    let j = ctx.journal_mut();
    (JournalTr::perp_write_count(j), JournalTr::perp_sticky_write_count(j))
}

/// `user`'s GTC limit buy of `QTY` at `price` on `market`, direct; its id.
fn rest(ctx: &mut TestCtx, user: Address, market: u64, price: u64) -> [u8; 32] {
    let input = placeOrderCall {
        marketId: market,
        side: 0,
        price,
        quantity: QTY,
        orderType: 0,
        tif: 0,
        clientOrderId: FixedBytes::default(),
        flags: 0,
    }
    .abi_encode();
    ok(ctx, user, &input)[..32].try_into().unwrap()
}

fn rests(ctx: &mut TestCtx, id: [u8; 32]) -> bool {
    storage::load_order(ctx, &id).unwrap().is_some()
}

/// An UNTRIGGERED conditional order of `owner` on `market` under `id` (its record only).
fn conditional(ctx: &mut TestCtx, id: [u8; 32], owner: Address, market: u64) {
    let order = Order {
        owner: owner.0 .0,
        market_id: market,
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

/// ALICE long `QTY` on `market`, filled against BOB's ask at the mark.
fn open_long(ctx: &mut TestCtx, market: u64) {
    let ask = placeOrderCall {
        marketId: market,
        side: 1,
        price: PRICE,
        quantity: QTY,
        orderType: 0,
        tif: 0,
        clientOrderId: FixedBytes::default(),
        flags: 0,
    };
    ok(ctx, BOB, &ask.abi_encode());
    let bid = placeOrderCall { side: 0, ..ask };
    ok(ctx, ALICE, &bid.abi_encode());
    assert_eq!(storage::load_position(ctx, ALICE, market).unwrap().amount, QTY as i64);
}

// ── signed calls ───────────────────────────────────────────────────────────────────────────────

/// One signed call: its calldata and the hash its seen marker is keyed on.
struct Signed {
    input: Vec<u8>,
    hash: [u8; 32],
}

fn signed(input: Vec<u8>, signature: &Bytes) -> Signed {
    Signed { input, hash: keccak256(signature.as_ref()).0 }
}

/// `prefix || chainId || fields…`, signed by slot `key_id`'s key.
fn sign(key_id: u8, prefix: &[u8], fields: &[&[u8]]) -> Bytes {
    let len = prefix.len() + 8 + fields.iter().map(|f| f.len()).sum::<usize>();
    let mut msg = vec![0u8; len];
    let mut c = write_signed_header(&mut msg, prefix, TEST_CHAIN_ID);
    for f in fields {
        c = put(&mut msg, c, f);
    }
    assert_eq!(c, msg.len());
    sk(key_id).sign(&msg).to_bytes().to_vec().into()
}

/// What a row's call needs: the key slot that signs, the market it is about, and `recv` — the
/// recvWindow, varied to sign a second identical request inside one second (spec §6.1).
#[derive(Clone, Copy)]
struct Args {
    key: u8,
    market: u64,
    recv: u64,
}

fn place_order(_: &mut TestCtx, a: Args) -> Signed {
    let price = PRICE - 2 * TICK;
    let signature = sign(
        a.key,
        b"perpdex_v1_order",
        &[
            ALICE.as_slice(),
            &a.market.to_be_bytes(),
            &[0],
            &price.to_be_bytes(),
            &QTY.to_be_bytes(),
            &[0, 0],
            &[0u8; 16],
            &T.to_be_bytes(),
            &a.recv.to_be_bytes(),
            &[a.key, 0],
        ],
    );
    let input = placeOrderSignedCall {
        account: ALICE,
        marketId: a.market,
        side: 0,
        price,
        quantity: QTY,
        orderType: 0,
        tif: 0,
        clientOrderId: FixedBytes::default(),
        timestamp: T,
        recvWindow: a.recv,
        keyId: a.key,
        flags: 0,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

/// v47: [`place_order`] with a take-profit and a stop-loss.
fn place_order_with_tpsl(_: &mut TestCtx, a: Args) -> Signed {
    let price = PRICE - TICK;
    let (tp, sl) = (PRICE + 10 * TICK, PRICE - 10 * TICK);
    let signature = sign(
        a.key,
        b"perpdex_v1_tpsl_order",
        &[
            ALICE.as_slice(),
            &a.market.to_be_bytes(),
            &[0],
            &price.to_be_bytes(),
            &QTY.to_be_bytes(),
            &[0, 0],
            &[0u8; 16],
            &tp.to_be_bytes(),
            &sl.to_be_bytes(),
            &T.to_be_bytes(),
            &a.recv.to_be_bytes(),
            &[a.key, 0],
        ],
    );
    let input = placeOrderWithTpslSignedCall {
        account: ALICE,
        marketId: a.market,
        side: 0,
        price,
        quantity: QTY,
        orderType: 0,
        tif: 0,
        clientOrderId: FixedBytes::default(),
        tpTriggerPrice: tp,
        slTriggerPrice: sl,
        timestamp: T,
        recvWindow: a.recv,
        keyId: a.key,
        flags: 0,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

fn cancel_order_of(a: Args, id: [u8; 32]) -> Signed {
    let signature = sign(
        a.key,
        b"perpdex_v1_cancel",
        &[
            ALICE.as_slice(),
            &id,
            &a.market.to_be_bytes(),
            &T.to_be_bytes(),
            &a.recv.to_be_bytes(),
            &[a.key],
        ],
    );
    let input = cancelOrderSignedCall {
        account: ALICE,
        orderId: id.into(),
        marketId: a.market,
        timestamp: T,
        recvWindow: a.recv,
        keyId: a.key,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

/// Cancels ALICE's bid, rested on the row's market first.
fn cancel_order(ctx: &mut TestCtx, a: Args) -> Signed {
    let id = rest(ctx, ALICE, a.market, PRICE - 5 * TICK);
    cancel_order_of(a, id)
}

fn place_item(market: u64, price: u64) -> PlaceItem {
    PlaceItem {
        marketId: market,
        side: 0,
        price,
        quantity: QTY,
        orderType: 0,
        tif: 0,
        clientOrderId: FixedBytes::default(),
        flags: 0,
    }
}

fn batch_place_of(a: Args, orders: Vec<PlaceItem>) -> Signed {
    let msg = batch_place_message(TEST_CHAIN_ID, ALICE, a.key, T, a.recv, &orders);
    let signature: Bytes = sk(a.key).sign(&msg).to_bytes().to_vec().into();
    let input = batchPlaceOrdersSignedCall {
        account: ALICE,
        keyId: a.key,
        timestamp: T,
        recvWindow: a.recv,
        orders,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

fn batch_place(_: &mut TestCtx, a: Args) -> Signed {
    batch_place_of(a, vec![place_item(a.market, PRICE - 3 * TICK)])
}

fn batch_cancel_of(a: Args, ids: &[[u8; 32]]) -> Signed {
    let ids: Vec<FixedBytes<32>> = ids.iter().map(|i| FixedBytes(*i)).collect();
    let msg = batch_cancel_message(TEST_CHAIN_ID, ALICE, a.key, T, a.recv, &ids);
    let signature: Bytes = sk(a.key).sign(&msg).to_bytes().to_vec().into();
    let input = batchCancelOrdersSignedCall {
        account: ALICE,
        keyId: a.key,
        timestamp: T,
        recvWindow: a.recv,
        orderIds: ids,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

fn batch_cancel(ctx: &mut TestCtx, a: Args) -> Signed {
    let id = rest(ctx, ALICE, a.market, PRICE - 6 * TICK);
    batch_cancel_of(a, &[id])
}

/// A reduce-only stop-market sell of ALICE's long, which is opened on the row's market first.
fn place_algo(ctx: &mut TestCtx, a: Args) -> Signed {
    open_long(ctx, a.market);
    let kind = AlgoOrderType::StopMarket as u8;
    let stop = PRICE - 10 * TICK;
    let signature = sign(
        a.key,
        b"perpdex_v1_algo",
        &[
            ALICE.as_slice(),
            &[0],
            &a.market.to_be_bytes(),
            &[1, kind],
            &stop.to_be_bytes(),
            &0u64.to_be_bytes(),
            &QTY.to_be_bytes(),
            &[0, 0],
            &[0u8; 16],
            &[RO],
            &T.to_be_bytes(),
            &a.recv.to_be_bytes(),
            &[a.key],
        ],
    );
    let input = placeAlgoOrderSignedCall {
        account: ALICE,
        algoType: 0,
        marketId: a.market,
        side: 1,
        orderType: kind,
        triggerPrice: stop,
        price: 0,
        quantity: QTY,
        tif: 0,
        workingType: 0,
        clientAlgoId: FixedBytes::default(),
        flags: RO,
        timestamp: T,
        recvWindow: a.recv,
        keyId: a.key,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

fn cancel_algo_of(a: Args, id: [u8; 32]) -> Signed {
    let signature = sign(
        a.key,
        b"perpdex_v1_algocancel",
        &[
            ALICE.as_slice(),
            &id,
            &a.market.to_be_bytes(),
            &T.to_be_bytes(),
            &a.recv.to_be_bytes(),
            &[a.key],
        ],
    );
    let input = cancelAlgoOrderSignedCall {
        account: ALICE,
        algoId: id.into(),
        marketId: a.market,
        timestamp: T,
        recvWindow: a.recv,
        keyId: a.key,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

/// ALICE's long on `market` and her reduce-only stop below it, placed directly; the stop's id.
fn long_with_stop(ctx: &mut TestCtx, market: u64) -> [u8; 32] {
    open_long(ctx, market);
    let input = placeAlgoOrderCall {
        algoType: 0,
        marketId: market,
        side: 1,
        orderType: AlgoOrderType::StopMarket as u8,
        triggerPrice: PRICE - 10 * TICK,
        price: 0,
        quantity: QTY,
        tif: 0,
        workingType: 0,
        clientAlgoId: FixedBytes::default(),
        flags: RO,
    }
    .abi_encode();
    ok(ctx, ALICE, &input)[..32].try_into().unwrap()
}

/// Cancels ALICE's stop on the row's market.
fn cancel_algo(ctx: &mut TestCtx, a: Args) -> Signed {
    let id = long_with_stop(ctx, a.market);
    cancel_algo_of(a, id)
}

fn set_leverage(_: &mut TestCtx, a: Args) -> Signed {
    let leverage = 2u64;
    let signature = sign(
        a.key,
        b"perpdex_v1_leverage",
        &[
            ALICE.as_slice(),
            &a.market.to_be_bytes(),
            &leverage.to_be_bytes(),
            &T.to_be_bytes(),
            &a.recv.to_be_bytes(),
            &[a.key],
        ],
    );
    let input = setLeverageSignedCall {
        account: ALICE,
        marketId: a.market,
        leverage,
        timestamp: T,
        recvWindow: a.recv,
        keyId: a.key,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

/// Switches ALICE's (flat, order-free) position on the row's market to CROSSED.
fn set_margin_type(_: &mut TestCtx, a: Args) -> Signed {
    let signature = sign(
        a.key,
        b"perpdex_v1_margintype",
        &[
            ALICE.as_slice(),
            &a.market.to_be_bytes(),
            &[0],
            &T.to_be_bytes(),
            &a.recv.to_be_bytes(),
            &[a.key],
        ],
    );
    let input = setMarginTypeSignedCall {
        account: ALICE,
        marketId: a.market,
        marginType: 0,
        timestamp: T,
        recvWindow: a.recv,
        keyId: a.key,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

fn transfer(a: Args, to_perp: bool) -> Signed {
    let amount = 1_000u64;
    let prefix: &[u8] = if to_perp { b"perpdex_v1_xfer_to" } else { b"perpdex_v1_xfer_from" };
    let signature = sign(
        a.key,
        prefix,
        &[
            ALICE.as_slice(),
            &amount.to_be_bytes(),
            &T.to_be_bytes(),
            &a.recv.to_be_bytes(),
            &[a.key],
        ],
    );
    let input = if to_perp {
        transferToPerpSignedCall {
            account: ALICE,
            amount,
            timestamp: T,
            recvWindow: a.recv,
            keyId: a.key,
            signature: signature.clone(),
        }
        .abi_encode()
    } else {
        transferFromPerpSignedCall {
            account: ALICE,
            amount,
            timestamp: T,
            recvWindow: a.recv,
            keyId: a.key,
            signature: signature.clone(),
        }
        .abi_encode()
    };
    signed(input, &signature)
}

/// Moves 1_000 from ALICE's spot balance to her perp wallet: she holds no spot, so the row first
/// credits it directly.
fn transfer_to_perp(ctx: &mut TestCtx, a: Args) -> Signed {
    let mut acc = storage::load_account(ctx, ALICE).unwrap();
    acc.usdc_balance = "1000000".into();
    storage::save_account(ctx, ALICE, acc, AccountUpdateReason::Adjustment).unwrap();
    transfer(a, true)
}

fn transfer_from_perp(_: &mut TestCtx, a: Args) -> Signed {
    transfer(a, false)
}

fn cancel_all(ctx: &mut TestCtx, a: Args) -> Signed {
    rest(ctx, ALICE, a.market, PRICE - 7 * TICK);
    let signature = sign(
        a.key,
        b"perpdex_v1_mass_cancel",
        &[
            ALICE.as_slice(),
            &a.market.to_be_bytes(),
            &T.to_be_bytes(),
            &a.recv.to_be_bytes(),
            &[a.key],
        ],
    );
    let input = cancelAllOrdersSignedCall {
        account: ALICE,
        marketId: a.market,
        timestamp: T,
        recvWindow: a.recv,
        keyId: a.key,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

fn position_margin(a: Args, add: bool) -> Signed {
    let amount = 100_000u64;
    let prefix: &[u8] = if add { b"perpdex_v1_margin_add" } else { b"perpdex_v1_margin_remove" };
    let signature = sign(
        a.key,
        prefix,
        &[
            ALICE.as_slice(),
            &a.market.to_be_bytes(),
            &amount.to_be_bytes(),
            &T.to_be_bytes(),
            &a.recv.to_be_bytes(),
            &[a.key],
        ],
    );
    let input = if add {
        addPositionMarginSignedCall {
            account: ALICE,
            marketId: a.market,
            amount,
            timestamp: T,
            recvWindow: a.recv,
            keyId: a.key,
            signature: signature.clone(),
        }
        .abi_encode()
    } else {
        removePositionMarginSignedCall {
            account: ALICE,
            marketId: a.market,
            amount,
            timestamp: T,
            recvWindow: a.recv,
            keyId: a.key,
            signature: signature.clone(),
        }
        .abi_encode()
    };
    signed(input, &signature)
}

/// Adds margin to ALICE's long, opened on the row's market first.
fn add_margin(ctx: &mut TestCtx, a: Args) -> Signed {
    open_long(ctx, a.market);
    position_margin(a, true)
}

/// Removes margin from ALICE's long, opened on the row's market and topped up first.
fn remove_margin(ctx: &mut TestCtx, a: Args) -> Signed {
    open_long(ctx, a.market);
    let add = addPositionMarginCall { marketId: a.market, amount: 500_000 };
    ok(ctx, ALICE, &add.abi_encode());
    position_margin(a, false)
}

fn revoke(_: &mut TestCtx, a: Args) -> Signed {
    let signature = sign(
        a.key,
        b"perpdex_v1_key_revoke",
        &[ALICE.as_slice(), &T.to_be_bytes(), &a.recv.to_be_bytes(), &[a.key]],
    );
    let input = revokeApiKeySignedCall {
        account: ALICE,
        timestamp: T,
        recvWindow: a.recv,
        keyId: a.key,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

fn modify_of(a: Args, mode: u8, ids: &[[u8; 32]], orders: Vec<PlaceItem>) -> Signed {
    let ids: Vec<FixedBytes<32>> = ids.iter().map(|i| FixedBytes(*i)).collect();
    let msg = crate::trading::modify_message(
        TEST_CHAIN_ID,
        ALICE,
        a.key,
        T,
        a.recv,
        mode,
        &ids,
        &orders,
    );
    let signature: Bytes = sk(a.key).sign(&msg).to_bytes().to_vec().into();
    let input = modifyOrdersSignedCall {
        account: ALICE,
        keyId: a.key,
        timestamp: T,
        recvWindow: a.recv,
        mode,
        cancelOrderIds: ids,
        newOrders: orders,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

/// ALLOW_FAILURE: cancels ALICE's bid rested on the row's market, places a new one there.
fn modify(ctx: &mut TestCtx, a: Args) -> Signed {
    let id = rest(ctx, ALICE, a.market, PRICE - 8 * TICK);
    let mode = crate::interface::MODIFY_MODE_ALLOW_FAILURE;
    modify_of(a, mode, &[id], vec![place_item(a.market, PRICE - 9 * TICK)])
}

/// v47: moves ALICE's bid, rested on the row's market first.
fn modify_one(ctx: &mut TestCtx, a: Args) -> Signed {
    let id = rest(ctx, ALICE, a.market, PRICE - 6 * TICK);
    let price = PRICE - 7 * TICK;
    let signature = sign(
        a.key,
        b"perpdex_v1_single_modify",
        &[
            ALICE.as_slice(),
            &id,
            &price.to_be_bytes(),
            &QTY.to_be_bytes(),
            &[0],
            &[0; 16],
            &T.to_be_bytes(),
            &a.recv.to_be_bytes(),
            &[a.key],
        ],
    );
    let input = modifyOrderSignedCall {
        account: ALICE,
        orderId: id.into(),
        price,
        totalQuantity: QTY,
        tpslMode: 0,
        tpTriggerPrice: 0,
        slTriggerPrice: 0,
        timestamp: T,
        recvWindow: a.recv,
        keyId: a.key,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

// ── §7.2 D test 4: the table over every signed selector ─────────────────────────────────────────

/// What a scoped key's call on a market outside its whitelist must do.
#[derive(Clone, Copy, Debug)]
enum Scope {
    /// Revert with `<this prefix>: api key not permitted for this market`, the signature spent.
    Refused(&'static str),
    /// Succeed with these `(tag, reason)` records (cancels, then places), the signature spent.
    Records(&'static [(u8, u8)]),
    /// Not market-scoped: the same outcome as the legacy key's.
    Unscoped,
}

struct Row {
    name: &'static str,
    build: fn(&mut TestCtx, Args) -> Signed,
    scope: Scope,
}

const REJ: u8 = PerpBatchTag::Rejected as u8;
const R5: u8 = PerpBatchReason::KeyMarketNotPermitted as u8;
const R39: u8 = PerpBatchReason::PlaceKeyMarketNotPermitted as u8;

fn rows() -> Vec<Row> {
    use Scope::*;
    type Build = fn(&mut TestCtx, Args) -> Signed;
    let row = |name, build: Build, scope| Row { name, build, scope };
    vec![
        // The order paths share the `placeOrder:` / `cancelOrder:` texts.
        row("placeOrderSigned", place_order, Refused("placeOrder")),
        row("placeOrderWithTpslSigned", place_order_with_tpsl, Refused("placeOrder")),
        row("cancelOrderSigned", cancel_order, Refused("cancelOrder")),
        row("batchPlaceOrdersSigned", batch_place, Records(&[(REJ, R39)])),
        row("batchCancelOrdersSigned", batch_cancel, Records(&[(REJ, R5)])),
        row("modifyOrdersSigned", modify, Records(&[(REJ, R5), (REJ, R39)])),
        row("modifyOrderSigned", modify_one, Refused("modifyOrder")),
        row("placeAlgoOrderSigned", place_algo, Refused("placeAlgoOrderSigned")),
        row("cancelAlgoOrderSigned", cancel_algo, Refused("cancelAlgoOrderSigned")),
        row("cancelAllOrdersSigned", cancel_all, Refused("cancelAllOrdersSigned")),
        row("setLeverageSigned", set_leverage, Refused("setLeverageSigned")),
        row("setMarginTypeSigned", set_margin_type, Refused("setMarginTypeSigned")),
        row("addPositionMarginSigned", add_margin, Refused("addPositionMarginSigned")),
        row("removePositionMarginSigned", remove_margin, Refused("removePositionMarginSigned")),
        // The TRANSFER bit, not the whitelist (test 6); every key here holds the bit.
        row("transferToPerpSigned", transfer_to_perp, Unscoped),
        row("transferFromPerpSigned", transfer_from_perp, Unscoped),
        // Never restricted (spec Q56).
        row("revokeApiKeySigned", revoke, Unscoped),
    ]
}

/// A call's outcome, comparable across keys: the revert text, or success with the records'
/// `(tag, reason)` (cancels, then places) — never ids, which differ with the signature.
#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Reverted(String),
    Ok(Vec<(u8, u8)>),
}

fn records(name: &str, ret: &[u8]) -> Vec<(u8, u8)> {
    let blobs: Vec<Bytes> = match name {
        "batchPlaceOrdersSigned" => {
            vec![batchPlaceOrdersSignedCall::abi_decode_returns(ret).unwrap()]
        }
        "batchCancelOrdersSigned" => {
            vec![batchCancelOrdersSignedCall::abi_decode_returns(ret).unwrap()]
        }
        "modifyOrdersSigned" => {
            let r = modifyOrdersSignedCall::abi_decode_returns(ret).unwrap();
            vec![r.cancelStatuses, r.placeStatuses]
        }
        _ => return vec![],
    };
    blobs.iter().flat_map(|b| decode_statuses(b)).map(|s| (s.tag, s.reason)).collect()
}

/// A fresh world, the row's arrangement and call for `(key, market)`, sent by a relayer.
fn run(row: &Row, key: u8, market: u64) -> (TestCtx, Signed, Outcome) {
    let mut ctx = world();
    let s = (row.build)(&mut ctx, Args { key, market, recv: 60 });
    let out = match call(&mut ctx, CAROL, &s.input) {
        Ok(ret) => Outcome::Ok(records(row.name, &ret)),
        Err(e) => Outcome::Reverted(e),
    };
    (ctx, s, out)
}

/// **§7.2 D test 4.** The table is exactly `call::SIGNED_SELECTORS`. On a WHITELISTED market a
/// scoped key's call does exactly what the legacy key's does, and so does a key with an empty
/// whitelist on any market; on a market OUTSIDE the whitelist the scoped key's call is refused
/// with its text (or its records carry reason 5 / 39) AFTER the burn — nothing else written — and
/// a resubmission is `duplicate signature`. The transfers and the self-revoke are not
/// market-scoped.
#[test]
fn every_signed_selector_is_bound_by_the_key_whitelist_after_the_burn() {
    let table = rows();
    let ours: std::collections::BTreeSet<[u8; 4]> = table
        .iter()
        .map(|r| {
            let mut ctx = world();
            (r.build)(&mut ctx, Args { key: LEGACY, market: MARKET_A, recv: 60 }).input[..4]
                .try_into()
                .unwrap()
        })
        .collect();
    let shell: std::collections::BTreeSet<[u8; 4]> =
        crate::call::SIGNED_SELECTORS.iter().copied().collect();
    assert_eq!(ours.len(), table.len(), "a selector is in the table twice");
    assert_eq!(ours, shell, "classify every signed selector's key scope here");

    for row in &table {
        let name = row.name;
        let (_, _, legacy_a) = run(row, LEGACY, MARKET_A);
        let (_, _, legacy_b) = run(row, LEGACY, MARKET_B);
        assert_eq!(legacy_a, legacy_b, "{name}: the two markets are copies");
        // The fixture is meant to let every legacy call land.
        assert!(matches!(legacy_a, Outcome::Ok(_)), "{name}: the legacy call failed: {legacy_a:?}");
        assert_eq!(run(row, SCOPED, MARKET_A).2, legacy_a, "{name}: a whitelisted market passes");
        assert_eq!(run(row, OPEN, MARKET_A).2, legacy_a, "{name}: an empty whitelist passes");
        assert_eq!(run(row, OPEN, MARKET_B).2, legacy_b, "{name}: an empty whitelist passes");

        let (mut ctx, s, got) = run(row, SCOPED, MARKET_B);
        let want = match row.scope {
            Scope::Unscoped => {
                assert_eq!(got, legacy_b, "{name}: not market-scoped");
                continue;
            }
            Scope::Refused(sel) => {
                Outcome::Reverted(format!("{sel}: api key not permitted for this market"))
            }
            Scope::Records(records) => Outcome::Ok(records.to_vec()),
        };
        assert_eq!(got, want, "{name}: outside the whitelist");
        assert!(storage::is_signature_seen(&mut ctx, &s.hash).unwrap(), "{name}: spent");
        let (w0, s0) = writes(&mut ctx);
        assert_eq!(
            call(&mut ctx, CAROL, &s.input).unwrap_err(),
            format!("{name}: duplicate signature (already submitted)"),
            "{name}: the refused signature stays spent"
        );
        assert_eq!(writes(&mut ctx), (w0, s0), "{name}: the duplicate wrote");
    }
}

/// The scoped refusal writes nothing but the burn: the targets of the cancel rows are untouched.
#[test]
fn a_scope_refusal_writes_only_the_burn() {
    for (name, build) in [
        ("cancelOrderSigned", cancel_order as fn(&mut TestCtx, Args) -> Signed),
        ("cancelAllOrdersSigned", cancel_all),
        ("placeOrderSigned", place_order),
    ] {
        let mut ctx = world();
        let s = build(&mut ctx, Args { key: SCOPED, market: MARKET_B, recv: 60 });
        let before = storage::load_buy_orders(&mut ctx, ALICE, MARKET_B).unwrap();
        let (w0, s0) = writes(&mut ctx);
        let _ = JournalTr::take_logs(ctx.journal_mut());
        assert!(call(&mut ctx, CAROL, &s.input).is_err(), "{name}");
        assert!(JournalTr::take_logs(ctx.journal_mut()).is_empty(), "{name}: logged");
        let (w1, s1) = writes(&mut ctx);
        assert!(s1 > s0, "{name}: the burn is a sticky write");
        assert_eq!(w1 - w0, s1 - s0, "{name}: a non-sticky write");
        assert_eq!(storage::load_buy_orders(&mut ctx, ALICE, MARKET_B).unwrap(), before, "{name}");
    }
}

// ── Q57: the book-cancel precedence, and cancelAlgoOrderSigned's argument ───────────────────────

/// **§7.2 D test 4, book cancels.** A target that is absent, another account's, or an untriggered
/// conditional gets the core's text (reasons 1–3) — the scope is decided only for ALICE's own live
/// book order (reason 5); the single cancel and the batch agree.
#[test]
fn a_book_cancel_target_the_core_refuses_keeps_the_core_text() {
    let mut ctx = world();
    let bobs = rest(&mut ctx, BOB, MARKET_B, PRICE - 5 * TICK);
    let cond = [0xc0; 32];
    conditional(&mut ctx, cond, ALICE, MARKET_B);
    let mine = rest(&mut ctx, ALICE, MARKET_B, PRICE - 6 * TICK);
    let a = |recv| Args { key: SCOPED, market: MARKET_B, recv };
    for (recv, id, want) in [
        (60, [0xee; 32], "cancelOrder: order not found"),
        (59, bobs, "cancelOrder: not owner"),
        (
            58,
            cond,
            "cancelOrder: order not cancellable (an untriggered conditional order — use \
             cancelAlgoOrder)",
        ),
        (57, mine, "cancelOrder: api key not permitted for this market"),
    ] {
        let s = cancel_order_of(a(recv), id);
        assert_eq!(call(&mut ctx, CAROL, &s.input).unwrap_err(), want);
        assert!(storage::is_signature_seen(&mut ctx, &s.hash).unwrap(), "{want}: spent");
    }
    let s = batch_cancel_of(a(56), &[[0xee; 32], bobs, cond, mine]);
    let ret = ok(&mut ctx, CAROL, &s.input);
    let got: Vec<u8> = records("batchCancelOrdersSigned", &ret).iter().map(|r| r.1).collect();
    assert_eq!(got, vec![1, 2, 3, 5]);
    assert!(rests(&mut ctx, bobs) && rests(&mut ctx, mine), "nothing was cancelled");
}

/// **D7.** `cancelAlgoOrderSigned` is scoped by its `marketId` ARGUMENT: a conditional on the
/// whitelisted market named with the excluded market is refused for scope (no record is read),
/// and one on the excluded market named with the whitelisted market reaches the core, which
/// refuses the mismatch.
#[test]
fn cancel_algo_is_scoped_by_its_market_argument() {
    let mut ctx = world();
    let (on_a, on_b) = (long_with_stop(&mut ctx, MARKET_A), long_with_stop(&mut ctx, MARKET_B));
    let s = cancel_algo_of(Args { key: SCOPED, market: MARKET_B, recv: 60 }, on_a);
    assert_eq!(
        call(&mut ctx, CAROL, &s.input).unwrap_err(),
        "cancelAlgoOrderSigned: api key not permitted for this market"
    );
    let s = cancel_algo_of(Args { key: SCOPED, market: MARKET_A, recv: 60 }, on_b);
    assert_eq!(call(&mut ctx, CAROL, &s.input).unwrap_err(), "cancelAlgoOrder: marketId mismatch");
    assert!(rests(&mut ctx, on_a) && rests(&mut ctx, on_b));
    let s = cancel_algo_of(Args { key: SCOPED, market: MARKET_A, recv: 59 }, on_a);
    ok(&mut ctx, CAROL, &s.input);
    assert!(!rests(&mut ctx, on_a));
}

// ── §7.2 D test 5: batches decide each item ─────────────────────────────────────────────────────

/// Per-item reasons 39 / 5 for the items outside the whitelist; the others proceed.
#[test]
fn a_signed_batch_refuses_only_the_items_outside_the_whitelist() {
    let mut ctx = world();
    let a = Args { key: SCOPED, market: MARKET_A, recv: 60 };
    let items = vec![
        place_item(MARKET_A, PRICE - 2 * TICK),
        place_item(MARKET_B, PRICE - 2 * TICK),
        place_item(MARKET_A, PRICE - 3 * TICK),
    ];
    let ret = ok(&mut ctx, CAROL, &batch_place_of(a, items).input);
    let got = records("batchPlaceOrdersSigned", &ret);
    let acc = PerpBatchTag::Accepted as u8;
    assert_eq!(got, vec![(acc, 0), (REJ, R39), (acc, 0)]);
    assert!(storage::load_buy_orders(&mut ctx, ALICE, MARKET_B).unwrap().is_empty());
    assert_eq!(storage::load_buy_orders(&mut ctx, ALICE, MARKET_A).unwrap().len(), 2);

    let (a1, b1, a2) = (
        rest(&mut ctx, ALICE, MARKET_A, PRICE - 5 * TICK),
        rest(&mut ctx, ALICE, MARKET_B, PRICE - 5 * TICK),
        rest(&mut ctx, ALICE, MARKET_A, PRICE - 6 * TICK),
    );
    let s = batch_cancel_of(Args { recv: 59, ..a }, &[a1, b1, a2]);
    let got = records("batchCancelOrdersSigned", &ok(&mut ctx, CAROL, &s.input));
    assert_eq!(got, vec![(acc, 0), (REJ, R5), (acc, 0)]);
    assert!(!rests(&mut ctx, a1) && rests(&mut ctx, b1) && !rests(&mut ctx, a2));
}

// ── §7.2 D test 6: the TRANSFER bit ─────────────────────────────────────────────────────────────

/// Both signed transfers are refused without the bit, after the burn; the margin twins do not
/// read it.
#[test]
fn the_transfer_bit_gates_exactly_the_two_signed_transfers() {
    for (name, build) in [
        ("transferToPerpSigned", transfer_to_perp as fn(&mut TestCtx, Args) -> Signed),
        ("transferFromPerpSigned", transfer_from_perp),
    ] {
        let mut ctx = world();
        let s = build(&mut ctx, Args { key: NO_TRANSFER, market: MARKET_A, recv: 60 });
        let before = storage::load_account(&mut ctx, ALICE).unwrap();
        assert_eq!(
            call(&mut ctx, CAROL, &s.input).unwrap_err(),
            format!("{name}: api key lacks the transfer permission")
        );
        assert!(storage::is_signature_seen(&mut ctx, &s.hash).unwrap(), "{name}: spent");
        assert_eq!(storage::load_account(&mut ctx, ALICE).unwrap(), before, "{name}");
        assert_eq!(
            call(&mut ctx, CAROL, &s.input).unwrap_err(),
            format!("{name}: duplicate signature (already submitted)")
        );
    }
    for build in [add_margin as fn(&mut TestCtx, Args) -> Signed, remove_margin] {
        let mut ctx = world();
        let s = build(&mut ctx, Args { key: NO_TRANSFER, market: MARKET_A, recv: 60 });
        ok(&mut ctx, CAROL, &s.input);
    }
}

// ── §7.2 D tests 7 and 8: widening and narrowing ────────────────────────────────────────────────

/// **Test 7.** A signature refused for scope stays spent when the slot is re-registered WIDER
/// inside its window: the resubmission is a duplicate, not a placement.
#[test]
fn widening_the_slot_does_not_revive_a_refused_signature() {
    let mut ctx = world();
    let s = place_order(&mut ctx, Args { key: SCOPED, market: MARKET_B, recv: 60 });
    assert_eq!(
        call(&mut ctx, CAROL, &s.input).unwrap_err(),
        "placeOrder: api key not permitted for this market"
    );
    ok(&mut ctx, ALICE, &register_scoped_input(SCOPED, 1, &[MARKET_A, MARKET_B]));
    assert_eq!(
        call(&mut ctx, CAROL, &s.input).unwrap_err(),
        "placeOrderSigned: duplicate signature (already submitted)"
    );
    assert!(storage::load_buy_orders(&mut ctx, ALICE, MARKET_B).unwrap().is_empty());
}

/// **Test 8 (D8).** A key narrowed from `[A, B]` to `[A]`: a signature already in flight for B
/// is burned and refused; the key can no longer cancel the order or the conditional it left on B;
/// that conditional still fires (a sweep never reads a key).
#[test]
fn a_narrowed_key_cannot_touch_what_it_left_in_a_dropped_market() {
    let mut ctx = world();
    ok(&mut ctx, ALICE, &register_scoped_input(SCOPED, 1, &[MARKET_A, MARKET_B]));
    let wide = |recv| Args { key: SCOPED, market: MARKET_B, recv };
    // While wide: a resting order and a stop on B, both by the key.
    let order = place_order(&mut ctx, wide(60));
    let order_id: [u8; 32] = ok(&mut ctx, CAROL, &order.input)[..32].try_into().unwrap();
    let stop = place_algo(&mut ctx, wide(59));
    let stop_id: [u8; 32] = ok(&mut ctx, CAROL, &stop.input)[..32].try_into().unwrap();
    let in_flight = place_order(&mut ctx, wide(58));

    ok(&mut ctx, ALICE, &register_scoped_input(SCOPED, 1, &[MARKET_A]));
    for s in [in_flight, cancel_order_of(wide(57), order_id)] {
        let e = call(&mut ctx, CAROL, &s.input).unwrap_err();
        assert!(e.ends_with(": api key not permitted for this market"), "{e}");
        assert!(storage::is_signature_seen(&mut ctx, &s.hash).unwrap());
    }
    let s = cancel_algo_of(wide(56), stop_id);
    assert_eq!(
        call(&mut ctx, CAROL, &s.input).unwrap_err(),
        "cancelAlgoOrderSigned: api key not permitted for this market"
    );
    assert!(rests(&mut ctx, order_id) && rests(&mut ctx, stop_id));

    // The stop still fires: the mark falls through it and the keeper drains the market.
    storage::save_mark_price(&mut ctx, MARKET_B, PRICE - 20 * TICK).unwrap();
    storage::save_deferred_work(&mut ctx, MARKET_B, true).unwrap();
    let _ = JournalTr::take_logs(ctx.journal_mut());
    ok(&mut ctx, CAROL, &drainDeferredWorkCall { marketId: MARKET_B }.abi_encode());
    let logs = JournalTr::take_logs(ctx.journal_mut());
    let fired = logs
        .iter()
        .filter(|l| l.data.topics().first() == Some(&AlgoOrderTriggered::SIGNATURE_HASH));
    assert_eq!(fired.count(), 1, "the stop on the dropped market fired");
    assert!(!rests(&mut ctx, stop_id));
}

// ── §7.2 D tests 1–3: registration ──────────────────────────────────────────────────────────────

/// Sends a registration; on a refusal, asserts it wrote and logged nothing.
fn register(ctx: &mut TestCtx, caller: Address, input: &[u8]) -> Result<Vec<Log>, String> {
    let _ = JournalTr::take_logs(ctx.journal_mut());
    let w0 = writes(ctx);
    match call(ctx, caller, input) {
        Ok(_) => Ok(JournalTr::take_logs(ctx.journal_mut())),
        Err(e) => {
            assert!(JournalTr::take_logs(ctx.journal_mut()).is_empty(), "{e}: logged");
            assert_eq!(writes(ctx), w0, "{e}: wrote");
            Err(e)
        }
    }
}

fn scoped_input(pubkey: [u8; 32], expiry: u64, permissions: u8, markets: &[u64]) -> Vec<u8> {
    registerApiKeyWithPermissionsCall {
        keyId: 7,
        pubkey: FixedBytes(pubkey),
        expiry,
        permissions,
        marketIds: markets.to_vec(),
    }
    .abi_encode()
}

/// **Test 1.** Every refusal with its text and in its order, write- and log-free; the
/// pre-decode length check (`invalid calldata` for a length the calldata cannot hold or a
/// non-canonical offset, `too many markets` for a well-formed 31); the list stored sorted; the slot
/// overwritten; `ApiKeyRegistered` then `ApiKeyPermissionsSet` at the next log index.
#[test]
fn register_with_permissions_checks_in_order_and_logs_the_pair() {
    const SEL: &str = "registerApiKeyWithPermissions";
    let mut ctx = world();
    let pk = [0x77; 32];
    let refused = |ctx: &mut TestCtx, input: &[u8], text: &str| {
        assert_eq!(register(ctx, ALICE, input).unwrap_err(), format!("{SEL}: {text}"));
    };
    // Pre-decode: a bare selector, a truncated array, a huge length word, a non-canonical offset.
    let good = scoped_input(pk, 0, 1, &[MARKET_A, MARKET_B]);
    refused(&mut ctx, &good[..4], "invalid calldata");
    refused(&mut ctx, &good[..good.len() - 32], "invalid calldata");
    let mut huge = good.clone();
    huge[4 + 5 * 32 + 24..4 + 6 * 32].copy_from_slice(&u64::MAX.to_be_bytes());
    refused(&mut ctx, &huge, "invalid calldata");
    let mut offset = good.clone();
    offset[4 + 5 * 32 - 1] = 0xc0;
    refused(&mut ctx, &offset, "invalid calldata");
    // A well-formed 31 is refused before decoding, by its own text (with a zero pubkey, too).
    let many: Vec<u64> = (1..=31).collect();
    refused(&mut ctx, &scoped_input([0; 32], 0, 1, &many), "too many markets (max 30)");
    // Decoded checks, in order: each case also fails every LATER check.
    refused(&mut ctx, &scoped_input([0; 32], T, 2, &[1, 1, 99]), "pubkey cannot be zero");
    refused(&mut ctx, &scoped_input(pk, T, 2, &[1, 1, 99]), "expiry must be 0 or in the future");
    refused(&mut ctx, &scoped_input(pk, T - 1, 0, &[]), "expiry must be 0 or in the future");
    refused(&mut ctx, &scoped_input(pk, 0, 2, &[1, 1, 99]), "unknown permission bits");
    refused(&mut ctx, &scoped_input(pk, 0, 0x80, &[]), "unknown permission bits");
    refused(&mut ctx, &scoped_input(pk, 0, 1, &[2, 1, 2, 99]), "duplicate marketId");
    refused(&mut ctx, &scoped_input(pk, 0, 1, &[99, 1]), "unknown market");
    assert!(storage::load_api_key(&mut ctx, ALICE, 7).unwrap().is_none());

    // Accepted: 30 is the cap; the list is stored sorted; the two logs are adjacent.
    for m in 3..=30 {
        let mut c = storage::load_market(&mut ctx, MARKET_ID).unwrap().unwrap();
        c.market_id = m;
        storage::save_market(&mut ctx, &c).unwrap();
    }
    let thirty: Vec<u64> = (1..=30).rev().collect();
    let logs = register(&mut ctx, ALICE, &scoped_input(pk, T + 1, 1, &thirty)).unwrap();
    let k = storage::load_api_key(&mut ctx, ALICE, 7).unwrap().unwrap();
    assert_eq!((k.pubkey, k.expiry, k.permissions), (pk, T + 1, 1));
    assert_eq!(k.markets, (1..=30).collect::<Vec<u64>>(), "stored ascending");
    assert_eq!(logs.len(), 2);
    let reg = ApiKeyRegistered::decode_raw_log(logs[0].data.topics(), &logs[0].data.data).unwrap();
    let set =
        ApiKeyPermissionsSet::decode_raw_log(logs[1].data.topics(), &logs[1].data.data).unwrap();
    assert_eq!((reg.user, reg.keyId, reg.pubkey.0, reg.expiry), (ALICE, 7, pk, T + 1));
    assert_eq!((set.user, set.keyId, set.permissions), (ALICE, 7, 1));
    assert_eq!(set.marketIds, k.markets);

    // The slot is overwritten, and listed once.
    let logs = register(&mut ctx, ALICE, &scoped_input([0x78; 32], 0, 0, &[MARKET_B])).unwrap();
    let k = storage::load_api_key(&mut ctx, ALICE, 7).unwrap().unwrap();
    assert_eq!((k.pubkey, k.permissions, k.markets), ([0x78; 32], 0, vec![MARKET_B]));
    assert_eq!(logs.len(), 2);
    let ids = storage::load_api_key_ids(&mut ctx, ALICE).unwrap();
    assert_eq!(ids.iter().filter(|&&i| i == 7).count(), 1);
}

/// **Test 1, sub-accounts.** A master scopes its sub's key through `asSubAccount`, billed
/// `50_000 + 5_000`; the key is the sub's.
#[test]
fn a_master_registers_a_scoped_key_for_its_sub() {
    let mut ctx = world();
    let input = createSubAccountCall { name: "bot".to_string() }.abi_encode();
    let sub = createSubAccountCall::abi_decode_returns(&ok(&mut ctx, ALICE, &input)).unwrap();
    let inner = scoped_input([0x79; 32], 0, 0, &[MARKET_B]);
    let wrapped = asSubAccountCall { subAccount: sub, data: inner.into() }.abi_encode();
    let out = run_perp_dex_call(&wrapped, GAS, ALICE, U256::ZERO, false, &mut ctx).unwrap();
    assert!(!out.reverted, "{}", revert_reason(&out));
    assert_eq!(out.gas_used, 50_000 + 5_000);
    let k = storage::load_api_key(&mut ctx, sub, 7).unwrap().expect("the sub's key");
    assert_eq!((k.permissions, k.markets), (0, vec![MARKET_B]));
    assert!(storage::load_api_key(&mut ctx, ALICE, 7).unwrap().is_none());
}

/// **Test 2 (D2).** `registerApiKey` refuses a key expired on arrival (`expiry == block ts`
/// included), accepts `ts + 1` and 0, stores the legacy scope (which passes the TRANSFER check),
/// logs `ApiKeyRegistered` alone, and WIDENS a restricted slot to legacy.
#[test]
fn register_api_key_refuses_a_past_expiry_and_stores_the_legacy_scope() {
    let mut ctx = world();
    let input = |expiry| {
        registerApiKeyCall { keyId: SCOPED, pubkey: pubkey(SCOPED), expiry }.abi_encode()
    };
    for expiry in [1, T - 1, T] {
        assert_eq!(
            register(&mut ctx, ALICE, &input(expiry)).unwrap_err(),
            "registerApiKey: expiry must be 0 or in the future",
            "{expiry}"
        );
    }
    assert_eq!(
        storage::load_api_key(&mut ctx, ALICE, SCOPED).unwrap().unwrap().markets,
        vec![MARKET_A],
        "the refusals left the scoped slot alone"
    );
    for expiry in [T + 1, 0] {
        let logs = register(&mut ctx, ALICE, &input(expiry)).unwrap();
        assert_eq!(logs.len(), 1, "ApiKeyRegistered only");
        assert_eq!(logs[0].data.topics()[0], ApiKeyRegistered::SIGNATURE_HASH);
        let k = storage::load_api_key(&mut ctx, ALICE, SCOPED).unwrap().unwrap();
        assert_eq!(k, ApiKey::legacy(pubkey(SCOPED).0, expiry), "widened to legacy");
    }
    // The widened slot signs for MARKET_B and transfers.
    let s = place_order(&mut ctx, Args { key: SCOPED, market: MARKET_B, recv: 60 });
    ok(&mut ctx, CAROL, &s.input);
    let s = transfer_from_perp(&mut ctx, Args { key: LEGACY, market: MARKET_A, recv: 60 });
    ok(&mut ctx, CAROL, &s.input);
}

/// **Test 9.** `getApiKeyPermissions`: an empty slot, a legacy key, scoped keys; `getApiKeys` is
/// unchanged.
#[test]
fn get_api_key_permissions_reads_the_slot_scope() {
    let mut ctx = world();
    let read = |ctx: &mut TestCtx, key_id: u8| {
        let input = getApiKeyPermissionsCall { user: ALICE, keyId: key_id }.abi_encode();
        let out = run_perp_dex_call(&input, GAS, BOB, U256::ZERO, true, ctx).unwrap();
        assert!(!out.reverted);
        let r = getApiKeyPermissionsCall::abi_decode_returns(&out.bytes).unwrap();
        (r.registered, r.permissions, r.marketIds)
    };
    assert_eq!(read(&mut ctx, 9), (false, 0, vec![]));
    assert_eq!(read(&mut ctx, LEGACY), (true, 0x01, vec![]));
    assert_eq!(read(&mut ctx, SCOPED), (true, 0x01, vec![MARKET_A]));
    assert_eq!(read(&mut ctx, NO_TRANSFER), (true, 0, vec![]));
    ok(&mut ctx, ALICE, &register_scoped_input(SCOPED, 0, &[MARKET_B, MARKET_A]));
    assert_eq!(read(&mut ctx, SCOPED), (true, 0, vec![MARKET_A, MARKET_B]));
    let input = getApiKeysCall { user: ALICE }.abi_encode();
    let out = run_perp_dex_call(&input, GAS, BOB, U256::ZERO, true, &mut ctx).unwrap();
    let keys = getApiKeysCall::abi_decode_returns(&out.bytes).unwrap();
    assert_eq!(keys.keyIds, vec![LEGACY, SCOPED, OPEN, NO_TRANSFER]);
    assert_eq!(keys.pubkeys[1], pubkey(SCOPED));
}
