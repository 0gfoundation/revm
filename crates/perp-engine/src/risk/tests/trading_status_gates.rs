//! Emergency stop, gates layer (`docs/perpdex-emergency-stop-spec.md` §4): what the trading status
//! IN FORCE for a market — its EFFECTIVE status, the stricter of the market's own and the global
//! one — lets each gated selector do, and what the withdrawal pause stops. Every case runs through
//! the full call shell, so a refusal is pinned as the chain sees it: reverted with its exact
//! string, and — unsigned — zero perp writes and no log.
//!
//! ```text
//! selector                                          normal   reduce-only            halted
//! placeOrder / placeOrderSigned / batch items        yes      reduce-only flag only  no
//! placeAlgoOrder(+Signed)                            yes      yes                    no
//! every cancel (orders, conditionals; direct,
//!   signed, batch)                                   yes      yes                    yes
//! addPositionMargin                                  yes      yes                    yes
//! removePositionMargin, setLeverage(+Signed),
//!   setMarginType(+Signed)                           yes      yes                    no
//! liquidate                                          yes      yes                    no
//! ```
//!
//! The withdrawal pause refuses `vaultWithdraw` and nothing else; no trading status refuses it.
//! A signed call refused by a status has spent its signature (the burn precedes every refusal that
//! can lift): a resubmission is `duplicate signature`.
//!
//! The halted-market freeze of the oracle tick, funding, the liquidation sweep and the drain is
//! pinned in `trading_status_freeze` (and a cross episode's halted-leg skip in
//! `cross_liquidation::halted_leg`).

use super::*;
use crate::account::signing::{put, write_signed_header};
use crate::batch::{PerpBatchReason, BATCH_STATUS_RECORD_LEN};
use crate::interface::IPerpDex::{
    asSubAccountCall, batchCancelOrdersCall, batchCancelOrdersSignedCall, batchPlaceOrdersCall,
    batchPlaceOrdersSignedCall, cancelAlgoOrderCall, cancelAlgoOrderSignedCall, cancelOrderCall,
    cancelOrderSignedCall, createSubAccountCall, getMarketCall, getPositionCall,
    getTradingStatusCall, internalTransferCall, placeAlgoOrderCall, placeAlgoOrderSignedCall,
    placeOrderSignedCall, registerApiKeyCall, revokeApiKeyCall, setGlobalStatusCall,
    setGuardianAddressCall, setMarginTypeCall, setMarginTypeSignedCall, setMarketStatusCall,
    setLeverageSignedCall, setWithdrawalsPausedCall, transferFromPerpCall, transferToPerpCall,
    PlaceItem,
};
use crate::tests::test_vault::{
    install_test_vault, vault_deposit_input, vault_withdraw_input, TEST_VAULT,
};
use crate::types::{AlgoOrderType, ApiKey, MarginType, Side};
use ed25519_dalek::{Signer, SigningKey};
use primitives::keccak256;

const GUARDIAN: Address = address!("9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a");
/// The block clock, and the timestamp every signed call here carries.
const T: u64 = 1_000;
const RECV: u64 = 60;
/// ALICE's seeded isolated long (`QTY` @ $100, 3x): $500 of margin against a $333.33 initial
/// requirement and a $166.67 maintenance, so `removePositionMargin` has headroom and `liquidate`
/// finds her healthy.
const ALICE_MARGIN: i64 = 500_000_000;
const ALICE_WALLET: i64 = 1_000_000_000;
/// A plain BUY that rests below the $100 mark, and a reduce-only SELL that rests above it.
const BID: u64 = 9_900;
const ASK: u64 = 10_100;
/// A reduce-only SELL STOP_MARKET trigger, far below the mark (never fires here).
const STOP: u64 = 8_000;
const BUY: u8 = 0;
const SELL: u8 = 1;
const RO: u8 = 1;

const HALTED: &str = "placeOrder: market halted";
const REDUCE_ONLY: &str =
    "placeOrder: market is reduce-only; only reduce-only orders are accepted";
const ALGO_HALTED: &str = "placeAlgoOrder: market halted";
const ALGO_SIGNED_HALTED: &str = "placeAlgoOrderSigned: market halted";
const REMOVE_HALTED: &str = "removePositionMargin: market halted";
const LEVERAGE_HALTED: &str = "setLeverage: market halted";
const MARGIN_TYPE_HALTED: &str = "setMarginType: market halted";
const LIQUIDATE_HALTED: &str = "liquidate: market halted";
const LIQUIDATE_HEALTHY: &str = "liquidate: position is above maintenance margin";
const WITHDRAW_PAUSED: &str = "vaultWithdraw: withdrawals are paused";
const DUP_ORDER: &str = "placeOrderSigned: duplicate signature (already submitted)";

/// Every `(market status, global status)` pair; the gates must read `max` of the two.
const PAIRS: [(u8, u8); 9] =
    [(0, 0), (0, 1), (0, 2), (1, 0), (1, 1), (1, 2), (2, 0), (2, 1), (2, 2)];

// ── fixture ──────────────────────────────────────────────────────────────────────────────────

/// `roles_fixture` (admin, ORACLE, MANAGER, market 1 at a $100 mark) plus GUARDIAN, the block clock
/// at [`T`], ALICE's healthy isolated long ([`ALICE_MARGIN`]) with a $1,000 wallet, and the
/// returned key registered as key 0 of ALICE and of KEEPER (a flat account, for
/// `setMarginType`).
fn gates_fixture() -> (TestCtx, SigningKey) {
    let mut ctx = roles_fixture();
    ctx.block.timestamp = U256::from(T);
    // v46 C: the mark is FRESH at `T` (re-stamped: the fixture set it at the genesis block), so the
    // stale-price guard stays out of these status gates.
    storage::save_mark_price(&mut ctx, MARKET_ID, ENTRY_PRICE).unwrap();
    JournalTr::load_account(ctx.journal_mut(), GUARDIAN).unwrap();
    ok(&mut ctx, ADMIN, &setGuardianAddressCall { guardian: GUARDIAN }.abi_encode());
    seed_position_account(&mut ctx, ALICE, QTY, -ENTRY_VALUE, ALICE_MARGIN, 3, ALICE_WALLET);
    let sk = SigningKey::from_bytes(&[0x5e; 32]);
    for user in [ALICE, KEEPER] {
        let key = ApiKey::legacy(sk.verifying_key().to_bytes(), 0);
        storage::save_api_key(&mut ctx, user, 0, key).unwrap();
    }
    let _ = JournalTr::take_logs(ctx.journal_mut());
    (ctx, sk)
}

/// Opens the market's tier table to `max_leverage` (one tier, maintenance derived), as ADMIN: the
/// default table caps leverage at ALICE's 3x, and an isolated position may only RAISE its leverage,
/// so without this no allowed `setLeverage` could change anything.
fn allow_leverage(ctx: &mut TestCtx, max_leverage: u32) {
    let input = crate::interface::IPerpDex::setMarginTiersCall {
        marketId: MARKET_ID,
        lowerBounds: vec![0],
        maxLeverages: vec![max_leverage],
        maintMarginRatesPpm: vec![0],
        notionalCap: 0,
    };
    ok(ctx, ADMIN, &input.abi_encode());
}

/// Sets the market's own status and the global one (as GUARDIAN), and checks the status in force.
fn set_pair(ctx: &mut TestCtx, market: u8, global: u8) {
    ok(ctx, GUARDIAN, &setMarketStatusCall { marketId: MARKET_ID, status: market }.abi_encode());
    ok(ctx, GUARDIAN, &setGlobalStatusCall { status: global }.abi_encode());
    let input = getTradingStatusCall { marketId: MARKET_ID }.abi_encode();
    let out = run_perp_dex_call(&input, ROLE_GAS, ALICE, U256::ZERO, true, ctx).unwrap();
    let r = getTradingStatusCall::abi_decode_returns(&out.bytes).unwrap();
    assert_eq!(
        (r.marketStatus, r.globalStatus, r.effectiveStatus),
        (market, global, market.max(global))
    );
}

// ── call helpers ─────────────────────────────────────────────────────────────────────────────

fn call(ctx: &mut TestCtx, caller: Address, input: &[u8]) -> crate::PerpOutput {
    run_perp_dex_call(input, ROLE_GAS, caller, U256::ZERO, false, ctx)
        .expect("a call must succeed or revert cleanly, not hard-fail")
}

/// The `Error(string)` reason of a reverted call.
fn reason(out: &crate::PerpOutput) -> String {
    use alloy_sol_types::SolError as _;
    alloy_sol_types::Revert::abi_decode(&out.bytes)
        .map(|r| r.reason)
        .unwrap_or_else(|_| format!("<not an Error(string)>: {:?}", out.bytes))
}

/// A call that must succeed; returns its return data (its logs are drained).
fn ok(ctx: &mut TestCtx, caller: Address, input: &[u8]) -> Bytes {
    let out = call(ctx, caller, input);
    assert!(!out.reverted, "unexpected revert: {}", reason(&out));
    let _ = JournalTr::take_logs(ctx.journal_mut());
    out.bytes
}

/// A call that must revert with exactly `want`, writing and logging nothing.
fn refused(ctx: &mut TestCtx, caller: Address, input: &[u8], want: &str, case: &str) {
    let _ = JournalTr::take_logs(ctx.journal_mut());
    let writes = JournalTr::perp_write_count(ctx.journal_mut());
    let out = call(ctx, caller, input);
    assert!(out.reverted, "[{case}] expected `{want}`, the call succeeded");
    assert_eq!(reason(&out), want, "[{case}]");
    assert_eq!(JournalTr::perp_write_count(ctx.journal_mut()), writes, "[{case}] a refusal wrote");
    assert!(JournalTr::take_logs(ctx.journal_mut()).is_empty(), "[{case}] a refusal logged");
}

fn enc<V: serde::Serialize>(v: &V) -> Vec<u8> {
    perp_core::codec::encode(v).unwrap()
}

/// What a refused signed call could have moved: both accounts, positions, order lists, the book,
/// and the trading state.
fn world(ctx: &mut TestCtx) -> Vec<Vec<u8>> {
    let mut w = Vec::new();
    for u in [ALICE, KEEPER] {
        w.push(enc(&storage::load_account(ctx, u).unwrap()));
        w.push(enc(&storage::load_position(ctx, u, MARKET_ID).unwrap()));
        w.push(enc(&storage::load_buy_orders(ctx, u, MARKET_ID).unwrap()));
        w.push(enc(&storage::load_sell_orders(ctx, u, MARKET_ID).unwrap()));
        w.push(enc(&storage::load_user_algo_orders(ctx, u, MARKET_ID).unwrap()));
    }
    w.push(enc(&storage::load_bid_prices(ctx, MARKET_ID).unwrap()));
    w.push(enc(&storage::load_ask_prices(ctx, MARKET_ID).unwrap()));
    w.push(enc(&storage::load_global_trading_state(ctx).unwrap()));
    w
}

/// A SIGNED call refused by a status AFTER its signature burn: it reverts with exactly `want`,
/// logs nothing and moves nothing but the replay guard — its signature (`sig_hash`) is now seen.
fn refused_after_the_burn(
    ctx: &mut TestCtx,
    input: &[u8],
    sig_hash: &[u8; 32],
    want: &str,
    case: &str,
) {
    let _ = JournalTr::take_logs(ctx.journal_mut());
    let before = world(ctx);
    let writes = JournalTr::perp_write_count(ctx.journal_mut());
    assert!(!storage::is_signature_seen(ctx, sig_hash).unwrap(), "[{case}] seen before the call");
    let out = call(ctx, KEEPER, input);
    assert!(out.reverted, "[{case}] expected `{want}`, the call succeeded");
    assert_eq!(reason(&out), want, "[{case}]");
    assert!(JournalTr::perp_write_count(ctx.journal_mut()) > writes, "[{case}] not burned");
    assert!(storage::is_signature_seen(ctx, sig_hash).unwrap(), "[{case}] not burned");
    assert!(JournalTr::take_logs(ctx.journal_mut()).is_empty(), "[{case}] a refusal logged");
    assert!(world(ctx) == before, "[{case}] more than the replay guard moved");
}

fn order_id(ret: &Bytes) -> [u8; 32] {
    ret[..32].try_into().unwrap()
}

fn order_input(market: u64, side: u8, price: u64, flags: u8) -> Vec<u8> {
    placeOrderCall {
        marketId: market,
        side,
        price,
        quantity: 1,
        orderType: 0,
        tif: 0,
        clientOrderId: FixedBytes::default(),
        flags,
    }
    .abi_encode()
}

fn cancel_input(id: [u8; 32]) -> Vec<u8> {
    cancelOrderCall { orderId: FixedBytes(id), marketId: MARKET_ID }.abi_encode()
}

fn algo_input() -> Vec<u8> {
    placeAlgoOrderCall {
        algoType: 0,
        marketId: MARKET_ID,
        side: Side::Sell as u8,
        orderType: AlgoOrderType::StopMarket as u8,
        triggerPrice: STOP,
        price: 0,
        quantity: 1,
        tif: 0,
        workingType: 0,
        clientAlgoId: FixedBytes::default(),
        flags: RO,
    }
    .abi_encode()
}

fn item(market: u64, side: u8, price: u64, flags: u8, salt: u8) -> PlaceItem {
    PlaceItem {
        marketId: market,
        side,
        price,
        quantity: 1,
        orderType: 0,
        tif: 0,
        clientOrderId: FixedBytes([salt; 16]),
        flags,
    }
}

/// A batch's status records as `(tag, orderId, reason)`.
fn records(statuses: &[u8]) -> Vec<(u8, [u8; 32], u8)> {
    assert_eq!(statuses.len() % BATCH_STATUS_RECORD_LEN, 0);
    statuses
        .chunks(BATCH_STATUS_RECORD_LEN)
        .map(|r| (r[0], r[1..33].try_into().unwrap(), r[33]))
        .collect()
}

/// `(tag, reason)` of each record — what the gate decided.
fn verdicts(statuses: &[u8]) -> Vec<(u8, u8)> {
    records(statuses).into_iter().map(|(t, _, r)| (t, r)).collect()
}

const ACCEPTED: (u8, u8) = (1, 0);
const R_HALTED: (u8, u8) = (0, PerpBatchReason::MarketHalted as u8);
const R_REDUCE_ONLY: (u8, u8) = (0, PerpBatchReason::MarketReduceOnly as u8);

// ── signed calldata ──────────────────────────────────────────────────────────────────────────

/// `prefix || chainId || fields…`, signed by `sk`.
fn sign(chain_id: u64, sk: &SigningKey, prefix: &[u8], fields: &[&[u8]]) -> Bytes {
    let len = prefix.len() + 8 + fields.iter().map(|f| f.len()).sum::<usize>();
    let mut msg = vec![0u8; len];
    let mut c = write_signed_header(&mut msg, prefix, chain_id);
    for f in fields {
        c = put(&mut msg, c, f);
    }
    assert_eq!(c, msg.len());
    sk.sign(&msg).to_bytes().to_vec().into()
}

/// A signed calldata and the hash its seen marker is keyed on.
struct Signed {
    input: Vec<u8>,
    hash: [u8; 32],
}

fn signed(input: Vec<u8>, signature: &Bytes) -> Signed {
    Signed { input, hash: keccak256(signature.as_ref()).0 }
}

/// ALICE's signed GTC limit for 1 on `MARKET_ID`; `salt` fills `clientOrderId`, so each is a
/// distinct signature. Its order id is the hash.
fn signed_order(
    ctx: &TestCtx,
    sk: &SigningKey,
    side: u8,
    price: u64,
    flags: u8,
    salt: u8,
) -> Signed {
    let client = [salt; 16];
    let signature = sign(
        ctx.chain_id(),
        sk,
        b"perpdex_v1_order",
        &[
            ALICE.as_slice(),
            &MARKET_ID.to_be_bytes(),
            &[side],
            &price.to_be_bytes(),
            &1u64.to_be_bytes(),
            &[0, 0],
            &client,
            &T.to_be_bytes(),
            &RECV.to_be_bytes(),
            &[0, flags],
        ],
    );
    let input = placeOrderSignedCall {
        account: ALICE,
        marketId: MARKET_ID,
        side,
        price,
        quantity: 1,
        orderType: 0,
        tif: 0,
        clientOrderId: FixedBytes(client),
        timestamp: T,
        recvWindow: RECV,
        keyId: 0,
        flags,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

fn signed_batch(ctx: &TestCtx, sk: &SigningKey, orders: Vec<PlaceItem>) -> Signed {
    let msg = crate::trading::batch_place_message(ctx.chain_id(), ALICE, 0, T, RECV, &orders);
    let signature: Bytes = sk.sign(&msg).to_bytes().to_vec().into();
    let input = batchPlaceOrdersSignedCall {
        account: ALICE,
        keyId: 0,
        timestamp: T,
        recvWindow: RECV,
        orders,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

/// ALICE's signed reduce-only SELL STOP_MARKET for 1 at [`STOP`]; `salt` fills `clientAlgoId`.
fn signed_algo(ctx: &TestCtx, sk: &SigningKey, salt: u8) -> Signed {
    let kind = AlgoOrderType::StopMarket as u8;
    let client = [salt; 16];
    let signature = sign(
        ctx.chain_id(),
        sk,
        b"perpdex_v1_algo",
        &[
            ALICE.as_slice(),
            &[0],
            &MARKET_ID.to_be_bytes(),
            &[SELL, kind],
            &STOP.to_be_bytes(),
            &0u64.to_be_bytes(),
            &1u64.to_be_bytes(),
            &[0, 0],
            &client,
            &[RO],
            &T.to_be_bytes(),
            &RECV.to_be_bytes(),
            &[0],
        ],
    );
    let input = placeAlgoOrderSignedCall {
        account: ALICE,
        algoType: 0,
        marketId: MARKET_ID,
        side: SELL,
        orderType: kind,
        triggerPrice: STOP,
        price: 0,
        quantity: 1,
        tif: 0,
        workingType: 0,
        clientAlgoId: FixedBytes(client),
        flags: RO,
        timestamp: T,
        recvWindow: RECV,
        keyId: 0,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

fn signed_cancel(ctx: &TestCtx, sk: &SigningKey, id: [u8; 32]) -> Signed {
    let signature = sign(
        ctx.chain_id(),
        sk,
        b"perpdex_v1_cancel",
        &[
            ALICE.as_slice(),
            &id,
            &MARKET_ID.to_be_bytes(),
            &T.to_be_bytes(),
            &RECV.to_be_bytes(),
            &[0],
        ],
    );
    let input = cancelOrderSignedCall {
        account: ALICE,
        orderId: FixedBytes(id),
        marketId: MARKET_ID,
        timestamp: T,
        recvWindow: RECV,
        keyId: 0,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

fn signed_batch_cancel(ctx: &TestCtx, sk: &SigningKey, id: [u8; 32]) -> Signed {
    let ids = vec![FixedBytes(id)];
    let msg = crate::trading::batch_cancel_message(ctx.chain_id(), ALICE, 0, T, RECV, &ids);
    let signature: Bytes = sk.sign(&msg).to_bytes().to_vec().into();
    let input = batchCancelOrdersSignedCall {
        account: ALICE,
        keyId: 0,
        timestamp: T,
        recvWindow: RECV,
        orderIds: ids,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

fn signed_algo_cancel(ctx: &TestCtx, sk: &SigningKey, id: [u8; 32]) -> Signed {
    let signature = sign(
        ctx.chain_id(),
        sk,
        b"perpdex_v1_algocancel",
        &[
            ALICE.as_slice(),
            &id,
            &MARKET_ID.to_be_bytes(),
            &T.to_be_bytes(),
            &RECV.to_be_bytes(),
            &[0],
        ],
    );
    let input = cancelAlgoOrderSignedCall {
        account: ALICE,
        algoId: FixedBytes(id),
        marketId: MARKET_ID,
        timestamp: T,
        recvWindow: RECV,
        keyId: 0,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

/// ALICE's signed `setLeverage(MARKET_ID, leverage)`; `recv` (≤ 60) salts the signature. Raising
/// her isolated 3x needs the tier table opened first ([`allow_leverage`]).
fn signed_leverage(ctx: &TestCtx, sk: &SigningKey, recv: u64, leverage: u64) -> Signed {
    let signature = sign(
        ctx.chain_id(),
        sk,
        b"perpdex_v1_leverage",
        &[
            ALICE.as_slice(),
            &MARKET_ID.to_be_bytes(),
            &leverage.to_be_bytes(),
            &T.to_be_bytes(),
            &recv.to_be_bytes(),
            &[0],
        ],
    );
    let input = setLeverageSignedCall {
        account: ALICE,
        marketId: MARKET_ID,
        leverage,
        timestamp: T,
        recvWindow: recv,
        keyId: 0,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

/// KEEPER's signed `setMarginType(MARKET_ID, margin_type)`; `recv` (≤ 60) salts the signature.
fn signed_margin_type(ctx: &TestCtx, sk: &SigningKey, margin_type: u8, recv: u64) -> Signed {
    let signature = sign(
        ctx.chain_id(),
        sk,
        b"perpdex_v1_margintype",
        &[
            KEEPER.as_slice(),
            &MARKET_ID.to_be_bytes(),
            &[margin_type],
            &T.to_be_bytes(),
            &recv.to_be_bytes(),
            &[0],
        ],
    );
    let input = setMarginTypeSignedCall {
        account: KEEPER,
        marketId: MARKET_ID,
        marginType: margin_type,
        timestamp: T,
        recvWindow: recv,
        keyId: 0,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

/// The type KEEPER does NOT hold in force — a `setMarginType` to it is always a change.
fn other_margin_type(ctx: &mut TestCtx) -> u8 {
    let pos = storage::load_position(ctx, KEEPER, MARKET_ID).unwrap();
    match crate::margin::margin_type::effective_margin_type(&pos) {
        MarginType::Crossed => MarginType::Isolated.code(),
        MarginType::Isolated => MarginType::Crossed.code(),
    }
}

// ── placeOrder ───────────────────────────────────────────────────────────────────────────────

/// `placeOrder` under every `(market, global)` pair, by the EFFECTIVE status: normal takes both a
/// plain and a reduce-only order; reduce-only refuses the plain one — also a plain SELL, which
/// would only have reduced ALICE's long: the flag decides, not the effect — and takes the
/// reduce-only one; halted refuses both. Every refusal is write- and log-clean. The pairs include
/// the two compositions the spec singles out: a global reduce-only over a normal market is
/// reduce-only `(0, 1)`, and a market halted on its own under a normal global is halted `(2, 0)`.
#[test]
fn place_order_follows_the_effective_status_for_every_pair() {
    let (mut ctx, _) = gates_fixture();
    let plain_buy = order_input(MARKET_ID, BUY, BID, 0);
    let plain_sell = order_input(MARKET_ID, SELL, ASK, 0);
    let ro_sell = order_input(MARKET_ID, SELL, ASK, RO);
    for (m, g) in PAIRS {
        set_pair(&mut ctx, m, g);
        let case = format!("market {m}, global {g}");
        match m.max(g) {
            0 => {
                for input in [&plain_buy, &plain_sell, &ro_sell] {
                    let id = order_id(&ok(&mut ctx, ALICE, input));
                    ok(&mut ctx, ALICE, &cancel_input(id));
                }
            }
            1 => {
                refused(&mut ctx, ALICE, &plain_buy, REDUCE_ONLY, &case);
                refused(&mut ctx, ALICE, &plain_sell, REDUCE_ONLY, &case);
                let id = order_id(&ok(&mut ctx, ALICE, &ro_sell));
                assert!(storage::load_order(&mut ctx, &id).unwrap().unwrap().reduce_only);
                ok(&mut ctx, ALICE, &cancel_input(id));
            }
            _ => {
                for input in [&plain_buy, &plain_sell, &ro_sell] {
                    refused(&mut ctx, ALICE, input, HALTED, &case);
                }
            }
        }
    }
}

/// The two compositions on their own, the market and the global switch each moving the other way:
/// the global reduce-only applies to a normal market, and a market halted on its own stays halted
/// while the global status is normal — or reduce-only.
#[test]
fn a_global_reduce_only_and_a_market_halt_each_compose_to_the_stricter_status() {
    let (mut ctx, _) = gates_fixture();
    let plain = order_input(MARKET_ID, BUY, BID, 0);
    let ro = order_input(MARKET_ID, SELL, ASK, RO);

    ok(&mut ctx, ADMIN, &setGlobalStatusCall { status: 1 }.abi_encode());
    refused(&mut ctx, ALICE, &plain, REDUCE_ONLY, "global reduce-only, market normal");
    let id = order_id(&ok(&mut ctx, ALICE, &ro));
    ok(&mut ctx, ALICE, &cancel_input(id));

    ok(&mut ctx, MANAGER, &setMarketStatusCall { marketId: MARKET_ID, status: 2 }.abi_encode());
    refused(&mut ctx, ALICE, &ro, HALTED, "global reduce-only, market halted");
    ok(&mut ctx, ADMIN, &setGlobalStatusCall { status: 0 }.abi_encode());
    refused(&mut ctx, ALICE, &plain, HALTED, "global normal, market halted");
    refused(&mut ctx, ALICE, &ro, HALTED, "global normal, market halted");

    // Lifted on its own side too: the market trades again.
    ok(&mut ctx, MANAGER, &setMarketStatusCall { marketId: MARKET_ID, status: 0 }.abi_encode());
    let id = order_id(&ok(&mut ctx, ALICE, &plain));
    ok(&mut ctx, ALICE, &cancel_input(id));
}

/// `placeOrderSigned`: the same gate, AFTER the signature burn (spec §4 — like every refusal that
/// can lift later). A signed order refused by a status is spent: once the market is back to normal
/// the byte-identical calldata is `duplicate signature`, and nothing was ever placed. A reduce-only
/// signed order is accepted on a reduce-only market.
#[test]
fn a_signed_order_refused_for_status_spends_its_signature() {
    let (mut ctx, sk) = gates_fixture();
    for (salt, (m, g), side, price, flags, want) in [
        (1u8, (2u8, 0u8), BUY, BID, 0u8, HALTED),
        (2, (0, 2), SELL, ASK, RO, HALTED),
        (3, (1, 0), BUY, BID, 0, REDUCE_ONLY),
        (4, (0, 1), SELL, ASK, 0, REDUCE_ONLY),
    ] {
        let case = format!("market {m}, global {g}, flags {flags}");
        set_pair(&mut ctx, m, g);
        let s = signed_order(&ctx, &sk, side, price, flags, salt);
        refused_after_the_burn(&mut ctx, &s.input, &s.hash, want, &case);
        set_pair(&mut ctx, 0, 0);
        refused(&mut ctx, KEEPER, &s.input, DUP_ORDER, &case);
        assert!(storage::load_order(&mut ctx, &s.hash).unwrap().is_none(), "[{case}] placed");
    }
    // Reduce-only market (here through the global switch): a reduce-only signed order rests.
    set_pair(&mut ctx, 0, 1);
    let s = signed_order(&ctx, &sk, SELL, ASK, RO, 5);
    ok(&mut ctx, KEEPER, &s.input);
    assert!(storage::load_order(&mut ctx, &s.hash).unwrap().is_some(), "rests under its hash");
}

// ── batches ──────────────────────────────────────────────────────────────────────────────────

/// `batchPlaceOrders` decides the gate ITEM BY ITEM, with reasons 17 (halted) and 36 (reduce-only),
/// and the call itself succeeds: a plain BUY and a reduce-only SELL under every pair.
#[test]
fn batch_place_rejects_each_item_by_the_effective_status() {
    let (mut ctx, _) = gates_fixture();
    let input = batchPlaceOrdersCall {
        orders: vec![item(MARKET_ID, BUY, BID, 0, 0), item(MARKET_ID, SELL, ASK, RO, 0)],
    }
    .abi_encode();
    for (m, g) in PAIRS {
        set_pair(&mut ctx, m, g);
        let case = format!("market {m}, global {g}");
        let writes = JournalTr::perp_write_count(ctx.journal_mut());
        let ret = ok(&mut ctx, ALICE, &input);
        let statuses = batchPlaceOrdersCall::abi_decode_returns(&ret).unwrap();
        let want = match m.max(g) {
            0 => vec![ACCEPTED, ACCEPTED],
            1 => vec![R_REDUCE_ONLY, ACCEPTED],
            _ => vec![R_HALTED, R_HALTED],
        };
        assert_eq!(verdicts(&statuses), want, "[{case}]");
        if m.max(g) == 2 {
            assert_eq!(
                JournalTr::perp_write_count(ctx.journal_mut()),
                writes,
                "[{case}] an all-refused batch is write-clean"
            );
        }
        for (tag, id, _) in records(&statuses) {
            if tag == 1 {
                ok(&mut ctx, ALICE, &cancel_input(id));
            }
        }
    }
}

/// Each item reads ITS OWN market's effective status: with market 1 halted on its own, a batch
/// over markets 1 and 2 refuses only the first item; under a global reduce-only both plain items
/// are refused with 36.
#[test]
fn a_batch_item_reads_its_own_market_status() {
    let (mut ctx, _) = gates_fixture();
    ok(&mut ctx, MANAGER, &add_market_call(2, ENTRY_PRICE));
    // v46 C: a new market is stale until its first push; the fixture stamps its mark fresh.
    storage::save_mark_price(&mut ctx, 2, ENTRY_PRICE).unwrap();
    let input = batchPlaceOrdersCall {
        orders: vec![item(MARKET_ID, BUY, BID, 0, 0), item(2, BUY, BID, 0, 0)],
    }
    .abi_encode();

    set_pair(&mut ctx, 2, 0);
    let ret = ok(&mut ctx, ALICE, &input);
    let statuses = batchPlaceOrdersCall::abi_decode_returns(&ret).unwrap();
    assert_eq!(verdicts(&statuses), vec![R_HALTED, ACCEPTED]);

    set_pair(&mut ctx, 0, 1);
    let ret = ok(&mut ctx, ALICE, &input);
    let statuses = batchPlaceOrdersCall::abi_decode_returns(&ret).unwrap();
    assert_eq!(verdicts(&statuses), vec![R_REDUCE_ONLY, R_REDUCE_ONLY]);
}

/// `batchPlaceOrdersSigned`: the batch runs (its burn first, as always) and reports the same
/// per-item reasons; the signature is then spent — a resubmission is a duplicate even after the
/// market resumed.
#[test]
fn a_signed_batch_reports_the_status_per_item_and_is_spent() {
    let (mut ctx, sk) = gates_fixture();
    for (salt, (m, g), want) in [
        (1u8, (0u8, 2u8), vec![R_HALTED, R_HALTED]),
        (2, (1, 0), vec![R_REDUCE_ONLY, ACCEPTED]),
    ] {
        let case = format!("market {m}, global {g}");
        set_pair(&mut ctx, m, g);
        let s = signed_batch(
            &ctx,
            &sk,
            vec![item(MARKET_ID, BUY, BID, 0, salt), item(MARKET_ID, SELL, ASK, RO, salt)],
        );
        let ret = ok(&mut ctx, KEEPER, &s.input);
        let statuses = batchPlaceOrdersSignedCall::abi_decode_returns(&ret).unwrap();
        assert_eq!(verdicts(&statuses), want, "[{case}]");
        assert!(storage::is_signature_seen(&mut ctx, &s.hash).unwrap(), "[{case}]");
        set_pair(&mut ctx, 0, 0);
        refused(
            &mut ctx,
            KEEPER,
            &s.input,
            "batchPlaceOrdersSigned: duplicate signature (already submitted)",
            &case,
        );
    }
}

// ── conditional orders ───────────────────────────────────────────────────────────────────────

/// `placeAlgoOrder`: refused only when halted. A reduce-only market accepts it — every conditional
/// is reduce-only or closePosition.
#[test]
fn place_algo_order_is_refused_only_when_halted() {
    let (mut ctx, _) = gates_fixture();
    for (m, g) in PAIRS {
        set_pair(&mut ctx, m, g);
        let case = format!("market {m}, global {g}");
        if m.max(g) == 2 {
            refused(&mut ctx, ALICE, &algo_input(), ALGO_HALTED, &case);
        } else {
            let id = order_id(&ok(&mut ctx, ALICE, &algo_input()));
            let cancel = cancelAlgoOrderCall { algoId: FixedBytes(id), marketId: MARKET_ID };
            ok(&mut ctx, ALICE, &cancel.abi_encode());
        }
    }
}

/// `placeAlgoOrderSigned`: accepted on a reduce-only market; on a halted one refused after the
/// burn, then a duplicate once resumed.
#[test]
fn a_signed_algo_order_is_refused_only_when_halted_and_is_then_spent() {
    let (mut ctx, sk) = gates_fixture();
    set_pair(&mut ctx, 1, 0);
    let s = signed_algo(&ctx, &sk, 1);
    ok(&mut ctx, KEEPER, &s.input);
    assert!(storage::load_order(&mut ctx, &s.hash).unwrap().is_some());

    set_pair(&mut ctx, 0, 2);
    let s = signed_algo(&ctx, &sk, 2);
    refused_after_the_burn(&mut ctx, &s.input, &s.hash, ALGO_SIGNED_HALTED, "global halt");
    set_pair(&mut ctx, 0, 0);
    refused(
        &mut ctx,
        KEEPER,
        &s.input,
        "placeAlgoOrderSigned: duplicate signature (already submitted)",
        "resumed",
    );
}

/// A reduce-only market keeps converting conditionals and keeps matching the resting book (spec
/// §4): MAKER's bid, rested while normal, survives the switch; a new plain bid is refused; and an
/// oracle tick that crosses ALICE's stop fires it — reduce-only by construction — into that bid.
/// Run with the reduce-only status on either side.
#[test]
fn a_reduce_only_market_fires_conditionals_into_the_resting_book() {
    for global in [false, true] {
        let case = if global { "global reduce-only" } else { "market reduce-only" };
        let mut ctx = make_ctx();
        setup_market(&mut ctx);
        // A table that admits the seeded 5x (the default 3x table does not).
        set_margin_tiers(&mut ctx, ADMIN, MARKET_ID, &[0], &[5]).unwrap();
        seed_position_account(&mut ctx, ALICE, QTY, -ENTRY_VALUE, MARGIN, 5, USER_WALLET as i64);
        let bid_input = placeOrderCall {
            marketId: MARKET_ID,
            side: BUY,
            price: 9_940,
            quantity: QTY as u64,
            orderType: 0,
            tif: 0,
            clientOrderId: FixedBytes::default(),
            flags: 0,
        }
        .abi_encode();
        let bid = order_id(&ok(&mut ctx, MAKER, &bid_input));
        let stop_input = placeAlgoOrderCall {
            algoType: 0,
            marketId: MARKET_ID,
            side: SELL,
            orderType: AlgoOrderType::StopMarket as u8,
            triggerPrice: 9_900,
            price: 0,
            quantity: QTY as u64,
            tif: 0,
            workingType: 0,
            clientAlgoId: FixedBytes::default(),
            flags: RO,
        }
        .abi_encode();
        let stop = order_id(&ok(&mut ctx, ALICE, &stop_input));
        let input = if global {
            setGlobalStatusCall { status: 1 }.abi_encode()
        } else {
            setMarketStatusCall { marketId: MARKET_ID, status: 1 }.abi_encode()
        };
        ok(&mut ctx, ADMIN, &input);
        refused(&mut ctx, MAKER, &order_input(MARKET_ID, BUY, 9_930, 0), REDUCE_ONLY, case);

        let _ = JournalTr::take_logs(ctx.journal_mut());
        let out = call(
            &mut ctx,
            ADMIN,
            &updateIndexPriceCall { marketId: MARKET_ID, indexPrice: 9_900, timestamp: 31 }
                .abi_encode(),
        );
        assert!(!out.reverted, "[{case}] the oracle tick: {}", reason(&out));
        assert!(storage::load_order(&mut ctx, &stop).unwrap().is_none(), "[{case}] fired");
        assert!(storage::load_order(&mut ctx, &bid).unwrap().is_none(), "[{case}] filled");
        assert_eq!(position(&mut ctx, ALICE).amount, 0, "[{case}] the stop closed ALICE");
        assert_eq!(position(&mut ctx, MAKER).amount, QTY, "[{case}] the resting bid traded");
    }
}

// ── cancels ──────────────────────────────────────────────────────────────────────────────────

/// Cancels are NEVER refused by a status (spec §4): every form — `cancelOrder`,
/// `cancelOrderSigned`, `batchCancelOrders`, `batchCancelOrdersSigned`, `cancelAlgoOrder`,
/// `cancelAlgoOrderSigned` — removes what was placed while the market was normal, under
/// reduce-only and under a halt, from either side.
#[test]
fn every_cancel_form_works_under_every_status() {
    let (mut ctx, sk) = gates_fixture();
    for (round, (m, g)) in [(1u8, 0u8), (0, 1), (2, 0), (0, 2), (2, 2)].into_iter().enumerate() {
        let case = format!("market {m}, global {g}");
        set_pair(&mut ctx, 0, 0);
        let o1 = order_id(&ok(&mut ctx, ALICE, &order_input(MARKET_ID, BUY, BID, 0)));
        let o2 = order_id(&ok(&mut ctx, ALICE, &order_input(MARKET_ID, SELL, ASK, RO)));
        let o3 = order_id(&ok(&mut ctx, ALICE, &order_input(MARKET_ID, BUY, BID - 1, 0)));
        let o4 = order_id(&ok(&mut ctx, ALICE, &order_input(MARKET_ID, BUY, BID - 2, 0)));
        let a1 = order_id(&ok(&mut ctx, ALICE, &algo_input()));
        let a2 = signed_algo(&ctx, &sk, 0x40 + round as u8);
        ok(&mut ctx, KEEPER, &a2.input);

        set_pair(&mut ctx, m, g);
        ok(&mut ctx, ALICE, &cancel_input(o1));
        let c2 = signed_cancel(&ctx, &sk, o2);
        ok(&mut ctx, KEEPER, &c2.input);
        let ret = ok(
            &mut ctx,
            ALICE,
            &batchCancelOrdersCall { orderIds: vec![FixedBytes(o3)] }.abi_encode(),
        );
        let statuses = batchCancelOrdersCall::abi_decode_returns(&ret).unwrap();
        assert_eq!(verdicts(&statuses), vec![ACCEPTED], "[{case}] batchCancelOrders");
        let c4 = signed_batch_cancel(&ctx, &sk, o4);
        let ret = ok(&mut ctx, KEEPER, &c4.input);
        let statuses = batchCancelOrdersSignedCall::abi_decode_returns(&ret).unwrap();
        assert_eq!(verdicts(&statuses), vec![ACCEPTED], "[{case}] batchCancelOrdersSigned");
        let cancel_a1 = cancelAlgoOrderCall { algoId: FixedBytes(a1), marketId: MARKET_ID };
        ok(&mut ctx, ALICE, &cancel_a1.abi_encode());
        let c_a2 = signed_algo_cancel(&ctx, &sk, a2.hash);
        ok(&mut ctx, KEEPER, &c_a2.input);

        for id in [o1, o2, o3, o4, a1, a2.hash] {
            assert!(storage::load_order(&mut ctx, &id).unwrap().is_none(), "[{case}] still live");
        }
        assert!(storage::load_user_algo_orders(&mut ctx, ALICE, MARKET_ID).unwrap().is_empty());
    }
}

// ── margin, leverage, margin type, liquidate ─────────────────────────────────────────────────

/// Under every pair: `addPositionMargin` always succeeds; `removePositionMargin`, `setLeverage`
/// and `setMarginType` succeed unless halted, and are refused `<selector>: market halted` when
/// halted; `liquidate` reaches its health check (ALICE is healthy) unless halted, and is refused
/// `liquidate: market halted` when halted. Every refusal is write- and log-clean, and every allowed
/// call is a REAL change: the margin moves, the margin type switches, and the leverage RISES by one
/// each time (an isolated position may only raise it; the tier table is opened to 10x first), so
/// the four allowed pairs take ALICE from 3x to 7x.
#[test]
fn margin_leverage_margin_type_and_liquidate_are_refused_only_when_halted() {
    let (mut ctx, _) = gates_fixture();
    allow_leverage(&mut ctx, 10);
    let add = addPositionMarginCall { marketId: MARKET_ID, amount: 1_000_000 }.abi_encode();
    let remove = removePositionMarginCall { marketId: MARKET_ID, amount: 1_000_000 }.abi_encode();
    let leverage = |l: u64| setLeverageCall { marketId: MARKET_ID, leverage: l }.abi_encode();
    let liquidate = liquidateCall { user: ALICE, marketId: MARKET_ID }.abi_encode();
    let mut lev = position(&mut ctx, ALICE).leverage;
    assert_eq!(lev, 3);
    for (m, g) in PAIRS {
        set_pair(&mut ctx, m, g);
        let case = format!("market {m}, global {g}");
        let margin_type =
            setMarginTypeCall { marketId: MARKET_ID, marginType: other_margin_type(&mut ctx) }
                .abi_encode();
        let margin_before = position(&mut ctx, ALICE).margin;
        ok(&mut ctx, ALICE, &add);
        assert_eq!(position(&mut ctx, ALICE).margin, margin_before + 1_000_000, "[{case}]");
        if m.max(g) == 2 {
            refused(&mut ctx, ALICE, &remove, REMOVE_HALTED, &case);
            refused(&mut ctx, ALICE, &leverage(lev + 1), LEVERAGE_HALTED, &case);
            assert_eq!(position(&mut ctx, ALICE).leverage, lev, "[{case}]");
            refused(&mut ctx, KEEPER, &margin_type, MARGIN_TYPE_HALTED, &case);
            refused(&mut ctx, KEEPER, &liquidate, LIQUIDATE_HALTED, &case);
        } else {
            ok(&mut ctx, ALICE, &remove);
            assert_eq!(position(&mut ctx, ALICE).margin, margin_before, "[{case}]");
            lev += 1;
            ok(&mut ctx, ALICE, &leverage(lev));
            assert_eq!(position(&mut ctx, ALICE).leverage, lev, "[{case}] the leverage moved");
            let before = other_margin_type(&mut ctx);
            ok(&mut ctx, KEEPER, &margin_type);
            assert_ne!(other_margin_type(&mut ctx), before, "[{case}] the type moved");
            refused(&mut ctx, KEEPER, &liquidate, LIQUIDATE_HEALTHY, &case);
        }
    }
}

/// `setLeverageSigned` / `setMarginTypeSigned`: the core's halt refusal comes AFTER the burn, so
/// the refused signature is spent (a duplicate once resumed); under reduce-only both are accepted
/// and take effect — the leverage RISES (3x → 4x → 5x, the tier table opened to 10x first: an
/// isolated position may only raise it) and the margin type switches.
#[test]
fn signed_leverage_and_margin_type_are_refused_when_halted_and_then_spent() {
    let (mut ctx, sk) = gates_fixture();
    allow_leverage(&mut ctx, 10);
    for (salt, (m, g)) in [(0u64, (2u8, 0u8)), (1, (0, 2))] {
        let case = format!("market {m}, global {g}");
        set_pair(&mut ctx, m, g);
        let lev = signed_leverage(&ctx, &sk, RECV - salt, 4);
        refused_after_the_burn(&mut ctx, &lev.input, &lev.hash, LEVERAGE_HALTED, &case);
        let mt_code = other_margin_type(&mut ctx);
        let mt = signed_margin_type(&ctx, &sk, mt_code, RECV - salt);
        refused_after_the_burn(&mut ctx, &mt.input, &mt.hash, MARGIN_TYPE_HALTED, &case);
        set_pair(&mut ctx, 0, 0);
        refused(
            &mut ctx,
            KEEPER,
            &lev.input,
            "setLeverageSigned: duplicate signature (already submitted)",
            &case,
        );
        refused(
            &mut ctx,
            KEEPER,
            &mt.input,
            "setMarginTypeSigned: duplicate signature (already submitted)",
            &case,
        );
    }
    assert_eq!(position(&mut ctx, ALICE).leverage, 3, "the refused signatures moved nothing");
    for (salt, new, (m, g)) in [(10u64, 4u64, (1u8, 0u8)), (11, 5, (0, 1))] {
        set_pair(&mut ctx, m, g);
        let lev = signed_leverage(&ctx, &sk, RECV - salt, new);
        ok(&mut ctx, KEEPER, &lev.input);
        assert_eq!(position(&mut ctx, ALICE).leverage, new, "market {m}, global {g}: raised");
        let mt_code = other_margin_type(&mut ctx);
        let mt = signed_margin_type(&ctx, &sk, mt_code, RECV - salt);
        ok(&mut ctx, KEEPER, &mt.input);
        assert_ne!(other_margin_type(&mut ctx), mt_code, "market {m}, global {g}: switched");
    }
}

/// `liquidate` of a position BELOW maintenance: refused on a halted market — the position stays
/// whole — and carried out as normal once the market is reduce-only.
#[test]
fn liquidate_is_refused_on_a_halted_market_and_runs_under_reduce_only() {
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    seed_position_account(&mut ctx, ALICE, QTY, -ENTRY_VALUE, MARGIN, 5, USER_WALLET as i64);
    seed_absorbing_short(&mut ctx, 1);
    // $100 -> $85: below maintenance, still solvent. Written directly, so no sweep ran.
    storage::save_mark_price(&mut ctx, MARKET_ID, 8_500).unwrap();
    let input = liquidateCall { user: ALICE, marketId: MARKET_ID }.abi_encode();
    for (status_input, case) in [
        (setMarketStatusCall { marketId: MARKET_ID, status: 2 }.abi_encode(), "market halted"),
        (setGlobalStatusCall { status: 2 }.abi_encode(), "global halt"),
    ] {
        ok(&mut ctx, ADMIN, &status_input);
        refused(&mut ctx, KEEPER, &input, LIQUIDATE_HALTED, case);
        assert_eq!(position(&mut ctx, ALICE).amount, QTY, "[{case}] untouched");
        ok(&mut ctx, ADMIN, &setMarketStatusCall { marketId: MARKET_ID, status: 0 }.abi_encode());
        ok(&mut ctx, ADMIN, &setGlobalStatusCall { status: 0 }.abi_encode());
    }
    ok(&mut ctx, ADMIN, &setMarketStatusCall { marketId: MARKET_ID, status: 1 }.abi_encode());
    ok(&mut ctx, KEEPER, &input);
    assert_eq!(position(&mut ctx, ALICE).amount, 0, "liquidated under reduce-only");
}

// ── the withdrawal pause, and what no switch touches ─────────────────────────────────────────

/// `vaultWithdraw(ALICE, amount)`, as the test vault sends it.
fn withdraw_input(amount: u64) -> Vec<u8> {
    vault_withdraw_input(ALICE, amount)
}

/// `vaultDeposit(ALICE, amount)`, as the test vault sends it.
fn deposit_input(amount: u64) -> Vec<u8> {
    vault_deposit_input(ALICE, amount)
}

/// The pause refuses `vaultWithdraw` — write-clean, ALICE's spot balance unmoved — and nothing
/// else: vault deposits, both transfers, `internalTransfer` and trading run while it is on. No
/// trading status refuses a withdrawal: under a global halt with the pause off, it goes through.
#[test]
fn the_withdrawal_pause_refuses_withdraw_and_nothing_else() {
    let (mut ctx, _) = gates_fixture();
    install_test_vault(&mut ctx);
    ok(&mut ctx, TEST_VAULT, &deposit_input(5_000_000));
    let sub = createSubAccountCall::abi_decode_returns(&ok(
        &mut ctx,
        ALICE,
        &createSubAccountCall { name: "gates".to_string() }.abi_encode(),
    ))
    .unwrap();

    ok(&mut ctx, GUARDIAN, &setWithdrawalsPausedCall { paused: true }.abi_encode());
    let spot = |ctx: &mut TestCtx| -> U256 {
        storage::load_account(ctx, ALICE).unwrap().usdc_balance.clone().into()
    };
    let before = spot(&mut ctx);
    refused(&mut ctx, TEST_VAULT, &withdraw_input(1_000_000), WITHDRAW_PAUSED, "paused");
    // Even an amount the spot balance does not hold: the pause answers first.
    refused(&mut ctx, TEST_VAULT, &withdraw_input(u64::MAX), WITHDRAW_PAUSED, "paused, overdrawn");
    assert_eq!(spot(&mut ctx), before, "a refused withdrawal moved the spot balance");

    ok(&mut ctx, TEST_VAULT, &deposit_input(1_000_000));
    ok(&mut ctx, ALICE, &transferToPerpCall { amount: 1_000_000 }.abi_encode());
    ok(&mut ctx, ALICE, &transferFromPerpCall { amount: 1_000_000 }.abi_encode());
    ok(
        &mut ctx,
        ALICE,
        &internalTransferCall { to: sub, fromWallet: 0, toWallet: 0, amount: 1_000_000 }
            .abi_encode(),
    );
    let id = order_id(&ok(&mut ctx, ALICE, &order_input(MARKET_ID, BUY, BID, 0)));
    ok(&mut ctx, ALICE, &cancel_input(id));

    ok(&mut ctx, ADMIN, &setWithdrawalsPausedCall { paused: false }.abi_encode());
    let held = spot(&mut ctx);
    ok(&mut ctx, TEST_VAULT, &withdraw_input(1_000_000));
    assert_eq!(spot(&mut ctx), held - U256::from(1_000_000u64), "withdrawn");

    // A global halt does not stop a withdrawal; the pause does, whatever the status.
    ok(&mut ctx, GUARDIAN, &setGlobalStatusCall { status: 2 }.abi_encode());
    ok(&mut ctx, TEST_VAULT, &withdraw_input(1_000_000));
    ok(&mut ctx, GUARDIAN, &setWithdrawalsPausedCall { paused: true }.abi_encode());
    refused(&mut ctx, TEST_VAULT, &withdraw_input(1_000_000), WITHDRAW_PAUSED, "halted and paused");
}

/// Spec §4's unaffected list, with EVERY switch thrown (global halt, market halt, withdrawals
/// paused): `vaultDeposit`, `transferToPerp`, `transferFromPerp`, `internalTransfer`,
/// `createSubAccount`, `registerApiKey`, `revokeApiKey`, `addPositionMargin` and the views all
/// succeed.
#[test]
fn the_unaffected_selectors_run_with_every_switch_thrown() {
    let (mut ctx, _) = gates_fixture();
    install_test_vault(&mut ctx);
    ok(&mut ctx, TEST_VAULT, &deposit_input(5_000_000));
    set_pair(&mut ctx, 2, 2);
    ok(&mut ctx, GUARDIAN, &setWithdrawalsPausedCall { paused: true }.abi_encode());

    ok(&mut ctx, TEST_VAULT, &deposit_input(1_000_000));
    ok(&mut ctx, ALICE, &transferToPerpCall { amount: 1_000_000 }.abi_encode());
    ok(&mut ctx, ALICE, &transferFromPerpCall { amount: 1_000_000 }.abi_encode());
    let sub = createSubAccountCall::abi_decode_returns(&ok(
        &mut ctx,
        ALICE,
        &createSubAccountCall { name: "halted".to_string() }.abi_encode(),
    ))
    .unwrap();
    ok(
        &mut ctx,
        ALICE,
        &internalTransferCall { to: sub, fromWallet: 0, toWallet: 1, amount: 1_000_000 }
            .abi_encode(),
    );
    ok(
        &mut ctx,
        ALICE,
        &registerApiKeyCall { keyId: 9, pubkey: FixedBytes([0x11; 32]), expiry: 0 }.abi_encode(),
    );
    ok(&mut ctx, ALICE, &revokeApiKeyCall { keyId: 9 }.abi_encode());
    ok(
        &mut ctx,
        ALICE,
        &addPositionMarginCall { marketId: MARKET_ID, amount: 1_000_000 }.abi_encode(),
    );
    for input in [
        getMarketCall { marketId: MARKET_ID }.abi_encode(),
        getPositionCall { user: ALICE, marketId: MARKET_ID }.abi_encode(),
        getTradingStatusCall { marketId: MARKET_ID }.abi_encode(),
    ] {
        let out = run_perp_dex_call(&input, ROLE_GAS, ALICE, U256::ZERO, true, &mut ctx).unwrap();
        assert!(!out.reverted, "a view reverted: {}", reason(&out));
    }
}

/// `asSubAccount` applies the rule of the call it wraps: a sub-account's order on a halted market
/// is `placeOrder: market halted`, and a plain one on a reduce-only market is refused as
/// reduce-only — the same strings, write-clean.
#[test]
fn as_sub_account_applies_the_wrapped_calls_gate() {
    let (mut ctx, _) = gates_fixture();
    let sub = createSubAccountCall::abi_decode_returns(&ok(
        &mut ctx,
        ALICE,
        &createSubAccountCall { name: "sub".to_string() }.abi_encode(),
    ))
    .unwrap();
    let wrapped = asSubAccountCall {
        subAccount: sub,
        data: order_input(MARKET_ID, BUY, BID, 0).into(),
    }
    .abi_encode();
    set_pair(&mut ctx, 0, 2);
    refused(&mut ctx, ALICE, &wrapped, HALTED, "global halt");
    set_pair(&mut ctx, 1, 0);
    refused(&mut ctx, ALICE, &wrapped, REDUCE_ONLY, "market reduce-only");
}
