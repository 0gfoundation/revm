//! **v44 V4 — the per-market minimum order notional** (`docs/perpdex-v44-spec.md` v0.3, Q24–Q32,
//! §5.6, §6.6, §7.2 V4), through the full call shell, modelled on `freeze_fee_spec`.
//!
//! * A NEW order WITHOUT the reduce-only flag is refused `placeOrder: notional below minimum`
//!   (batch reason 37) when `calc_value(p_ref, quantity) < min_notional`, inclusive at the minimum,
//!   on every placement entrypoint. `p_ref` (Q27) is the LESS aggressive of the limit and the mark
//!   — a buy limit at `min(price, mark)`, a sell limit at `max(price, mark)`, a market order at the
//!   mark — capped at `maxPrice`.
//! * Reduce-only is exempt by its flag (Q28), so every fired conditional passes; liquidation closes
//!   never meet the check. Checked once, on the whole submitted quantity (Q29): a remainder or a
//!   resting order is never re-checked, and a change of the minimum touches neither (Q32).
//! * It is validation's LAST step (Q30): reason 21 before 37, and 37 before 35.
//! * `setMarketMinNotional` / `getMarketMinNotional` (Q25, Q26): `addMarket` stores 10 USDC.
//!
//! The market: base 2 / price 2 decimals, tick 1, step 1, so `q` steps (0.01 units each) at a price
//! of `p` cents are worth `calc_value(p, q) = p · q · 100` micro-USDC: 10 steps at $100 are exactly
//! the 10 USDC minimum, and 9 steps (or 10 at $99.99) are one step below it.

use alloy_sol_types::{SolCall, SolEvent};
use context::{BlockEnv, CfgEnv, Context, ContextTr, Journal, JournalTr, TxEnv};
use database::InMemoryDB;
use ed25519_dalek::{Signer, SigningKey};
use primitives::{address, hardfork::SpecId, keccak256, Address, FixedBytes, U256};

use crate::batch::{PerpBatchReason, BATCH_STATUS_RECORD_LEN};
use crate::call::PerpOutput;
use crate::host::PerpHost;
use crate::interface::IPerpDex::{
    addMarketCall, asSubAccountCall, batchPlaceOrdersCall, batchPlaceOrdersSignedCall,
    createSubAccountCall, drainDeferredWorkCall, getMarketMinNotionalCall, placeAlgoOrderCall,
    placeOrderCall, placeOrderSignedCall, registerApiKeyCall, setLeverageCall,
    setMarginTypeCall, setMarketMinNotionalCall, updateIndexPriceCall, updateMarketCall,
    AlgoOrderTriggered, CrossLiquidationStarted, Liquidation, MarketMinNotionalUpdated,
    OrderPlaced, PlaceItem, Trade,
};
use crate::math::{DEFAULT_MIN_NOTIONAL, MAX_MIN_NOTIONAL};
use crate::types::{
    derive_sub_account, AccountUpdateReason, MarginTiers, Market, PerpPosition,
    LIQ_FLAG_IN_LIQUIDATION,
};
use crate::{run_perp_dex_call, storage, PERP_DEX_ADDRESS};

type TestCtx = Context<BlockEnv, TxEnv, CfgEnv, InMemoryDB, Journal<InMemoryDB>, ()>;

const ALICE: Address = address!("1111111111111111111111111111111111111111");
const BOB: Address = address!("2222222222222222222222222222222222222222");
const CAROL: Address = address!("3333333333333333333333333333333333333333");
const DAVE: Address = address!("4444444444444444444444444444444444444444");
const ADMIN: Address = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
const MANAGER: Address = address!("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
const STRANGER: Address = address!("cccccccccccccccccccccccccccccccccccccccc");
const MARKET_ID: u64 = 1;
/// A second market whose `maxQuantity` is 3 steps, for closePosition tranches.
const SMALL_MAX: u64 = 2;
const fn px(cents: u64) -> u64 {
    cents
}
/// $100.00 at price_decimals 2.
const MARK: u64 = px(10_000);
const WALLET: i64 = 1_000_000_000_000_000;
const GAS: u64 = 30_000_000;
/// 10 USDC.
const MIN: u64 = DEFAULT_MIN_NOTIONAL;

const BUY: u8 = 0;
const SELL: u8 = 1;
const LIMIT: u8 = 0;
const MKT: u8 = 1;
const GTC: u8 = 0;
const IOC: u8 = 1;
const FOK: u8 = 2;
const POST_ONLY: u8 = 3;
const RO: u8 = 0b01;
const CLOSE_POSITION: u8 = 0b10;
const STOP: u8 = 0;
const STOP_MARKET: u8 = 1;
const TAKE_PROFIT: u8 = 2;
const TRAILING_STOP_MARKET: u8 = 4;

const SIGNED_TS: u64 = 1; // == the default test block's timestamp
const SIGNED_RECV: u64 = 60;

const E_MIN: &str = "placeOrder: notional below minimum";
const E_NOT_ROLE: &str = "not authorised: caller is not admin or market manager";
const E_NO_ADMIN: &str = "not authorised: admin not initialised";
const E_SET_MAX: &str = "setMarketMinNotional: minNotional exceeds 100000 USDC";
const E_SET_UNKNOWN: &str = "setMarketMinNotional: unknown market";
const E_GET_UNKNOWN: &str = "getMarketMinNotional: unknown market";

// ── Fixture ──────────────────────────────────────────────────────────────────────────────────

fn make_ctx() -> TestCtx {
    crate::margin::margin_type::test_gate::isolated_by_default();
    let mut ctx: TestCtx = Context::new(InMemoryDB::default(), SpecId::CANCUN);
    for a in [PERP_DEX_ADDRESS, ALICE, BOB, CAROL, DAVE, ADMIN, MANAGER, STRANGER] {
        JournalTr::load_account(ctx.journal_mut(), a).unwrap();
    }
    ctx
}

fn market(id: u64, max_quantity: u64) -> Market {
    Market {
        market_id: id,
        base_decimals: 2,
        price_decimals: 2,
        tick_size: 1,
        step_size: 1,
        min_quantity: 1,
        max_quantity,
        max_price: px(10_000_000),
        price_update_interval: 15,
        status: 0,
        funding_interval: 0,
        interest_rate: 0,
        liquidation_fee_rate_bps: 0,
        // The default ±10%.
        price_band_bps: 0,
        mark_price: MARK,
        tiers: MarginTiers::default(),
        basis_mode: 0,
        deferred_work: 0,
        cumulative_funding_index: 0,
        maker_fee_ppm: 0,
        taker_fee_ppm: 0,
        // What `addMarket` stores.
        min_notional: MIN,
        mark_ts: 0,
    }
}

/// The admin (also the oracle), MANAGER as market manager, market 1 at a $100 mark with the
/// 10 USDC minimum, and a $1e9 perp wallet for ALICE, BOB, CAROL and DAVE (isolated by default).
/// Incidental logs discarded.
fn fresh() -> TestCtx {
    let mut ctx = make_ctx();
    storage::save_admin(&mut ctx, ADMIN).unwrap();
    // Oracle-only price pushes (v44 V2b): the admin is this fixture's oracle too.
    storage::save_oracle(&mut ctx, ADMIN).unwrap();
    storage::save_market_manager(&mut ctx, MANAGER).unwrap();
    crate::tests::save_live_market(&mut ctx, &market(MARKET_ID, 1_000_000)).unwrap();
    for u in [ALICE, BOB, CAROL, DAVE] {
        set_wallet(&mut ctx, u, WALLET);
    }
    let _ = take_logs(&mut ctx);
    ctx
}

fn set_wallet(ctx: &mut TestCtx, user: Address, perp: i64) {
    storage::mutate_account(ctx, user, |a| a.perp_wallet_balance = i128::from(perp)).unwrap();
}

/// Seeds `user` with `amount` steps in market `m`, entered at the $100 mark, off-book.
fn seed_pos(ctx: &mut TestCtx, user: Address, m: u64, amount: i64, leverage: u64) {
    let value = crate::math::calc_value_i64(MARK, amount, 2, 2).unwrap();
    storage::save_position(
        ctx,
        user,
        m,
        &PerpPosition {
            amount,
            v_quote_balance: -value,
            margin: value.abs() / leverage as i64,
            leverage,
            ..crate::margin::margin_type::never_set_position()
        },
        AccountUpdateReason::Adjustment,
    )
    .unwrap();
    let _ = take_logs(ctx);
}

fn position(ctx: &mut TestCtx, user: Address, m: u64) -> i64 {
    storage::load_position(ctx, user, m).unwrap().amount
}

fn min_notional(ctx: &mut TestCtx, m: u64) -> u64 {
    storage::load_market(ctx, m).unwrap().unwrap().min_notional
}

// ── Shell helpers ────────────────────────────────────────────────────────────────────────────

fn take_logs(ctx: &mut TestCtx) -> Vec<primitives::Log> {
    JournalTr::take_logs(ctx.journal_mut())
}

fn revert_reason(out: &PerpOutput) -> String {
    crate::tests::test_vault::reason(out)
}

fn call(ctx: &mut TestCtx, caller: Address, input: &[u8], is_static: bool) -> PerpOutput {
    run_perp_dex_call(input, GAS, caller, U256::ZERO, is_static, ctx).expect("no hard failure")
}

/// One SUCCESSFUL shell call; returns the output and exactly this call's logs.
fn ok(ctx: &mut TestCtx, caller: Address, input: &[u8]) -> (PerpOutput, Vec<primitives::Log>) {
    let _ = take_logs(ctx);
    let out = call(ctx, caller, input, false);
    assert!(!out.reverted, "unexpected revert: {}", revert_reason(&out));
    (out, take_logs(ctx))
}

/// A REJECTED shell call: the exact reason, no perp write (the order nonce included), no log.
fn rejected(ctx: &mut TestCtx, caller: Address, input: &[u8], expect: &str) {
    let _ = take_logs(ctx);
    let writes = ctx.perp_write_count();
    let nonce = storage::load_user_nonce(ctx, caller).unwrap();
    let out = call(ctx, caller, input, false);
    assert!(out.reverted, "expected the revert `{expect}`, but the call SUCCEEDED");
    assert_eq!(revert_reason(&out), expect);
    assert_eq!(ctx.perp_write_count(), writes, "[{expect}] the rejected call wrote perp state");
    assert!(take_logs(ctx).is_empty(), "[{expect}] the rejected call logged");
    assert_eq!(storage::load_user_nonce(ctx, caller).unwrap(), nonce, "[{expect}] nonce advanced");
}

fn evs<E: SolEvent>(logs: &[primitives::Log]) -> Vec<E> {
    logs.iter()
        .filter(|log| log.data.topics().first() == Some(&E::SIGNATURE_HASH))
        .map(|log| E::decode_raw_log(log.data.topics(), &log.data.data).unwrap())
        .collect()
}

fn order_in(m: u64, side: u8, price: u64, qty: u64, order_type: u8, tif: u8, flags: u8) -> Vec<u8> {
    placeOrderCall {
        marketId: m,
        side,
        price,
        quantity: qty,
        orderType: order_type,
        tif,
        clientOrderId: FixedBytes::default(),
        flags,
    }
    .abi_encode()
}

fn limit(side: u8, price: u64, qty: u64, tif: u8) -> Vec<u8> {
    order_in(MARKET_ID, side, price, qty, LIMIT, tif, 0)
}

fn market_order(side: u8, qty: u64) -> Vec<u8> {
    order_in(MARKET_ID, side, 0, qty, MKT, GTC, 0)
}

/// A resting GTC that crossed nothing.
fn rest(ctx: &mut TestCtx, user: Address, m: u64, side: u8, price: u64, qty: u64, flags: u8) {
    let (_, logs) = ok(ctx, user, &order_in(m, side, price, qty, LIMIT, GTC, flags));
    assert!(evs::<Trade>(&logs).is_empty(), "{user} {side}@{price} traded while resting");
}

/// `(taker, maker, quantity)` of each `Trade`.
fn fills(logs: &[primitives::Log]) -> Vec<(Address, Address, u64)> {
    evs::<Trade>(logs).iter().map(|t| (t.taker, t.maker, t.quantity)).collect()
}

fn set_min(m: u64, value: u64) -> Vec<u8> {
    setMarketMinNotionalCall { marketId: m, minNotional: value }.abi_encode()
}

/// `getMarketMinNotional(m)` through a static call; always the 5_000 scalar-getter tier.
fn get_min(ctx: &mut TestCtx, m: u64) -> Result<u64, String> {
    let out = call(ctx, STRANGER, &getMarketMinNotionalCall { marketId: m }.abi_encode(), true);
    assert_eq!(out.gas_used, 5_000, "the scalar-getter tier");
    if out.reverted {
        return Err(revert_reason(&out));
    }
    Ok(getMarketMinNotionalCall::abi_decode_returns(&out.bytes).unwrap())
}

/// The oracle publishes `index` for `m` at `ts` (the block clock moved up to it). The last traded
/// price is cleared first, so the contract-price leg of the median is the index.
fn tick(ctx: &mut TestCtx, m: u64, index: u64, ts: u64) -> Vec<primitives::Log> {
    if U256::from(ts) > ctx.block.timestamp {
        ctx.block.timestamp = U256::from(ts);
    }
    storage::save_last_traded_price(ctx, m, 0).unwrap();
    let input = updateIndexPriceCall { marketId: m, indexPrice: index, timestamp: ts }.abi_encode();
    ok(ctx, ADMIN, &input).1
}

fn mark(ctx: &mut TestCtx, m: u64) -> u64 {
    storage::load_mark_price(ctx, m).unwrap()
}

/// The `(tag, reason)` of each 34-byte record of a batch's `statuses`.
fn statuses(out: &PerpOutput) -> Vec<(u8, u8)> {
    let blob = batchPlaceOrdersCall::abi_decode_returns(&out.bytes).unwrap();
    assert_eq!(blob.len() % BATCH_STATUS_RECORD_LEN, 0);
    blob.chunks(BATCH_STATUS_RECORD_LEN).map(|r| (r[0], r[33])).collect()
}

fn item(side: u8, price: u64, qty: u64, order_type: u8, flags: u8) -> PlaceItem {
    PlaceItem {
        marketId: MARKET_ID,
        side,
        price,
        quantity: qty,
        orderType: order_type,
        tif: GTC,
        clientOrderId: FixedBytes::default(),
        flags,
    }
}

// ── Signing (messages rebuilt from the ABI docs) ─────────────────────────────────────────────

fn key() -> SigningKey {
    SigningKey::from_bytes(&[9u8; 32])
}

fn register_alice_key(ctx: &mut TestCtx) {
    let input = registerApiKeyCall {
        keyId: 1,
        pubkey: key().verifying_key().to_bytes().into(),
        expiry: 0,
    };
    ok(ctx, ALICE, &input.abi_encode());
}

/// `placeOrderSigned` for ALICE (105-byte message), with its order id (= the signature's hash).
fn signed_place(ctx: &mut TestCtx, side: u8, price: u64, qty: u64, tif: u8) -> (Vec<u8>, [u8; 32]) {
    let mut msg = Vec::new();
    msg.extend_from_slice(b"perpdex_v1_order");
    msg.extend_from_slice(&ctx.chain_id().to_be_bytes());
    msg.extend_from_slice(ALICE.as_slice());
    msg.extend_from_slice(&MARKET_ID.to_be_bytes());
    msg.push(side);
    msg.extend_from_slice(&price.to_be_bytes());
    msg.extend_from_slice(&qty.to_be_bytes());
    msg.extend_from_slice(&[LIMIT, tif]);
    msg.extend_from_slice(&[0u8; 16]);
    msg.extend_from_slice(&SIGNED_TS.to_be_bytes());
    msg.extend_from_slice(&SIGNED_RECV.to_be_bytes());
    msg.extend_from_slice(&[1, 0]); // keyId, flags
    assert_eq!(msg.len(), 105);
    let sig = key().sign(&msg).to_bytes();
    let input = placeOrderSignedCall {
        account: ALICE,
        marketId: MARKET_ID,
        side,
        price,
        quantity: qty,
        orderType: LIMIT,
        tif,
        clientOrderId: FixedBytes::default(),
        timestamp: SIGNED_TS,
        recvWindow: SIGNED_RECV,
        keyId: 1,
        flags: 0,
        signature: sig.to_vec().into(),
    };
    (input.abi_encode(), keccak256(sig).0)
}

/// `batchPlaceOrdersSigned` for ALICE.
fn signed_batch(ctx: &mut TestCtx, items: Vec<PlaceItem>) -> Vec<u8> {
    let mut msg = Vec::new();
    msg.extend_from_slice(b"perpdex_v1_batch_order");
    msg.extend_from_slice(&ctx.chain_id().to_be_bytes());
    msg.extend_from_slice(ALICE.as_slice());
    msg.push(1); // keyId
    msg.extend_from_slice(&SIGNED_TS.to_be_bytes());
    msg.extend_from_slice(&SIGNED_RECV.to_be_bytes());
    msg.extend_from_slice(&(items.len() as u32).to_be_bytes());
    for o in &items {
        msg.extend_from_slice(&o.marketId.to_be_bytes());
        msg.push(o.side);
        msg.extend_from_slice(&o.price.to_be_bytes());
        msg.extend_from_slice(&o.quantity.to_be_bytes());
        msg.push(o.orderType);
        msg.push(o.tif);
        msg.extend_from_slice(&o.clientOrderId.0);
        msg.push(o.flags);
    }
    let sig = key().sign(&msg).to_bytes();
    batchPlaceOrdersSignedCall {
        account: ALICE,
        keyId: 1,
        timestamp: SIGNED_TS,
        recvWindow: SIGNED_RECV,
        orders: items,
        signature: sig.to_vec().into(),
    }
    .abi_encode()
}

/// `placeAlgoOrder` for a conditional of `kind`.
#[allow(clippy::too_many_arguments)]
fn algo(m: u64, side: u8, kind: u8, trigger: u64, price: u64, qty: u64, flags: u8) -> Vec<u8> {
    placeAlgoOrderCall {
        algoType: 0,
        marketId: m,
        side,
        orderType: kind,
        triggerPrice: trigger,
        price,
        quantity: qty,
        tif: 0,
        workingType: 0,
        clientAlgoId: FixedBytes::default(),
        flags,
    }
    .abi_encode()
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// The check
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// §7.2 V4 item 1: 10 steps at $100 are exactly 10 USDC and pass (inclusive); one step below —
/// 9 steps, or 10 at $99.99 — is refused with the exact text, writing nothing, logging nothing and
/// not advancing the order nonce.
#[test]
fn at_the_minimum_an_order_passes_and_one_step_below_it_is_refused_write_free() {
    let mut ctx = fresh();
    assert_eq!(crate::math::calc_value(MARK, 10, 2, 2).unwrap(), MIN, "the fixture's arithmetic");
    rejected(&mut ctx, ALICE, &limit(BUY, MARK, 9, GTC), E_MIN);
    rejected(&mut ctx, ALICE, &limit(BUY, MARK - 1, 10, GTC), E_MIN);
    rejected(&mut ctx, ALICE, &limit(SELL, MARK, 9, GTC), E_MIN);
    let (_, logs) = ok(&mut ctx, ALICE, &limit(BUY, MARK, 10, GTC));
    assert_eq!(evs::<OrderPlaced>(&logs).len(), 1, "accepted at exactly the minimum");
    let (_, logs) = ok(&mut ctx, BOB, &limit(SELL, MARK + 1, 10, GTC));
    assert_eq!(evs::<OrderPlaced>(&logs).len(), 1);
    assert_eq!(storage::load_user_nonce(&mut ctx, ALICE).unwrap(), 1, "only the accepted order");
}

/// Item 2 (Q28): reduce-only is exempt by its FLAG — a one-step ($1) reduce-only market sell and
/// reduce-only limit sell are accepted — while the same orders WITHOUT the flag are refused, even
/// though they would only close.
#[test]
fn reduce_only_orders_are_exempt_and_a_plain_closing_order_is_not() {
    let mut ctx = fresh();
    seed_pos(&mut ctx, ALICE, MARKET_ID, 1, 1);
    rest(&mut ctx, BOB, MARKET_ID, BUY, px(9_900), 20, 0);
    // A market sell of the whole $1 position: refused plain, accepted reduce-only.
    rejected(&mut ctx, ALICE, &market_order(SELL, 1), E_MIN);
    let (_, logs) = ok(&mut ctx, ALICE, &order_in(MARKET_ID, SELL, 0, 1, MKT, GTC, RO));
    assert_eq!(fills(&logs), vec![(ALICE, BOB, 1)]);
    assert_eq!(position(&mut ctx, ALICE, MARKET_ID), 0);
    // A resting limit sell: refused plain, accepted reduce-only.
    seed_pos(&mut ctx, ALICE, MARKET_ID, 1, 1);
    rejected(&mut ctx, ALICE, &limit(SELL, px(10_100), 1, GTC), E_MIN);
    rest(&mut ctx, ALICE, MARKET_ID, SELL, px(10_100), 1, RO);
    let asks = storage::load_sell_orders(&mut ctx, ALICE, MARKET_ID).unwrap();
    assert_eq!(asks.iter().map(|e| (e.price, e.amount)).collect::<Vec<_>>(), vec![(10_100, 1)]);
}

/// Item 3 (Q27): a MARKET order is valued at the mark — its ABI price is ignored — so an oracle
/// move flips the verdict both ways.
#[test]
fn a_market_order_is_valued_at_the_mark_and_an_oracle_move_flips_the_verdict() {
    let mut ctx = fresh();
    rejected(&mut ctx, ALICE, &market_order(BUY, 9), E_MIN);
    // A market order's price field is not its valuation, whatever it carries.
    rejected(&mut ctx, ALICE, &order_in(MARKET_ID, BUY, px(10_000_000), 9, MKT, GTC, 0), E_MIN);
    ok(&mut ctx, ALICE, &market_order(BUY, 10));
    ok(&mut ctx, ALICE, &market_order(SELL, 10));

    tick(&mut ctx, MARKET_ID, px(9_000), 15);
    assert_eq!(mark(&mut ctx, MARKET_ID), px(9_000));
    // 10 steps are $9 now: the same order is refused; 12 ($10.80) pass.
    rejected(&mut ctx, ALICE, &market_order(BUY, 10), E_MIN);
    rejected(&mut ctx, ALICE, &market_order(SELL, 11), E_MIN);
    ok(&mut ctx, ALICE, &market_order(SELL, 12));

    tick(&mut ctx, MARKET_ID, px(11_200), 30);
    assert_eq!(mark(&mut ctx, MARKET_ID), px(11_200));
    // 9 steps are $10.08 now: accepted.
    ok(&mut ctx, ALICE, &market_order(BUY, 9));
    ok(&mut ctx, ALICE, &market_order(SELL, 9));
}

/// Item 4 (Q27): the valuation table on both sides at a $100 mark — a passive order at its limit,
/// an aggressive one at the mark — including the buy whose LIMIT would pass but whose mark fails,
/// and the sell whose limit would fail but whose mark passes. Each row on a fresh market.
#[test]
fn the_q27_valuation_table_on_both_sides() {
    // (side, limit, steps, tif, accepted, why)
    let rows: [(u8, u64, u64, u8, bool, &str); 10] = [
        (BUY, 12_000, 9, IOC, false, "aggressive buy at the mark: $9.00 (its limit: $10.80)"),
        (BUY, 12_000, 10, IOC, true, "aggressive buy at the mark: $10.00"),
        (BUY, 10_000, 10, IOC, true, "at the mark: $10.00, inclusive"),
        (BUY, 9_500, 10, GTC, false, "passive buy at its limit: $9.50"),
        (BUY, 9_500, 11, GTC, true, "passive buy at its limit: $10.45"),
        (SELL, 9_000, 9, IOC, false, "aggressive sell at the mark: $9.00"),
        (SELL, 9_000, 10, IOC, true, "aggressive sell at the mark: $10.00 (its limit: $9.00)"),
        (SELL, 10_000, 9, GTC, false, "at the mark: $9.00"),
        (SELL, 10_500, 9, GTC, false, "passive sell at its limit: $9.45"),
        (SELL, 10_500, 10, GTC, true, "passive sell at its limit: $10.50"),
    ];
    for (side, price, qty, tif, accepted, why) in rows {
        let mut ctx = fresh();
        let input = limit(side, px(price), qty, tif);
        if accepted {
            let out = call(&mut ctx, ALICE, &input, false);
            assert!(!out.reverted, "{why}: {}", revert_reason(&out));
        } else {
            rejected(&mut ctx, ALICE, &input, E_MIN);
        }
    }
}

/// Item 5 (Q27): in the window after `updateMarket` lowered `maxPrice` under the stored mark, an
/// order is valued at `maxPrice`, not at the mark — a market buy and an aggressive sell alike.
/// (`updateMarket` keeps the minimum.)
#[test]
fn after_max_price_is_lowered_under_the_mark_an_order_is_valued_at_max_price() {
    let mut ctx = fresh();
    let update = updateMarketCall {
        marketId: MARKET_ID,
        tickSize: 1,
        stepSize: 1,
        minQuantity: 1,
        maxQuantity: 1_000_000,
        maxPrice: px(5_000),
        priceUpdateInterval: 15,
        fundingInterval: 0,
        interestRate: 0,
        liquidationFeeRateBps: 0,
        priceBandBps: 0,
    };
    ok(&mut ctx, MANAGER, &update.abi_encode());
    assert_eq!(mark(&mut ctx, MARKET_ID), MARK, "the stored mark is above the new maxPrice");
    assert_eq!(min_notional(&mut ctx, MARKET_ID), MIN, "updateMarket kept the minimum");
    // At the $100 mark 19 steps would be $19; at the $50 cap they are $9.50.
    rejected(&mut ctx, ALICE, &market_order(BUY, 19), E_MIN);
    ok(&mut ctx, ALICE, &market_order(BUY, 20));
    rejected(&mut ctx, ALICE, &limit(SELL, px(4_000), 19, IOC), E_MIN);
    ok(&mut ctx, ALICE, &limit(SELL, px(4_000), 20, IOC));
}

/// Item 6: every time in force is checked — GTC, IOC, FOK and PostOnly each refuse 9 steps at $100
/// and accept 10 (the FOK against a resting ask that fills it).
#[test]
fn every_time_in_force_is_checked() {
    for tif in [GTC, IOC, FOK, POST_ONLY] {
        let mut ctx = fresh();
        if tif == FOK {
            rest(&mut ctx, BOB, MARKET_ID, SELL, MARK, 10, 0);
        }
        rejected(&mut ctx, ALICE, &limit(BUY, MARK, 9, tif), E_MIN);
        let (_, logs) = ok(&mut ctx, ALICE, &limit(BUY, MARK, 10, tif));
        if tif == FOK {
            assert_eq!(fills(&logs), vec![(ALICE, BOB, 10)], "the FOK filled");
        }
    }
}

/// Item 7 (§6.6): a signed order is refused AFTER its signature is burned — the burn (sticky
/// replay-guard writes) is the call's only write, there is no log and no order — so resubmitting
/// it is a duplicate. A signed order at the minimum is accepted.
#[test]
fn a_signed_order_is_refused_after_the_burn_and_its_resubmission_is_a_duplicate() {
    let mut ctx = fresh();
    register_alice_key(&mut ctx);
    let (input, id) = signed_place(&mut ctx, BUY, MARK, 9, GTC);
    let _ = take_logs(&mut ctx);
    let (writes, sticky) = (ctx.perp_write_count(), ctx.perp_sticky_write_count());
    let out = call(&mut ctx, BOB, &input, false);
    assert!(out.reverted);
    assert_eq!(revert_reason(&out), E_MIN, "the same text as the direct path");
    let (dw, ds) = (ctx.perp_write_count() - writes, ctx.perp_sticky_write_count() - sticky);
    assert!(ds > 0 && dw == ds, "only the burn: {dw} writes, {ds} sticky");
    assert!(take_logs(&mut ctx).is_empty());
    assert!(storage::is_signature_seen(&mut ctx, &id).unwrap(), "the signature is spent");
    assert!(storage::load_order(&mut ctx, &id).unwrap().is_none(), "and no order exists");
    let out = call(&mut ctx, BOB, &input, false);
    assert_eq!(revert_reason(&out), "placeOrderSigned: duplicate signature (already submitted)");

    let (input, id) = signed_place(&mut ctx, BUY, MARK, 10, GTC);
    ok(&mut ctx, BOB, &input);
    assert!(storage::load_order(&mut ctx, &id).unwrap().is_some(), "rests at the minimum");
}

/// Item 8: a batch item below the minimum is a tag-0 record with reason 37, write- and log-clean,
/// and the items after it continue — plain and signed. A reduce-only item stays exempt, and every
/// item is valued against the same mark.
#[test]
fn a_batch_item_below_the_minimum_reports_reason_37_and_later_items_continue() {
    for signed in [false, true] {
        let mut ctx = fresh();
        seed_pos(&mut ctx, ALICE, MARKET_ID, 1, 1);
        if signed {
            register_alice_key(&mut ctx);
        }
        let items = vec![
            item(BUY, MARK, 9, LIMIT, 0),
            item(BUY, MARK, 10, LIMIT, 0),
            item(SELL, 0, 9, MKT, 0),
            item(SELL, px(10_500), 1, LIMIT, RO),
            item(SELL, px(10_500), 10, LIMIT, 0),
        ];
        let input = if signed {
            signed_batch(&mut ctx, items)
        } else {
            batchPlaceOrdersCall { orders: items }.abi_encode()
        };
        let (out, logs) = ok(&mut ctx, ALICE, &input);
        let r37 = PerpBatchReason::NotionalBelowMinimum as u8;
        assert_eq!(r37, 37);
        assert_eq!(
            statuses(&out),
            vec![(0, r37), (1, 0), (0, r37), (1, 0), (1, 0)],
            "signed: {signed}"
        );
        assert_eq!(evs::<OrderPlaced>(&logs).len(), 3, "a refused item announces nothing");
    }
}

/// Item 9: a sub-account's placement through `asSubAccount` is checked like any other, and the
/// inner refusal reaches the caller verbatim.
#[test]
fn an_as_sub_account_placement_is_checked_too() {
    let mut ctx = fresh();
    ok(&mut ctx, BOB, &createSubAccountCall { name: "desk".into() }.abi_encode());
    let sub = derive_sub_account(BOB, 0);
    set_wallet(&mut ctx, sub, WALLET);
    let as_sub = |inner: Vec<u8>| asSubAccountCall { subAccount: sub, data: inner.into() }.abi_encode();
    rejected(&mut ctx, BOB, &as_sub(limit(BUY, MARK, 9, GTC)), E_MIN);
    let (_, logs) = ok(&mut ctx, BOB, &as_sub(limit(BUY, MARK, 10, GTC)));
    assert_eq!(evs::<OrderPlaced>(&logs)[0].user, sub);
}

/// Item 10 (Q29): the check is on the SUBMITTED quantity only. A taker's GTC remainder worth $2
/// rests and fills later, and so does a maker's $2.02 remainder.
#[test]
fn a_remainder_below_the_minimum_rests_and_fills() {
    let mut ctx = fresh();
    rest(&mut ctx, BOB, MARKET_ID, SELL, MARK, 10, 0);
    let (_, logs) = ok(&mut ctx, ALICE, &limit(BUY, MARK, 12, GTC));
    assert_eq!(fills(&logs), vec![(ALICE, BOB, 10)]);
    let bids = storage::load_buy_orders(&mut ctx, ALICE, MARKET_ID).unwrap();
    assert_eq!(bids.iter().map(|e| (e.price, e.amount)).collect::<Vec<_>>(), vec![(MARK, 2)]);
    let (_, logs) = ok(&mut ctx, CAROL, &market_order(SELL, 10));
    assert_eq!(fills(&logs), vec![(CAROL, ALICE, 2)], "the $2 remainder filled");

    rest(&mut ctx, BOB, MARKET_ID, SELL, px(10_100), 12, 0);
    let (_, logs) = ok(&mut ctx, DAVE, &market_order(BUY, 10));
    assert_eq!(fills(&logs), vec![(DAVE, BOB, 10)]);
    let asks = storage::load_sell_orders(&mut ctx, BOB, MARKET_ID).unwrap();
    assert_eq!(asks.iter().map(|e| (e.price, e.amount)).collect::<Vec<_>>(), vec![(10_100, 2)]);
    let (_, logs) = ok(&mut ctx, CAROL, &market_order(BUY, 10));
    assert_eq!(fills(&logs), vec![(CAROL, BOB, 2)], "the maker's $2.02 remainder filled");
}

/// Item 11 (Q28): conditionals below the minimum are accepted, and their children — placed
/// reduce-only — pass the check and fill: a STOP_MARKET, a TAKE_PROFIT limit, a closePosition stop
/// and a trailing stop, each closing one step ($1) of ALICE's $2 long.
#[test]
fn fired_conditionals_below_the_minimum_are_accepted_and_their_children_fill() {
    // (conditional, the oracle tick that fires it, the maker's bid, the steps it closes)
    let cases: [(Vec<u8>, u64, u64, i64); 4] = [
        (algo(MARKET_ID, SELL, STOP_MARKET, px(9_500), 0, 1, RO), 9_400, 9_400, 1),
        (algo(MARKET_ID, SELL, TAKE_PROFIT, px(10_500), px(10_500), 1, RO), 10_600, 10_500, 1),
        (algo(MARKET_ID, SELL, STOP_MARKET, px(9_500), 0, 0, CLOSE_POSITION), 9_400, 9_400, 2),
        // Active at once, a 1% callback (100 bps): a $99 mark retraces 1% from the $100 best.
        (algo(MARKET_ID, SELL, TRAILING_STOP_MARKET, 0, 100, 1, RO), 9_900, 9_890, 1),
    ];
    for (i, (conditional, index, bid, closes)) in cases.into_iter().enumerate() {
        let mut ctx = fresh();
        seed_pos(&mut ctx, ALICE, MARKET_ID, 2, 1);
        ok(&mut ctx, ALICE, &conditional);
        rest(&mut ctx, BOB, MARKET_ID, BUY, px(bid), 20, 0);
        let logs = tick(&mut ctx, MARKET_ID, px(index), 15);
        assert_eq!(evs::<AlgoOrderTriggered>(&logs).len(), 1, "case {i}: fired");
        assert_eq!(fills(&logs), vec![(ALICE, BOB, closes as u64)], "case {i}: the child filled");
        assert_eq!(position(&mut ctx, ALICE, MARKET_ID), 2 - closes, "case {i}");
    }
    // A STOP (limit) child too.
    let mut ctx = fresh();
    seed_pos(&mut ctx, ALICE, MARKET_ID, 2, 1);
    ok(&mut ctx, ALICE, &algo(MARKET_ID, SELL, STOP, px(9_500), px(9_400), 1, RO));
    rest(&mut ctx, BOB, MARKET_ID, BUY, px(9_400), 20, 0);
    let logs = tick(&mut ctx, MARKET_ID, px(9_400), 15);
    assert_eq!(fills(&logs), vec![(ALICE, BOB, 1)], "the STOP child filled");
}

/// Item 11, tranches (Q3 × Q28): on a market whose `maxQuantity` is 3 steps, a closePosition stop
/// closes ALICE's 7-step long in tranches of 3, 3 and 1 ($3, $3, $1 — all below the 10 USDC
/// minimum): each reduce-only child passes and fills. The maker bids are reduce-only too (BOB is
/// short), the only way to quote at most 3 steps here.
#[test]
fn close_position_tranches_below_the_minimum_fill() {
    let mut ctx = fresh();
    crate::tests::save_live_market(&mut ctx, &market(SMALL_MAX, 3)).unwrap();
    seed_pos(&mut ctx, ALICE, SMALL_MAX, 7, 1);
    seed_pos(&mut ctx, BOB, SMALL_MAX, -9, 1);
    for _ in 0..3 {
        rest(&mut ctx, BOB, SMALL_MAX, BUY, px(9_400), 3, RO);
    }
    rejected(&mut ctx, BOB, &order_in(SMALL_MAX, BUY, px(9_400), 3, LIMIT, GTC, 0), E_MIN);
    ok(&mut ctx, ALICE, &algo(SMALL_MAX, SELL, STOP_MARKET, px(9_500), 0, 0, CLOSE_POSITION));
    let mut closed = Vec::new();
    let logs = tick(&mut ctx, SMALL_MAX, px(9_400), 15);
    closed.extend(fills(&logs).into_iter().map(|f| f.2));
    for _ in 0..4 {
        if position(&mut ctx, ALICE, SMALL_MAX) == 0 {
            break;
        }
        let (_, logs) = ok(&mut ctx, STRANGER, &drainDeferredWorkCall { marketId: SMALL_MAX }.abi_encode());
        closed.extend(fills(&logs).into_iter().map(|f| f.2));
    }
    assert_eq!(closed, vec![3, 3, 1], "three tranches, each below the minimum");
    assert_eq!(position(&mut ctx, ALICE, SMALL_MAX), 0);
}

/// Item 12: liquidation closes never meet the check (they do not pass through placement): an
/// ISOLATED $2 long and a CROSSED $2 long — both under 10 USDC — are liquidated into the book.
#[test]
fn liquidations_of_positions_below_the_minimum_execute() {
    // ISOLATED: DAVE long 2 steps at 5x ($0.40 margin) — under maintenance at an $85 mark.
    let mut ctx = fresh();
    seed_pos(&mut ctx, DAVE, MARKET_ID, 2, 5);
    rest(&mut ctx, BOB, MARKET_ID, BUY, px(8_505), 20, 0);
    let logs = tick(&mut ctx, MARKET_ID, px(8_500), 15);
    let liq = evs::<Liquidation>(&logs);
    let dave: Vec<_> = liq.iter().map(|e| (e.user, e.amount, e.marginType)).collect();
    assert_eq!(dave, vec![(DAVE, 2, 1)], "DAVE's ISOLATED $2 long, liquidated whole");
    assert_eq!(fills(&logs), vec![(DAVE, BOB, 2)]);
    assert_eq!(position(&mut ctx, DAVE, MARKET_ID), 0);

    // CROSSED: ALICE opens 10 steps ($10, the minimum), reduces to 2 ($2) reduce-only, and is left
    // with $0.50 of wallet; at an $80 mark `E = $0.10 < MM = $0.27`.
    let mut ctx = fresh();
    ok(&mut ctx, ALICE, &setMarginTypeCall { marketId: MARKET_ID, marginType: 0 }.abi_encode());
    ok(&mut ctx, ALICE, &setLeverageCall { marketId: MARKET_ID, leverage: 3 }.abi_encode());
    rest(&mut ctx, BOB, MARKET_ID, SELL, MARK, 10, 0);
    ok(&mut ctx, ALICE, &market_order(BUY, 10));
    rest(&mut ctx, CAROL, MARKET_ID, BUY, MARK, 10, 0);
    let (_, logs) = ok(&mut ctx, ALICE, &order_in(MARKET_ID, SELL, 0, 8, MKT, GTC, RO));
    assert_eq!(fills(&logs), vec![(ALICE, CAROL, 8)]);
    assert_eq!(position(&mut ctx, ALICE, MARKET_ID), 2);
    set_wallet(&mut ctx, ALICE, 500_000);
    rest(&mut ctx, DAVE, MARKET_ID, BUY, px(8_000), 13, 0);
    let logs = tick(&mut ctx, MARKET_ID, px(8_000), 15);
    let started = evs::<CrossLiquidationStarted>(&logs);
    assert_eq!(started.iter().filter(|e| e.user == ALICE).count(), 1);
    let liq = evs::<Liquidation>(&logs);
    let alice: Vec<_> = liq.iter().filter(|e| e.user == ALICE).map(|e| (e.amount, e.marginType)).collect();
    assert_eq!(alice, vec![(2, 0)], "ALICE's CROSSED $2 long, liquidated whole");
    assert_eq!(fills(&logs).iter().filter(|f| f.0 == ALICE).map(|f| f.2).sum::<u64>(), 2);
    assert_eq!(position(&mut ctx, ALICE, MARKET_ID), 0);
}

/// Item 14 (Q30): the minimum is validation's LAST step. An order below both `minQuantity` and the
/// minimum reports the quantity (reason 21); a too-small non-reduce-only order from an account in
/// liquidation reports the notional (37), and only one large enough reports `-2023` (35).
#[test]
fn the_reject_order_is_21_then_37_then_35() {
    let mut ctx = fresh();
    let m = Market { min_quantity: 5, ..market(MARKET_ID, 1_000_000) };
    crate::tests::save_live_market(&mut ctx, &m).unwrap();
    rejected(&mut ctx, ALICE, &limit(BUY, MARK, 3, GTC), "placeOrder: quantity below minimum");
    rejected(&mut ctx, ALICE, &limit(BUY, MARK, 9, GTC), E_MIN);

    storage::mutate_account(&mut ctx, ALICE, |a| a.liq_flags = LIQ_FLAG_IN_LIQUIDATION).unwrap();
    rejected(&mut ctx, ALICE, &limit(BUY, MARK, 9, GTC), E_MIN);
    rejected(&mut ctx, ALICE, &limit(BUY, MARK, 10, GTC), crate::trading::IN_LIQUIDATION_REJECT);

    let batch = batchPlaceOrdersCall {
        orders: vec![item(BUY, MARK, 3, LIMIT, 0), item(BUY, MARK, 9, LIMIT, 0), item(BUY, MARK, 10, LIMIT, 0)],
    };
    let (out, _) = ok(&mut ctx, ALICE, &batch.abi_encode());
    assert_eq!(statuses(&out), vec![(0, 21), (0, 37), (0, 35)]);
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// The setter and the getter
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// Item 13 (Q26): calldata → the role (admin or market manager) → the bound (`≤ 100_000 USDC`) →
/// the market, every refusal write-free and silent; every success writes the market and emits
/// `MarketMinNotionalUpdated(id, value, caller)`, an unchanged value included, at the flat 50_000.
#[test]
fn set_market_min_notional_is_role_gated_bounded_and_refuses_in_the_spec_order() {
    let mut ctx = fresh();
    let sel = setMarketMinNotionalCall::SELECTOR;
    for caller in [ADMIN, STRANGER] {
        rejected(&mut ctx, caller, &sel, "setMarketMinNotional: invalid calldata");
    }
    for caller in [STRANGER, ALICE, Address::ZERO] {
        rejected(&mut ctx, caller, &set_min(MARKET_ID, 0), E_NOT_ROLE);
        rejected(&mut ctx, caller, &set_min(99, u64::MAX), E_NOT_ROLE);
    }
    // The bound before the market.
    rejected(&mut ctx, ADMIN, &set_min(99, MAX_MIN_NOTIONAL + 1), E_SET_MAX);
    rejected(&mut ctx, MANAGER, &set_min(MARKET_ID, u64::MAX), E_SET_MAX);
    rejected(&mut ctx, ADMIN, &set_min(99, MAX_MIN_NOTIONAL), E_SET_UNKNOWN);
    rejected(&mut ctx, MANAGER, &set_min(0, 0), E_SET_UNKNOWN);
    assert_eq!(get_min(&mut ctx, MARKET_ID), Ok(MIN), "nothing landed");

    for (caller, value) in [
        (ADMIN, MAX_MIN_NOTIONAL),
        (MANAGER, 0),
        (MANAGER, 0),
        (MANAGER, 25_000_000),
        (ADMIN, MIN),
    ] {
        let writes = ctx.perp_write_count();
        let (out, logs) = ok(&mut ctx, caller, &set_min(MARKET_ID, value));
        assert_eq!(out.gas_used, 50_000);
        assert!(out.bytes.is_empty());
        assert_eq!(ctx.perp_write_count() - writes, 1, "the one Market write");
        assert_eq!(logs.len(), 1, "exactly the MarketMinNotionalUpdated row");
        let e = &evs::<MarketMinNotionalUpdated>(&logs)[0];
        assert_eq!((e.marketId, e.minNotional, e.by), (MARKET_ID, value, caller));
        assert_eq!(get_min(&mut ctx, MARKET_ID), Ok(value));
    }
    // Revoking the manager revokes its power over the minimum.
    storage::save_market_manager(&mut ctx, Address::ZERO).unwrap();
    rejected(&mut ctx, MANAGER, &set_min(MARKET_ID, 1), E_NOT_ROLE);
    // With no admin at all.
    let mut bare = make_ctx();
    rejected(&mut bare, ADMIN, &set_min(MARKET_ID, 1), E_NO_ADMIN);
}

/// Item 13: `getMarketMinNotional` refuses bad calldata and an unknown market, and reports the
/// value in force.
#[test]
fn get_market_min_notional_reports_the_value_in_force() {
    let mut ctx = fresh();
    let out = call(&mut ctx, STRANGER, &getMarketMinNotionalCall::SELECTOR, true);
    assert_eq!(revert_reason(&out), "getMarketMinNotional: invalid calldata");
    assert_eq!(get_min(&mut ctx, 99), Err(E_GET_UNKNOWN.into()));
    assert_eq!(get_min(&mut ctx, MARKET_ID), Ok(MIN));
    ok(&mut ctx, MANAGER, &set_min(MARKET_ID, 1));
    assert_eq!(get_min(&mut ctx, MARKET_ID), Ok(1));
}

/// Item 13 (Q25): `addMarket` stores the 10 USDC default as the value in force and announces it
/// with no event; `updateMarket` and an oracle tick (both read-modify-write the `Market` blob)
/// keep whatever was set.
#[test]
fn add_market_stores_ten_usdc_and_update_market_and_the_oracle_keep_the_minimum() {
    let mut ctx = fresh();
    let add = addMarketCall {
        marketId: 3,
        baseDecimals: 2,
        priceDecimals: 2,
        tickSize: 1,
        stepSize: 1,
        minQuantity: 1,
        maxQuantity: 1_000_000,
        maxPrice: px(10_000_000),
        priceUpdateInterval: 15,
        fundingInterval: 0,
        interestRate: 0,
        liquidationFeeRateBps: 0,
        initialMarkPrice: MARK,
        priceBandBps: 0,
    };
    let (_, logs) = ok(&mut ctx, MANAGER, &add.abi_encode());
    assert!(evs::<MarketMinNotionalUpdated>(&logs).is_empty(), "addMarket announces no minimum");
    assert_eq!(get_min(&mut ctx, 3), Ok(10_000_000));
    assert_eq!(min_notional(&mut ctx, 3), 10_000_000);
    // v46 C: a new market takes orders after its oracle's first push (Q44).
    tick(&mut ctx, 3, MARK, 15);
    let input = order_in(3, BUY, MARK, 9, LIMIT, GTC, 0);
    rejected(&mut ctx, ALICE, &input, E_MIN);

    ok(&mut ctx, MANAGER, &set_min(3, 25_000_000));
    let update = updateMarketCall {
        marketId: 3,
        tickSize: 1,
        stepSize: 1,
        minQuantity: 1,
        maxQuantity: 1_000_000,
        maxPrice: px(10_000_000),
        priceUpdateInterval: 30,
        fundingInterval: 0,
        interestRate: 0,
        liquidationFeeRateBps: 0,
        priceBandBps: 0,
    };
    ok(&mut ctx, MANAGER, &update.abi_encode());
    tick(&mut ctx, 3, MARK + 1, 30);
    let m = storage::load_market(&mut ctx, 3).unwrap().unwrap();
    assert_eq!(m.price_update_interval, 30, "updateMarket applied");
    assert_eq!(m.mark_price, MARK + 1, "the oracle wrote the mark");
    assert_eq!(m.min_notional, 25_000_000, "and both kept the minimum");
}

/// Item 13: `0` disables the minimum — a one-step ($1) plain order is accepted.
#[test]
fn zero_disables_the_minimum() {
    let mut ctx = fresh();
    rejected(&mut ctx, ALICE, &limit(BUY, MARK, 1, GTC), E_MIN);
    ok(&mut ctx, MANAGER, &set_min(MARKET_ID, 0));
    ok(&mut ctx, ALICE, &limit(BUY, MARK, 1, GTC));
    ok(&mut ctx, ALICE, &market_order(SELL, 1));
}

/// Item 13 (Q32): raising the minimum leaves resting orders and armed conditionals alone — ALICE's
/// $10 bid stays in the book and fills, and her one-step stop still fires and closes.
#[test]
fn raising_the_minimum_leaves_resting_orders_and_armed_conditionals_alone() {
    let mut ctx = fresh();
    seed_pos(&mut ctx, ALICE, MARKET_ID, 2, 1);
    rest(&mut ctx, ALICE, MARKET_ID, BUY, MARK, 10, 0);
    ok(&mut ctx, ALICE, &algo(MARKET_ID, SELL, STOP_MARKET, px(9_500), 0, 1, RO));
    let bid = storage::load_buy_orders(&mut ctx, ALICE, MARKET_ID).unwrap()[0].order_id;
    let armed = storage::load_user_algo_orders(&mut ctx, ALICE, MARKET_ID).unwrap();

    ok(&mut ctx, MANAGER, &set_min(MARKET_ID, 50_000_000));
    assert!(storage::load_order(&mut ctx, &bid).unwrap().is_some(), "the $10 bid still rests");
    assert_eq!(storage::load_user_algo_orders(&mut ctx, ALICE, MARKET_ID).unwrap(), armed);
    rejected(&mut ctx, ALICE, &limit(BUY, MARK, 10, GTC), E_MIN);

    let (_, logs) = ok(&mut ctx, CAROL, &market_order(SELL, 60));
    assert_eq!(fills(&logs), vec![(CAROL, ALICE, 10)], "the resting bid filled after the raise");
    rest(&mut ctx, BOB, MARKET_ID, BUY, px(9_400), 60, 0);
    let logs = tick(&mut ctx, MARKET_ID, px(9_400), 15);
    assert_eq!(evs::<AlgoOrderTriggered>(&logs).len(), 1);
    assert_eq!(fills(&logs), vec![(ALICE, BOB, 1)], "the armed $1 stop fired and filled");
}
