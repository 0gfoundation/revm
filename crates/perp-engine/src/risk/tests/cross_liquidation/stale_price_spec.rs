//! v46 C — **the stale-price guard** and **isolated liquidation outside a push**, plus F's
//! `SweepBacklog` rows they produce (`docs/perpdex-v46-spec.md` §2.4, §5.6, §5.9, §6.5, §7.2 C and
//! F), on this suite's three-market fixture: ALICE CROSSED at 3x, every other account ISOLATED,
//! the real cross gate. The selector-by-selector matrix is `trading_status_spec::stale_matrix`.
//!
//! The clock starts at [`T0`], far from the fixture's genesis-block marks, so every market is
//! stale until a test pushes it ([`push_all`]): the tests below make one market stale at a time by
//! pushing the others later.

use super::*;
use crate::batch::{PerpBatchReason, BATCH_STATUS_RECORD_LEN};
use crate::interface::IPerpDex::{
    addPositionMarginCall, asSubAccountCall, batchPlaceOrdersCall, cancelOrderCall,
    createSubAccountCall, getPriceStalenessCall, internalTransferCall, modifyOrdersCall,
    removePositionMarginCall, setGlobalStatusCall, setMarketMinNotionalCall,
    setMarketStatusCall, updateIndexPriceFromBookCall, PlaceItem, SweepBacklog,
};

/// The first block of every test, on the 15 s grid.
const T0: u64 = 1_000_005;
/// Every fixture market's `priceUpdateInterval`, and the guard's `5 × 15` and liquidation's
/// `3 × 15`.
const P: u64 = 15;
const MAX_AGE: u64 = 75;
const LIQ_AGE: u64 = 45;

const DAVE: Address = address!("6666666666666666666666666666666666666666");
const ERIN: Address = address!("7777777777777777777777777777777777777777");
const MASTER: Address = address!("8888888888888888888888888888888888888888");

const E_STALE: &str = crate::trading::MARKET_PRICE_STALE_REJECT;
const E_CROSS_STALE: &str = crate::trading::CROSS_MARKET_PRICE_STALE_REJECT;
const E_XFER_STALE: &str = "transferFromPerp: a cross market's price is stale";
const E_INTERNAL_STALE: &str = "internalTransfer: a cross market's price is stale";
const E_REMOVE_STALE: &str = "removePositionMargin: market price is stale";
const E_LEVERAGE_STALE: &str = "setLeverage: market price is stale; leverage cannot be raised";
const E_LIQ_STALE: &str = "liquidate: mark price is stale";
const FOK: u8 = 2;
const POST_ONLY: u8 = 3;
const MARKET: u8 = 1;
const WALLET_SPOT: u8 = 0;
const WALLET_PERP: u8 = 1;
const STALE_BIT: u8 = crate::interface::SWEEP_LEG_STALE_MARK;

// ── helpers ──────────────────────────────────────────────────────────────────────────────────

fn at(ctx: &mut TestCtx, t: u64) {
    ctx.block.timestamp = U256::from(t);
}

/// `updateIndexPrice(m, index, stamp)` by the oracle, through the shell; its logs. The mark is
/// whatever the median gives (no fixture resets).
fn push(ctx: &mut TestCtx, m: u64, index: u64, stamp: u64) -> Vec<Log> {
    let input = updateIndexPriceCall { marketId: m, indexPrice: index, timestamp: stamp };
    ok(ctx, ADMIN, &input.abi_encode())
}

/// The clock at `t` and every market pushed at $100 there (books empty, no trade: the mark is
/// exactly $100).
fn push_all(ctx: &mut TestCtx, t: u64) {
    at(ctx, t);
    for m in MARKETS {
        tick_at(ctx, m, px(100), t);
    }
}

/// `getPriceStaleness(m)`: `(stale, markTimestamp, maxAge)`.
fn staleness(ctx: &mut TestCtx, m: u64) -> (bool, u64, u64) {
    let input = getPriceStalenessCall { marketId: m }.abi_encode();
    let out = run_perp_dex_call(&input, 30_000_000, KEEPER, U256::ZERO, true, ctx).unwrap();
    assert!(!out.reverted, "{}", revert_reason(&out));
    let r = getPriceStalenessCall::abi_decode_returns(&out.bytes).unwrap();
    (r.stale, r.markTimestamp, r.maxAge)
}

/// A funded account at the default (CROSSED) margin type, 3x everywhere.
fn newcomer(ctx: &mut TestCtx, user: Address) {
    JournalTr::load_account(ctx.journal_mut(), user).unwrap();
    set_wallet(ctx, user, WALLET);
    for m in MARKETS {
        set_leverage(ctx, user, m, 3);
    }
}

fn market_order(m: u64, side: u8, qty: u64) -> Vec<u8> {
    placeOrderCall {
        marketId: m,
        side,
        price: 0,
        quantity: qty,
        orderType: MARKET,
        tif: IOC,
        clientOrderId: FixedBytes::default(),
        flags: 0,
    }
    .abi_encode()
}

fn item(m: u64, side: u8, price: u64, qty: u64, tif: u8, flags: u8) -> PlaceItem {
    PlaceItem {
        marketId: m,
        side,
        price,
        quantity: qty,
        orderType: 0,
        tif,
        clientOrderId: FixedBytes::default(),
        flags,
    }
}

/// `(tag, reason)` of every 34-byte status record of `blob`.
fn records(blob: &[u8]) -> Vec<(u8, u8)> {
    blob.chunks(BATCH_STATUS_RECORD_LEN).map(|r| (r[0], r[33])).collect()
}

fn batch(ctx: &mut TestCtx, user: Address, items: Vec<PlaceItem>) -> Vec<(u8, u8)> {
    let out = call(ctx, user, &batchPlaceOrdersCall { orders: items }.abi_encode());
    assert!(!out.reverted, "batch reverted: {}", revert_reason(&out));
    let _ = JournalTr::take_logs(ctx.journal_mut());
    records(&batchPlaceOrdersCall::abi_decode_returns(&out.bytes).unwrap())
}

fn transfer_out(amount: u64) -> Vec<u8> {
    transferFromPerpCall { amount }.abi_encode()
}

fn internal(to: Address, from_wallet: u8, to_wallet: u8, amount: u64) -> Vec<u8> {
    internalTransferCall { to, fromWallet: from_wallet, toWallet: to_wallet, amount }.abi_encode()
}

fn cancel(ctx: &mut TestCtx, user: Address, m: u64, id: [u8; 32]) {
    ok(ctx, user, &cancelOrderCall { orderId: id.into(), marketId: m }.abi_encode());
}

/// `drainDeferredWork(m)` with its bit set first; `(moreRemaining, logs)`.
fn drain(ctx: &mut TestCtx, m: u64) -> (bool, Vec<Log>) {
    storage::save_deferred_work(ctx, m, true).unwrap();
    let _ = JournalTr::take_logs(ctx.journal_mut());
    let out = call(ctx, KEEPER, &drainDeferredWorkCall { marketId: m }.abi_encode());
    assert!(!out.reverted, "{}", revert_reason(&out));
    let more = drainDeferredWorkCall::abi_decode_returns(&out.bytes).unwrap();
    (more, JournalTr::take_logs(ctx.journal_mut()))
}

/// Every `SweepBacklog` row of `logs` as `(market, moreRemaining, legs, unchecked)`.
fn backlog(logs: &[Log]) -> Vec<(u64, bool, u8, u32)> {
    evs::<SweepBacklog>(logs)
        .into_iter()
        .map(|b| (b.marketId, b.moreRemaining, b.deferredLegs, b.uncheckedPositions))
        .collect()
}

fn set_status(ctx: &mut TestCtx, m: u64, status: u8) {
    ok(ctx, ADMIN, &setMarketStatusCall { marketId: m, status }.abi_encode());
}

/// Every market pushed at `T0`, then M1 and M3 again at `T0 + 60`: at `T0 + 76` M2 alone is
/// stale (76 s), M1 and M3 are 16 s old.
fn only_m2_stale_at(ctx: &mut TestCtx) -> u64 {
    push_all(ctx, T0);
    at(ctx, T0 + 60);
    tick_at(ctx, M1, px(100), T0 + 60);
    tick_at(ctx, M3, px(100), T0 + 60);
    T0 + MAX_AGE + 1
}

// ── C test 2: the boundary ───────────────────────────────────────────────────────────────────

/// **C test 2 (C13).** A price is fresh for `5 × 15 s` past its mark's FLOORED window and stale
/// one second later — so, measured from the push itself, 60–75 s. A window ahead of the block
/// (a stamp up to 60 s early) is fresh until its own `+ 75`; an old stamp accepted late is judged
/// by its own window, stale at once; a stale-window no-op refreshes nothing; a book push
/// refreshes (its window is the floored block time).
#[test]
fn the_price_is_fresh_for_five_intervals_past_its_floored_window() {
    let mut ctx = make_ctx();
    at(&mut ctx, T0);
    assert_eq!(staleness(&mut ctx, M1), (true, 1, MAX_AGE), "the fixture's genesis mark");
    // A push stamped 14 s into the window T0: the window is T0.
    push(&mut ctx, M1, px(100), T0 + 14);
    assert_eq!(staleness(&mut ctx, M1), (false, T0, MAX_AGE));
    let bid = order(M1, BUY, px(90), 1, GTC);

    at(&mut ctx, T0 + MAX_AGE);
    assert!(!staleness(&mut ctx, M1).0);
    let id = rest(&mut ctx, KEEPER, M1, BUY, px(90), 1);
    cancel(&mut ctx, KEEPER, M1, id);
    at(&mut ctx, T0 + MAX_AGE + 1);
    assert_eq!(staleness(&mut ctx, M1), (true, T0, MAX_AGE));
    rejects(&mut ctx, KEEPER, &bid, E_STALE);

    // A stamp 60 s ahead of the block: its window leads the block, fresh until its own `+ 75`.
    let b = T0 + 300;
    at(&mut ctx, b);
    push(&mut ctx, M1, px(100), b + 60);
    let w = (b + 60) - (b + 60) % P;
    assert!(w > b);
    assert_eq!(staleness(&mut ctx, M1), (false, w, MAX_AGE));
    at(&mut ctx, w + MAX_AGE);
    assert!(!staleness(&mut ctx, M1).0);
    at(&mut ctx, w + MAX_AGE + 1);
    assert!(staleness(&mut ctx, M1).0);

    // An old stamp, accepted late (its window is newer than the stored one): stale at once.
    let late = T0 + 1_000;
    at(&mut ctx, late);
    push(&mut ctx, M1, px(100), T0 + 600);
    assert_eq!(staleness(&mut ctx, M1), (true, T0 + 600, MAX_AGE));
    rejects(&mut ctx, KEEPER, &bid, E_STALE);
    // A stamp in the same window: a no-op, it refreshes nothing.
    let logs = push(&mut ctx, M1, px(100), T0 + 601);
    assert!(logs.is_empty(), "a stale-window push is a silent no-op");
    assert_eq!(staleness(&mut ctx, M1), (true, T0 + 600, MAX_AGE));
    // A book push stamps the floored block time.
    ok(&mut ctx, ADMIN, &updateIndexPriceFromBookCall { marketId: M1 }.abi_encode());
    assert_eq!(staleness(&mut ctx, M1), (false, late - late % P, MAX_AGE));
    let id = rest(&mut ctx, KEEPER, M1, BUY, px(90), 1);
    cancel(&mut ctx, KEEPER, M1, id);
}

// ── C test 3: halted markets ─────────────────────────────────────────────────────────────────

/// **C test 3 (Q43, C15).** On a halted market the halt's own texts come first; a halted push
/// records the index, not the mark, so it refreshes nothing and `getPriceStaleness` reports the
/// halted market by its mark's age. After the resume the market is stale until its first push,
/// which lifts the guard in the same block. A global halt and resume act the same way.
#[test]
fn a_halted_market_keeps_its_refusals_and_resumes_stale_until_its_first_push() {
    let mut ctx = make_ctx();
    push_all(&mut ctx, T0);
    trade(&mut ctx, M1, KEEPER, BOB, BUY, px(100), 10);
    set_status(&mut ctx, M1, 2);
    at(&mut ctx, T0 + 100);
    let plain = order(M1, BUY, px(90), 1, GTC);
    rejects(&mut ctx, KEEPER, &plain, "placeOrder: market halted");
    let remove = removePositionMarginCall { marketId: M1, amount: 1 }.abi_encode();
    rejects(&mut ctx, KEEPER, &remove, "removePositionMargin: market halted");
    let raise = setLeverageCall { marketId: M1, leverage: 3 }.abi_encode();
    rejects(&mut ctx, KEEPER, &raise, "setLeverage: market halted");

    push(&mut ctx, M1, px(100), T0 + 105);
    let state = storage::load_index_price_state(&mut ctx, M1).unwrap();
    assert_eq!((state.timestamp, state.mark_ts()), (T0 + 105, T0), "the index moved, not the mark");
    assert_eq!(staleness(&mut ctx, M1), (true, T0, MAX_AGE), "a halted mark ages (C15)");

    at(&mut ctx, T0 + 110);
    set_status(&mut ctx, M1, 0);
    rejects(&mut ctx, KEEPER, &plain, E_STALE);
    rejects(&mut ctx, KEEPER, &remove, E_REMOVE_STALE);
    rejects(&mut ctx, KEEPER, &raise, E_LEVERAGE_STALE);
    at(&mut ctx, T0 + 120);
    rejects(&mut ctx, KEEPER, &plain, E_STALE);
    push(&mut ctx, M1, px(100), T0 + 120);
    assert_eq!(staleness(&mut ctx, M1), (false, T0 + 120, MAX_AGE), "lifted in the same block");
    let id = rest(&mut ctx, KEEPER, M1, BUY, px(90), 1);
    cancel(&mut ctx, KEEPER, M1, id);

    // The global status: a halted push does not refresh M2; after the resume M2 is stale until
    // its own push.
    ok(&mut ctx, ADMIN, &setGlobalStatusCall { status: 2 }.abi_encode());
    at(&mut ctx, T0 + 125);
    push(&mut ctx, M2, px(100), T0 + 125);
    assert_eq!(staleness(&mut ctx, M2), (true, T0, MAX_AGE));
    rejects(&mut ctx, KEEPER, &order(M2, BUY, px(90), 1, GTC), "placeOrder: market halted");
    ok(&mut ctx, ADMIN, &setGlobalStatusCall { status: 0 }.abi_encode());
    rejects(&mut ctx, KEEPER, &order(M2, BUY, px(90), 1, GTC), E_STALE);
    at(&mut ctx, T0 + 135);
    push(&mut ctx, M2, px(100), T0 + 135);
    let id = rest(&mut ctx, KEEPER, M2, BUY, px(90), 1);
    cancel(&mut ctx, KEEPER, M2, id);
}

// ── C test 4: money out ──────────────────────────────────────────────────────────────────────

/// **C test 4, refused (Q40, Q47).** A stale CROSS leg — a position (ALICE), or book orders only
/// (DAVE) — stops `transferFromPerp` and `internalTransfer` from the perp wallet, before the
/// balance; from the SPOT wallet `internalTransfer` is untouched. The next push lifts it.
#[test]
fn money_out_stops_on_a_stale_cross_leg_with_a_position_or_book_orders() {
    let mut ctx = make_ctx();
    newcomer(&mut ctx, DAVE);
    let stale_at = only_m2_stale_at(&mut ctx);
    trade(&mut ctx, M2, ALICE, BOB, BUY, px(100), 10);
    trade(&mut ctx, M2, KEEPER, BOB, BUY, px(100), 1);
    rest(&mut ctx, DAVE, M2, BUY, px(90), 1);
    storage::mutate_account(&mut ctx, ALICE, |a| a.usdc_balance = U256::from(10 * USD).into())
        .unwrap();

    at(&mut ctx, stale_at);
    assert!(staleness(&mut ctx, M2).0 && !staleness(&mut ctx, M1).0);
    rejects(&mut ctx, ALICE, &transfer_out(1), E_XFER_STALE);
    rejects(&mut ctx, ALICE, &internal(ALICE, WALLET_PERP, WALLET_SPOT, 1), E_INTERNAL_STALE);
    rejects(&mut ctx, DAVE, &transfer_out(1), E_XFER_STALE);
    // A stale ISOLATED leg blocks nothing: KEEPER, long on M2.
    ok(&mut ctx, KEEPER, &transfer_out(1));
    // From the SPOT wallet nothing is money out of the perp wallet.
    ok(&mut ctx, ALICE, &internal(ALICE, WALLET_SPOT, WALLET_PERP, 1));
    ok(&mut ctx, ALICE, &internal(KEEPER, WALLET_SPOT, WALLET_SPOT, USD as u64));

    push(&mut ctx, M2, px(100), stale_at);
    ok(&mut ctx, ALICE, &transfer_out(1));
    ok(&mut ctx, DAVE, &transfer_out(1));
}

/// **C test 4, allowed (C1, the bracket test of C test 9).** A stale ISOLATED leg, a stale cross
/// market holding only a CONDITIONAL order (ERIN closed her cross long and left its stop
/// behind), and no stale leg at all: money out as today, and ERIN's plain order on a fresh
/// market is accepted too.
#[test]
fn an_isolated_or_conditional_only_stale_leg_blocks_neither_money_nor_orders() {
    let mut ctx = make_ctx();
    newcomer(&mut ctx, ERIN);
    let stale_at = only_m2_stale_at(&mut ctx);
    trade(&mut ctx, M2, KEEPER, BOB, BUY, px(100), 5);
    trade(&mut ctx, M2, ERIN, BOB, BUY, px(100), 5);
    ok(&mut ctx, ERIN, &stop_sell(M2, px(50), 5));
    trade(&mut ctx, M2, ERIN, BOB, SELL, px(100), 5);
    assert_eq!(pos(&mut ctx, ERIN, M2).amount, 0);
    assert!(storage::load_user_markets(&mut ctx, ERIN).unwrap().contains(&M2), "the stop keeps M2");

    at(&mut ctx, stale_at);
    assert!(staleness(&mut ctx, M2).0);
    ok(&mut ctx, KEEPER, &transfer_out(1));
    ok(&mut ctx, ERIN, &transfer_out(1));
    let id = rest(&mut ctx, ERIN, M1, BUY, px(90), 1);
    cancel(&mut ctx, ERIN, M1, id);
    ok(&mut ctx, CAROL, &transfer_out(1));
}

/// **C test 4, halted (Q43).** A HALTED cross market is exempt from both account-wide checks;
/// once it resumes it counts again — money out refused, and every non-reduce-only order (40) —
/// until its first push.
#[test]
fn a_halted_cross_market_is_exempt_until_it_resumes() {
    let mut ctx = make_ctx();
    let stale_at = only_m2_stale_at(&mut ctx);
    trade(&mut ctx, M2, ALICE, BOB, BUY, px(100), 10);
    set_status(&mut ctx, M2, 2);
    at(&mut ctx, stale_at);
    ok(&mut ctx, ALICE, &transfer_out(1));
    let id = rest(&mut ctx, ALICE, M1, BUY, px(90), 1);
    cancel(&mut ctx, ALICE, M1, id);
    set_status(&mut ctx, M2, 0);
    rejects(&mut ctx, ALICE, &transfer_out(1), E_XFER_STALE);
    rejects(&mut ctx, ALICE, &order(M1, BUY, px(90), 1, GTC), E_CROSS_STALE);
    push(&mut ctx, M2, px(100), stale_at);
    ok(&mut ctx, ALICE, &transfer_out(1));
}

/// **C test 4, sub-accounts.** A master with a stale cross leg cannot move perp money to its
/// sub's perp wallet, and `asSubAccount(transferFromPerp)` is judged on the SUB's legs.
#[test]
fn a_stale_cross_leg_stops_internal_transfers_and_a_subs_money_out() {
    let mut ctx = make_ctx();
    newcomer(&mut ctx, MASTER);
    let stale_at = only_m2_stale_at(&mut ctx);
    let out = call(&mut ctx, MASTER, &createSubAccountCall { name: "desk".into() }.abi_encode());
    assert!(!out.reverted, "{}", revert_reason(&out));
    let sub = createSubAccountCall::abi_decode_returns(&out.bytes).unwrap();
    JournalTr::load_account(ctx.journal_mut(), sub).unwrap();
    ok(&mut ctx, MASTER, &internal(sub, WALLET_PERP, WALLET_PERP, 10_000 * USD as u64));
    let as_sub =
        |data: Vec<u8>| asSubAccountCall { subAccount: sub, data: data.into() }.abi_encode();
    ok(&mut ctx, BOB, &order(M2, SELL, px(100), 2, GTC));
    ok(&mut ctx, MASTER, &as_sub(order(M2, BUY, px(100), 1, IOC)));
    ok(&mut ctx, MASTER, &order(M2, BUY, px(100), 1, IOC));
    assert_eq!((pos(&mut ctx, sub, M2).amount, pos(&mut ctx, MASTER, M2).amount), (1, 1));

    at(&mut ctx, stale_at);
    rejects(&mut ctx, MASTER, &internal(sub, WALLET_PERP, WALLET_PERP, 1), E_INTERNAL_STALE);
    rejects(&mut ctx, MASTER, &as_sub(transfer_out(1)), E_XFER_STALE);
    // SPOT → the sub's perp is not money out of a perp wallet.
    storage::mutate_account(&mut ctx, MASTER, |a| a.usdc_balance = U256::from(USD).into()).unwrap();
    ok(&mut ctx, MASTER, &internal(sub, WALLET_SPOT, WALLET_PERP, 1));
}

/// **C test 4, sub-accounts, the sub's legs alone.** `asSubAccount(transferFromPerp)` is judged on
/// the SUB's legs only: sub A, holding a stale CROSSED M2 leg, is refused, while sub B (no leg) and
/// the master itself (no leg) move money out as before. (The test above has both the master and
/// its sub on M2, so it cannot tell whose legs were read.)
#[test]
fn a_subs_money_out_is_judged_on_the_subs_own_legs() {
    let mut ctx = make_ctx();
    newcomer(&mut ctx, MASTER);
    let stale_at = only_m2_stale_at(&mut ctx);
    let mut subs = Vec::new();
    for name in ["a", "b"] {
        let create = createSubAccountCall { name: name.into() }.abi_encode();
        let out = call(&mut ctx, MASTER, &create);
        assert!(!out.reverted, "{}", revert_reason(&out));
        let sub = createSubAccountCall::abi_decode_returns(&out.bytes).unwrap();
        JournalTr::load_account(ctx.journal_mut(), sub).unwrap();
        ok(&mut ctx, MASTER, &internal(sub, WALLET_PERP, WALLET_PERP, 10_000 * USD as u64));
        subs.push(sub);
    }
    let as_sub = |sub: Address, data: Vec<u8>| {
        asSubAccountCall { subAccount: sub, data: data.into() }.abi_encode()
    };
    ok(&mut ctx, BOB, &order(M2, SELL, px(100), 1, GTC));
    ok(&mut ctx, MASTER, &as_sub(subs[0], order(M2, BUY, px(100), 1, IOC)));
    assert_eq!(pos(&mut ctx, subs[0], M2).amount, 1);
    assert_eq!((pos(&mut ctx, subs[1], M2).amount, pos(&mut ctx, MASTER, M2).amount), (0, 0));

    at(&mut ctx, stale_at);
    rejects(&mut ctx, MASTER, &as_sub(subs[0], transfer_out(1)), E_XFER_STALE);
    ok(&mut ctx, MASTER, &as_sub(subs[1], transfer_out(1)));
    ok(&mut ctx, MASTER, &transfer_out(1));
}

// ── C test 6 / 8: the signed paths ───────────────────────────────────────────────────────────

/// **C test 6 and 8, the signed paths (Q47, C test 8's write witness).** With ALICE's cross M2 leg
/// stale, her API key's order on the FRESH M1 is refused with 40's text and her signed transfer
/// out with the money-out text — each AFTER the burn: nothing but the burn is written (the world is
/// bit-identical, the write counter moved) and the resend is `duplicate signature`. A signed batch
/// reports reason 40 for its item, its signature spent all the same.
#[test]
fn the_signed_paths_burn_before_the_account_wide_refusals() {
    use crate::account::signing::{put, write_signed_header};
    use crate::interface::IPerpDex::{
        batchPlaceOrdersSignedCall, placeOrderSignedCall, transferFromPerpSignedCall,
    };
    use ed25519_dalek::{Signer, SigningKey};
    const RECV: u64 = 60;
    let mut ctx = make_ctx();
    let stale_at = only_m2_stale_at(&mut ctx);
    trade(&mut ctx, M2, ALICE, BOB, BUY, px(100), 10);
    let sk = SigningKey::from_bytes(&[0x47; 32]);
    let key = crate::types::ApiKey::legacy(sk.verifying_key().to_bytes(), 0);
    storage::save_api_key(&mut ctx, ALICE, 0, key).unwrap();
    at(&mut ctx, stale_at);
    let (chain, ts) = (ctx.chain_id(), stale_at);

    let bid = item(M1, BUY, px(90), 1, GTC, 0);
    let mut msg = [0u8; 105];
    let mut c = write_signed_header(&mut msg, b"perpdex_v1_order", chain);
    c = put(&mut msg, c, ALICE.as_slice());
    c = put(&mut msg, c, &M1.to_be_bytes());
    c = put(&mut msg, c, &[BUY]);
    c = put(&mut msg, c, &bid.price.to_be_bytes());
    c = put(&mut msg, c, &bid.quantity.to_be_bytes());
    c = put(&mut msg, c, &[0, GTC]);
    c = put(&mut msg, c, bid.clientOrderId.as_slice());
    c = put(&mut msg, c, &ts.to_be_bytes());
    c = put(&mut msg, c, &RECV.to_be_bytes());
    c = put(&mut msg, c, &[0, 0]);
    assert_eq!(c, msg.len());
    let place = placeOrderSignedCall {
        account: ALICE,
        marketId: M1,
        side: BUY,
        price: bid.price,
        quantity: bid.quantity,
        orderType: 0,
        tif: GTC,
        clientOrderId: bid.clientOrderId,
        timestamp: ts,
        recvWindow: RECV,
        keyId: 0,
        signature: sk.sign(&msg).to_bytes().to_vec().into(),
        flags: 0,
    }
    .abi_encode();
    let mut msg = [0u8; 73];
    let mut c = write_signed_header(&mut msg, b"perpdex_v1_xfer_from", chain);
    c = put(&mut msg, c, ALICE.as_slice());
    c = put(&mut msg, c, &1u64.to_be_bytes());
    c = put(&mut msg, c, &ts.to_be_bytes());
    c = put(&mut msg, c, &RECV.to_be_bytes());
    c = put(&mut msg, c, &[0]);
    assert_eq!(c, msg.len());
    let transfer = transferFromPerpSignedCall {
        account: ALICE,
        amount: 1,
        timestamp: ts,
        recvWindow: RECV,
        keyId: 0,
        signature: sk.sign(&msg).to_bytes().to_vec().into(),
    }
    .abi_encode();

    for (input, text, sel) in [
        (place, E_CROSS_STALE, "placeOrderSigned"),
        (transfer, E_XFER_STALE, "transferFromPerpSigned"),
    ] {
        let (before, writes) = (world(&mut ctx), ctx.perp_write_count());
        let out = call(&mut ctx, KEEPER, &input);
        assert!(out.reverted, "{sel}");
        assert_eq!(revert_reason(&out), text, "{sel}");
        assert!(JournalTr::take_logs(ctx.journal_mut()).is_empty());
        assert_eq!(world(&mut ctx), before, "{sel}: only the burn");
        assert!(ctx.perp_write_count() > writes, "{sel}: the burn");
        let out = call(&mut ctx, KEEPER, &input);
        let dup = format!("{sel}: duplicate signature (already submitted)");
        assert_eq!(revert_reason(&out), dup);
    }

    let orders = vec![bid];
    let msg = crate::trading::batch_place_message(chain, ALICE, 0, ts, RECV, &orders);
    let batch_input = batchPlaceOrdersSignedCall {
        account: ALICE,
        keyId: 0,
        timestamp: ts,
        recvWindow: RECV,
        orders,
        signature: sk.sign(&msg).to_bytes().to_vec().into(),
    }
    .abi_encode();
    let out = call(&mut ctx, KEEPER, &batch_input);
    assert!(!out.reverted, "{}", revert_reason(&out));
    let _ = JournalTr::take_logs(ctx.journal_mut());
    let statuses = batchPlaceOrdersSignedCall::abi_decode_returns(&out.bytes).unwrap();
    let r40 = PerpBatchReason::CrossMarketPriceStale as u8;
    assert_eq!(records(&statuses), vec![(0, r40)]);
    let out = call(&mut ctx, KEEPER, &batch_input);
    let dup = "batchPlaceOrdersSigned: duplicate signature (already submitted)";
    assert_eq!(revert_reason(&out), dup);
}

// ── C test 5: what stays allowed ─────────────────────────────────────────────────────────────

/// **C test 5 (Q41, Q42).** On a stale market a RESTING non-reduce-only maker is still filled (by
/// a closing taker), and a reduce-only order, a cancel, `addPositionMargin`, `setMarginType`, a
/// leverage cut and a conditional all pass; a leverage raise and `removePositionMargin` do not.
#[test]
fn what_reduces_risk_or_was_admitted_fresh_still_works_on_a_stale_market() {
    let mut ctx = make_ctx();
    let stale_at = only_m2_stale_at(&mut ctx);
    trade(&mut ctx, M2, BOB, MAKER, BUY, px(100), 5);
    let resting = rest(&mut ctx, KEEPER, M2, BUY, px(100), 2);

    at(&mut ctx, stale_at);
    // BOB closes 2 with a plain IOC (Q76) into KEEPER's resting plain bid (Q42).
    let logs = ok(&mut ctx, BOB, &order(M2, SELL, px(100), 2, IOC));
    let t = evs::<Trade>(&logs);
    assert_eq!((t.len(), t[0].maker, t[0].makerOrderId.0), (1, KEEPER, resting));
    assert_eq!(pos(&mut ctx, KEEPER, M2).amount, 2);
    // A reduce-only order rests, and is cancelled.
    let ro = order_flags(M2, SELL, px(110), 1, GTC, RO);
    let logs = ok(&mut ctx, BOB, &ro);
    cancel(&mut ctx, BOB, M2, evs::<OrderPlaced>(&logs)[0].orderId.0);
    ok(&mut ctx, BOB, &addPositionMarginCall { marketId: M2, amount: USD as u64 }.abi_encode());
    let remove = removePositionMarginCall { marketId: M2, amount: 1 };
    rejects(&mut ctx, BOB, &remove.abi_encode(), E_REMOVE_STALE);
    // CAROL is flat with no order on M2: her margin type may change.
    set_type(&mut ctx, CAROL, M2, CROSSED);
    set_leverage(&mut ctx, ALICE, M2, 2);
    set_leverage(&mut ctx, ALICE, M2, 2);
    let raise = setLeverageCall { marketId: M2, leverage: 3 }.abi_encode();
    rejects(&mut ctx, ALICE, &raise, E_LEVERAGE_STALE);
    ok(&mut ctx, BOB, &stop_sell(M2, px(50), 1));
}

// ── C test 6 and 9: batches, the account-wide rule ───────────────────────────────────────────

/// **C test 9 (Q47).** While ALICE's CROSSED M2 leg is stale, every non-reduce-only order of
/// hers is refused: on fresh M1 (40), ISOLATED on fresh M3 (40), on M2 itself (38, first); a
/// reduce-only one passes. KEEPER, whose only stale leg is ISOLATED, is refused on M2 only.
#[test]
fn a_stale_cross_leg_puts_the_whole_account_in_reduce_only() {
    let mut ctx = make_ctx();
    let stale_at = only_m2_stale_at(&mut ctx);
    trade(&mut ctx, M2, ALICE, BOB, BUY, px(100), 10);
    trade(&mut ctx, M2, KEEPER, BOB, BUY, px(100), 10);
    set_type(&mut ctx, ALICE, M3, ISOLATED);

    at(&mut ctx, stale_at);
    rejects(&mut ctx, ALICE, &order(M1, BUY, px(90), 1, GTC), E_CROSS_STALE);
    rejects(&mut ctx, ALICE, &order(M3, BUY, px(90), 1, GTC), E_CROSS_STALE);
    rejects(&mut ctx, ALICE, &order(M2, BUY, px(90), 1, GTC), E_STALE);
    let logs = ok(&mut ctx, ALICE, &order_flags(M2, SELL, px(110), 1, GTC, RO));
    cancel(&mut ctx, ALICE, M2, evs::<OrderPlaced>(&logs)[0].orderId.0);
    let id = rest(&mut ctx, KEEPER, M1, BUY, px(90), 1);
    cancel(&mut ctx, KEEPER, M1, id);
    rejects(&mut ctx, KEEPER, &order(M2, BUY, px(90), 1, GTC), E_STALE);
}

/// **C test 6 (and B test 4's stale reasons).** A batch reports 38 and 40 per item, and the
/// account-wide verdict is re-walked per item (C3): an earlier item that closes ALICE's only
/// stale exposure lets the later ones pass. Only "none" is memoised (C4), and it short-circuits
/// the walk for the rest of the call.
#[test]
fn a_batch_reports_38_and_40_per_item_and_re_walks_a_positive_verdict() {
    let mut ctx = make_ctx();
    let stale_at = only_m2_stale_at(&mut ctx);
    trade(&mut ctx, M2, ALICE, BOB, BUY, px(100), 10);
    rest(&mut ctx, BOB, M2, BUY, px(100), 10);

    at(&mut ctx, stale_at);
    let got = batch(
        &mut ctx,
        ALICE,
        vec![
            item(M1, BUY, px(90), 1, GTC, 0),
            item(M2, BUY, px(90), 1, GTC, 0),
            item(M2, SELL, px(100), 4, IOC, 0),
            item(M3, BUY, px(90), 1, GTC, 0),
        ],
    );
    let (r38, r40) =
        (PerpBatchReason::MarketPriceStale as u8, PerpBatchReason::CrossMarketPriceStale as u8);
    assert_eq!(got, vec![(0, r40), (0, r38), (2, 0), (0, r40)], "the close fills, not the rest");
    assert!(
        !storage::stale_cross_none_memo(&mut ctx, ALICE, stale_at),
        "a positive verdict is never memoised"
    );
    // The first item closes the remaining 6 — the stale exposure is gone — so the next passes.
    let got = batch(
        &mut ctx,
        ALICE,
        vec![item(M2, SELL, px(100), 6, IOC, 0), item(M1, BUY, px(90), 1, GTC, 0)],
    );
    assert_eq!(got, vec![(2, 0), (1, 0)]);
    assert_eq!(pos(&mut ctx, ALICE, M2).amount, 0);
    assert!(storage::stale_cross_none_memo(&mut ctx, ALICE, stale_at), "\"none\" is memoised");
}

/// **C test 9 (C3) and B test 3 / 4's stale cases.** DAVE's only stale exposure is a resting bid
/// on M2: a plain order elsewhere is 40; a modify that cancels that bid first places its new
/// order. A `STOP_ON_FAILURE` modify with a resting item on the stale market reverts (Q49), and
/// an `ALLOW_FAILURE` one reports 38 for it.
#[test]
fn a_modify_that_cancels_the_stale_exposure_first_places_its_orders() {
    let mut ctx = make_ctx();
    newcomer(&mut ctx, DAVE);
    let stale_at = only_m2_stale_at(&mut ctx);
    let bid = rest(&mut ctx, DAVE, M2, BUY, px(90), 1);

    at(&mut ctx, stale_at);
    rejects(&mut ctx, DAVE, &order(M1, BUY, px(90), 1, GTC), E_CROSS_STALE);
    let modify = |mode: u8, cancels: Vec<[u8; 32]>, items: Vec<PlaceItem>| {
        modifyOrdersCall {
            mode,
            cancelOrderIds: cancels.into_iter().map(FixedBytes).collect(),
            newOrders: items,
        }
        .abi_encode()
    };
    let stop = crate::interface::MODIFY_MODE_STOP_ON_FAILURE;
    let allow = crate::interface::MODIFY_MODE_ALLOW_FAILURE;
    // Q47 is NOT pre-checked (Q49): with nothing cancelled first, a STOP_ON_FAILURE modify's M1
    // item meets 40 in the loop — a tag-0 record, not a revert.
    let r40 = PerpBatchReason::CrossMarketPriceStale as u8;
    for mode in [stop, allow] {
        let input = modify(mode, vec![], vec![item(M1, BUY, px(90), 1, GTC, 0)]);
        let out = call(&mut ctx, DAVE, &input);
        assert!(!out.reverted, "{}", revert_reason(&out));
        let r = modifyOrdersCall::abi_decode_returns(&out.bytes).unwrap();
        assert_eq!(records(&r.placeStatuses), vec![(0, r40)], "mode {mode}");
    }
    rejects(
        &mut ctx,
        DAVE,
        &modify(stop, vec![bid], vec![item(M2, BUY, px(80), 1, GTC, 0)]),
        "modifyOrders: order item 0: placeOrder: market price is stale; only reduce-only orders \
         are accepted",
    );
    let out = call(
        &mut ctx,
        DAVE,
        &modify(
            allow,
            vec![bid],
            vec![item(M2, BUY, px(80), 1, GTC, 0), item(M1, BUY, px(90), 1, GTC, 0)],
        ),
    );
    assert!(!out.reverted, "{}", revert_reason(&out));
    let r = modifyOrdersCall::abi_decode_returns(&out.bytes).unwrap();
    assert_eq!(records(&r.cancelStatuses), vec![(1, 0)]);
    let r38 = PerpBatchReason::MarketPriceStale as u8;
    assert_eq!(records(&r.placeStatuses), vec![(0, r38), (1, 0)], "the bid's cancel freed M1");
}

/// **C test 10 (Q76).** On a stale market a plain IOC / FOK / market order on the closing side, no
/// larger than the position, passes 38 and 40; one larger, on the opening side, or that can rest
/// (GTC, PostOnly) does not. `-2023` still judges by the flag. Inside a modify a closing item is
/// judged on the pre-call position by the pre-check and again in the loop, after an earlier item
/// closed the position: there it is a tag-0 record.
#[test]
fn a_plain_non_resting_close_passes_the_stale_checks() {
    let mut ctx = make_ctx();
    let stale_at = only_m2_stale_at(&mut ctx);
    trade(&mut ctx, M2, ALICE, BOB, BUY, px(100), 10);
    rest(&mut ctx, BOB, M2, BUY, px(100), 10);
    trade(&mut ctx, M1, CAROL, ALICE, SELL, px(100), 2);

    at(&mut ctx, stale_at);
    ok(&mut ctx, ALICE, &order(M2, SELL, px(100), 3, IOC));
    ok(&mut ctx, ALICE, &order(M2, SELL, px(100), 2, FOK));
    ok(&mut ctx, ALICE, &market_order(M2, SELL, 2));
    assert_eq!(pos(&mut ctx, ALICE, M2).amount, 3);
    rejects(&mut ctx, ALICE, &order(M2, SELL, px(100), 4, IOC), E_STALE);
    rejects(&mut ctx, ALICE, &order(M2, BUY, px(100), 1, IOC), E_STALE);
    rejects(&mut ctx, ALICE, &order(M2, SELL, px(100), 1, GTC), E_STALE);
    rejects(&mut ctx, ALICE, &order(M2, SELL, px(200), 1, POST_ONLY), E_STALE);
    // A close on a fresh market by an account with a stale cross leg: 40 judges it the same way.
    rest(&mut ctx, BOB, M1, BUY, px(100), 5);
    ok(&mut ctx, ALICE, &order(M1, SELL, px(100), 1, IOC));
    rejects(&mut ctx, ALICE, &order(M1, SELL, px(100), 1, GTC), E_CROSS_STALE);

    storage::mutate_account(&mut ctx, ALICE, |a| {
        a.liq_flags |= crate::types::LIQ_FLAG_IN_LIQUIDATION
    })
    .unwrap();
    let close = order(M2, SELL, px(100), 1, IOC);
    rejects(&mut ctx, ALICE, &close, crate::trading::IN_LIQUIDATION_REJECT);
    storage::mutate_account(&mut ctx, ALICE, |a| a.liq_flags = 0).unwrap();

    // Two closing IOCs of 3 in one modify: the pre-check passes both (the position is 3 before the
    // call); in the loop the first closes it, and the second would open: 38.
    let input = modifyOrdersCall {
        mode: crate::interface::MODIFY_MODE_STOP_ON_FAILURE,
        cancelOrderIds: vec![],
        newOrders: vec![item(M2, SELL, px(100), 3, IOC, 0), item(M2, SELL, px(100), 3, IOC, 0)],
    }
    .abi_encode();
    let out = call(&mut ctx, ALICE, &input);
    assert!(!out.reverted, "{}", revert_reason(&out));
    let r = modifyOrdersCall::abi_decode_returns(&out.bytes).unwrap();
    let r38 = PerpBatchReason::MarketPriceStale as u8;
    assert_eq!(records(&r.placeStatuses), vec![(2, 0), (0, r38)]);
}

// ── C tests 11–14 ────────────────────────────────────────────────────────────────────────────

/// **C test 12 (C10).** `removePositionMargin` on a stale market: a flat position keeps `no open
/// position`, a CROSSED one `-4049`; only an open ISOLATED position meets the stale text.
#[test]
fn remove_margin_keeps_its_own_texts_before_the_stale_one() {
    let mut ctx = make_ctx();
    let stale_at = only_m2_stale_at(&mut ctx);
    trade(&mut ctx, M2, KEEPER, BOB, BUY, px(100), 10);
    at(&mut ctx, stale_at);
    let remove = removePositionMarginCall { marketId: M2, amount: 1 }.abi_encode();
    rejects(&mut ctx, CAROL, &remove, "removePositionMargin: no open position");
    let crossed = "removePositionMargin: -4049 Remove margin only support for isolated position.";
    rejects(&mut ctx, ALICE, &remove, crossed);
    rejects(&mut ctx, KEEPER, &remove, E_REMOVE_STALE);
}

/// **C test 13 (C16).** A member of the market index naming no market is an `[INVARIANT]` reject
/// of the walk — on a placement and on money out — and the call-scoped "none" memo short-circuits
/// the walk until the next call.
#[test]
fn a_corrupt_index_member_is_an_invariant_reject_of_the_walk() {
    let mut ctx = make_ctx();
    push_all(&mut ctx, T0);
    storage::begin_perp_call(&mut ctx);
    assert_eq!(crate::margin::view::stale_cross_market(&mut ctx, ALICE).unwrap(), None);
    let orphan = crate::types::PerpPosition {
        amount: 1,
        ..crate::margin::margin_type::never_set_position()
    };
    storage::save_position(&mut ctx, ALICE, 99, &orphan, AccountUpdateReason::Adjustment).unwrap();
    assert!(storage::load_user_markets(&mut ctx, ALICE).unwrap().contains(&99));
    assert_eq!(
        crate::margin::view::stale_cross_market(&mut ctx, ALICE).unwrap(),
        None,
        "the memoised \"none\" holds for the rest of the call"
    );
    let _ = JournalTr::take_logs(ctx.journal_mut());
    let e = "[INVARIANT] stale-price guard: user market index holds unknown market 99";
    let out = call(&mut ctx, ALICE, &order(M1, BUY, px(90), 1, GTC));
    assert_eq!((out.reverted, revert_reason(&out).as_str()), (true, e));
    let out = call(&mut ctx, ALICE, &transfer_out(1));
    assert_eq!((out.reverted, revert_reason(&out).as_str()), (true, e));
}

/// **C test 14 (N1).** On a stale market the status and the order's own decode report first —
/// an invalid side, orderType, tif or `(type, tif)` pair (18 / 19 / 20 / 32), a halted (17) or
/// reduce-only (36) market — then the stale check (38), before the size and price checks and the
/// minimum notional.
#[test]
fn the_stale_check_sits_after_the_decode_and_before_the_size_checks() {
    let mut ctx = make_ctx();
    let stale_at = only_m2_stale_at(&mut ctx);
    at(&mut ctx, stale_at);
    let with = |side: u8, price: u64, qty: u64, order_type: u8, tif: u8| {
        placeOrderCall {
            marketId: M2,
            side,
            price,
            quantity: qty,
            orderType: order_type,
            tif,
            clientOrderId: FixedBytes::default(),
            flags: 0,
        }
        .abi_encode()
    };
    rejects(&mut ctx, KEEPER, &with(2, px(90), 1, 0, GTC), "placeOrder: invalid side");
    rejects(&mut ctx, KEEPER, &with(BUY, px(90), 1, 7, GTC), "placeOrder: invalid orderType");
    rejects(&mut ctx, KEEPER, &with(BUY, px(90), 1, 0, 9), "placeOrder: invalid tif");
    rejects(
        &mut ctx,
        KEEPER,
        &with(BUY, 0, 1, MARKET, FOK),
        "placeOrder: tif not allowed for market order",
    );
    // Before the size and price checks, and the minimum notional.
    rejects(&mut ctx, KEEPER, &with(BUY, px(90), 0, 0, GTC), E_STALE);
    rejects(&mut ctx, KEEPER, &with(BUY, 0, 1, 0, GTC), E_STALE);
    rejects(&mut ctx, KEEPER, &with(BUY, px(90), 2_000_000, 0, GTC), E_STALE);
    let min = setMarketMinNotionalCall { marketId: M2, minNotional: 1_000 * USD as u64 };
    ok(&mut ctx, ADMIN, &min.abi_encode());
    rejects(&mut ctx, KEEPER, &with(BUY, px(90), 1, 0, GTC), E_STALE);
    set_status(&mut ctx, M2, 1);
    let plain = with(BUY, px(90), 1, 0, GTC);
    rejects(&mut ctx, KEEPER, &plain, crate::trading::MARKET_REDUCE_ONLY_REJECT);
    set_status(&mut ctx, M2, 2);
    rejects(&mut ctx, KEEPER, &plain, crate::trading::MARKET_HALTED_REJECT);
}

/// **C test 7 (Q38).** `Market.mark_ts` mirrors `IndexPriceState::mark_ts()` after every kind of
/// push — normal (a stamp ahead, behind, or in the stored window), from the book, halted (market
/// or global), resumed — over a seeded random sequence on M3, every push through the shell.
#[test]
fn the_mark_window_mirror_follows_every_push() {
    let mut ctx = make_ctx();
    let mut rng = Rng(0x0046_c0de_57a1_e000);
    let mut t = T0;
    at(&mut ctx, t);
    push(&mut ctx, M3, px(100), t);
    let mut halted = false;
    let (mut normal, mut book, mut frozen) = (0u32, 0u32, 0u32);
    for step in 0..400u32 {
        t += rng.below(40);
        at(&mut ctx, t);
        match rng.below(10) {
            0 => {
                halted = !halted;
                set_status(&mut ctx, M3, if halted { 2 } else { 0 });
            }
            1 => {
                let g = if rng.below(2) == 0 { 2 } else { 0 };
                ok(&mut ctx, ADMIN, &setGlobalStatusCall { status: g }.abi_encode());
            }
            2..=3 => {
                ok(&mut ctx, ADMIN, &updateIndexPriceFromBookCall { marketId: M3 }.abi_encode());
                book += 1;
            }
            _ => {
                // A stamp up to 60 s ahead or up to 120 s behind the block.
                let stamp = (t + 60).saturating_sub(rng.below(180));
                push(&mut ctx, M3, px(90) + rng.below(px(20)), stamp);
                normal += 1;
            }
        }
        let m3 = storage::load_market_ref(&mut ctx, M3).unwrap().unwrap();
        let effective_halted =
            storage::effective_trading_status(&mut ctx, &m3).unwrap().is_halted();
        frozen += effective_halted as u32;
        let market = storage::load_market(&mut ctx, M3).unwrap().unwrap();
        let state = storage::load_index_price_state(&mut ctx, M3).unwrap();
        assert_eq!(market.mark_ts, state.mark_ts(), "step {step}: the mirror");
    }
    assert!(normal > 100 && book > 30 && frozen > 30, "coverage {normal} / {book} / {frozen}");
}

/// **C test 11 (Q47's cost).** Before an opening order the walk loads nothing the margin fold
/// does not load anyway: on a cold block, the walk then the fold reads exactly what the fold alone
/// reads — cross or isolated. And a 64-item batch of an account with no stale member walks once:
/// its "none" is memoised for the call.
#[cfg(feature = "fault-inject")]
#[test]
fn the_walk_adds_no_storage_read_beyond_the_folds_own() {
    use crate::host::InMemoryHost;
    fn reads(h: &mut InMemoryHost, user: Address, walk: bool) -> u64 {
        storage::begin_perp_call(h);
        let _armed = crate::fault::arm_read(u64::MAX);
        if walk {
            assert_eq!(crate::margin::view::stale_cross_market(h, user).unwrap(), None);
        }
        crate::margin::view::cross_fold_checked(h, user, None, None, None).unwrap();
        crate::fault::read_hits()
    }
    let mut h = InMemoryHost::new(T0);
    storage::save_admin(&mut h, ADMIN).unwrap();
    storage::save_oracle(&mut h, ADMIN).unwrap();
    for m in MARKETS {
        crate::tests::save_live_market(&mut h, &market(m)).unwrap();
    }
    for u in [ALICE, BOB] {
        let a = UserAccount { perp_wallet_balance: i128::from(WALLET), ..UserAccount::default() };
        storage::save_account(&mut h, u, a, AccountUpdateReason::Adjustment).unwrap();
    }
    let run = |h: &mut InMemoryHost, from: Address, input: &[u8]| {
        let out = run_perp_dex_call(input, 30_000_000, from, U256::ZERO, false, h).unwrap();
        assert!(!out.reverted, "{}", revert_reason(&out));
        h.commit_tx();
    };
    for m in MARKETS {
        run(&mut h, BOB, &setMarginTypeCall { marketId: m, marginType: ISOLATED }.abi_encode());
    }
    // ALICE: CROSSED longs on M1 and M2, an ISOLATED one on M3, a resting bid on M1.
    run(&mut h, ALICE, &setMarginTypeCall { marketId: M3, marginType: ISOLATED }.abi_encode());
    for m in MARKETS {
        run(&mut h, BOB, &order(m, SELL, px(100), 2, GTC));
        run(&mut h, ALICE, &order(m, BUY, px(100), 2, IOC));
    }
    run(&mut h, ALICE, &order(M1, BUY, px(90), 1, GTC));
    h.end_block();
    let copy = |h: &InMemoryHost| {
        let mut c = InMemoryHost::new(h.now);
        c.committed = h.committed.clone();
        c
    };
    for user in [ALICE, BOB] {
        let (with, without) = (reads(&mut copy(&h), user, true), reads(&mut copy(&h), user, false));
        assert!(without > 0, "{user}: a cold fold reads");
        assert_eq!(with, without, "{user}: the walk read something the fold does not");
    }

    // A 64-item batch of resting bids walks once.
    let items = (0..64).map(|i| item(M1, BUY, px(50) + i, 1, GTC, 0)).collect();
    let mut h2 = copy(&h);
    run(&mut h2, ALICE, &batchPlaceOrdersCall { orders: items }.abi_encode());
    assert!(storage::stale_cross_none_memo(&mut h2, ALICE, T0), "the walk's \"none\" is memoised");
}

// ── Q48: isolated liquidation outside a push ─────────────────────────────────────────────────

/// KEEPER: an ISOLATED 3x long of 10 @ $100 against BOB on M1, pushed at `T0`; its stored mark
/// then set to $70 in the same window (a fixture: no push liquidates it) and the drain bit set.
/// Underwater at $70: equity $33.33 − $300 < 0.
fn underwater_isolated_long(ctx: &mut TestCtx) {
    push_all(ctx, T0);
    set_leverage(ctx, KEEPER, M1, 3);
    trade(ctx, M1, KEEPER, BOB, BUY, px(100), 10);
    storage::save_mark(ctx, M1, px(70), T0).unwrap();
}

/// **Q48 test 1 (and F test 6).** A drain at `mark_ts + 3P` liquidates an underwater ISOLATED
/// position; one second later it passes the position over — no liquidation, no flag, the bit
/// cleared, and a `SweepBacklog` with bit 5 (value 32) and `moreRemaining = false` — and the
/// next push liquidates it at its fresh mark.
#[test]
fn a_drain_passes_an_isolated_position_over_past_three_intervals() {
    let mut ctx = make_ctx();
    underwater_isolated_long(&mut ctx);
    at(&mut ctx, T0 + LIQ_AGE);
    let (more, logs) = drain(&mut ctx, M1);
    assert!(!more);
    assert_eq!(evs::<Liquidation>(&logs).len(), 1, "3 intervals old: still a price");
    assert_eq!(pos(&mut ctx, KEEPER, M1).amount, 0);
    assert_eq!(backlog(&logs), vec![(M1, false, 0, 0)], "the closing row of the drained bit");

    let mut ctx = make_ctx();
    underwater_isolated_long(&mut ctx);
    at(&mut ctx, T0 + LIQ_AGE + 1);
    let (more, logs) = drain(&mut ctx, M1);
    assert!(!more, "no deferral: a keeper's loop ends at once");
    assert!(evs::<Liquidation>(&logs).is_empty());
    assert_eq!(pos(&mut ctx, KEEPER, M1).amount, 10, "passed over");
    assert!(!pos(&mut ctx, KEEPER, M1).liq_quarantined);
    assert_eq!(deferred_of(&mut ctx, M1), 0, "the bit is cleared");
    assert_eq!(backlog(&logs), vec![(M1, false, STALE_BIT, 0)]);
    let row = &evs::<SweepBacklog>(&logs)[0];
    assert_eq!((row.liquidationSteps, row.placingFires, row.noopFires), (0, 0, 0), "no budget");
    // Between 3 and 5 intervals: users still trade there (the placement guard's 5).
    let id = rest(&mut ctx, CAROL, M1, BUY, px(60), 1);
    cancel(&mut ctx, CAROL, M1, id);
    // The next push judges it at a fresh mark.
    let logs = push(&mut ctx, M1, px(70), T0 + 60);
    assert_eq!(evs::<Liquidation>(&logs).len(), 1);
    assert_eq!(pos(&mut ctx, KEEPER, M1).amount, 0);
}

/// **Q48 test 1, the budget (C5).** The pass-over comes BEFORE the budget check, so an ISOLATED
/// candidate at a stale mark is passed over even after the drain's 50 steps are spent, and is never
/// counted unchecked. M1 is drained at `T0 + 46` (its mark 46 s old, M2's 1 s). Its registry holds
/// thirteen CROSSED accounts, each long 1 on M1 and 10 on M2 with a bid resting on M1, M2 and M3,
/// below maintenance at M2's $60: each episode spends 3 cancels and 1 close (the stale M1 leg is
/// skipped; the M2 close into MAKER's $59 bid makes it healthy) — 48 steps for twelve, and the
/// thirteenth runs out in its cancels. Then KEEPER, an underwater ISOLATED long: passed over, not
/// liquidated, not flagged, and not a stop. Then a fourteenth CROSSED account: the sweep stops
/// there, so `uncheckedPositions` counts it and what follows, never KEEPER.
#[test]
fn a_stale_isolated_candidate_after_the_budget_ran_out_is_passed_over_not_counted() {
    use crate::interface::SWEEP_LEG_LIQUIDATIONS;
    let cross = |k: u8| Address::from([0xD0 + k; 20]);
    let mut ctx = make_ctx();
    push_all(&mut ctx, T0);
    set_leverage(&mut ctx, KEEPER, M1, 3);
    for k in 1..=14u8 {
        if k == 14 {
            trade(&mut ctx, M1, KEEPER, CAROL, BUY, px(100), 10);
        }
        let x = cross(k);
        newcomer(&mut ctx, x);
        trade(&mut ctx, M1, x, BOB, BUY, px(100), 1);
        trade(&mut ctx, M2, x, CAROL, BUY, px(100), 10);
        for m in MARKETS {
            rest(&mut ctx, x, m, BUY, px(50), 1);
        }
    }
    rest(&mut ctx, MAKER, M2, BUY, px(59), 200);
    // M1 at $70, still in its T0 window; M2 at $60, fresh. Each CROSSED account: E = 480 − 30 −
    // 400 = 50 against a maintenance well above it; KEEPER under water at $70.
    storage::save_mark(&mut ctx, M1, px(70), T0).unwrap();
    storage::save_mark(&mut ctx, M2, px(60), T0 + LIQ_AGE).unwrap();
    for k in 1..=14u8 {
        set_wallet(&mut ctx, cross(k), usd(480));
    }
    let reg = storage::load_position_registry(&mut ctx, M1).unwrap();
    let at_of = |u: Address| reg.iter().position(|r| *r == u).unwrap();
    assert!(at_of(cross(13)) < at_of(KEEPER) && at_of(KEEPER) < at_of(cross(14)));
    let unchecked = u32::try_from(reg.len() - at_of(cross(14))).unwrap();

    at(&mut ctx, T0 + LIQ_AGE + 1);
    let (more, logs) = drain(&mut ctx, M1);
    assert!(more, "the budget stop is a deferral");
    let liq: Vec<(Address, u64)> =
        evs::<Liquidation>(&logs).iter().map(|l| (l.user, l.marketId)).collect();
    let want: Vec<(Address, u64)> = (1..=12).map(|k| (cross(k), M2)).collect();
    assert_eq!(liq, want, "twelve M2 closes, the stale M1 legs skipped");
    assert!(flagged(&mut ctx, cross(13)), "out of budget in its cancels");
    assert!(!flagged(&mut ctx, cross(14)), "never reached");
    assert_eq!(pos(&mut ctx, KEEPER, M1).amount, 10, "passed over");
    assert!(!pos(&mut ctx, KEEPER, M1).liq_quarantined);
    let rows = evs::<SweepBacklog>(&logs);
    assert_eq!(rows.len(), 1);
    let r = &rows[0];
    assert_eq!(
        (r.moreRemaining, r.deferredLegs, r.uncheckedPositions, r.liquidationSteps),
        (true, SWEEP_LEG_LIQUIDATIONS | STALE_BIT, unchecked, 50),
        "KEEPER is not counted: the stop is the account after it"
    );
}

/// **F test 6 (C5).** A registry entry whose position is already FLAT is nothing left unexamined:
/// passed over like any ISOLATED candidate past 3 intervals, it does not set bit 5 — the drain's
/// row is the drained bit's closing row alone. (In production an earlier candidate's ADL in the
/// same sweep can leave one; here the registry is written as it would then be read.)
#[test]
fn a_flat_registry_entry_passed_over_does_not_set_bit_5() {
    let mut ctx = make_ctx();
    push_all(&mut ctx, T0);
    let key = perp_core::keys::position_registry_key(M1);
    storage::store_blob(&mut ctx, key, CAROL.as_slice()).unwrap();
    assert_eq!(storage::load_position_registry(&mut ctx, M1).unwrap(), vec![CAROL]);
    assert_eq!(pos(&mut ctx, CAROL, M1).amount, 0, "flat");
    at(&mut ctx, T0 + LIQ_AGE + 1);
    let (more, logs) = drain(&mut ctx, M1);
    assert!(!more);
    assert_eq!(backlog(&logs), vec![(M1, false, 0, 0)], "the closing row, no bit 5");
}

/// **Q48 test 2.** `liquidate()` of a liquidatable ISOLATED position at a stale mark is refused,
/// write-free; `no open position` and `above maintenance` keep their texts; a FLAGGED account
/// takes the episode instead (here it has no cross position left: the episode un-flags it).
#[test]
fn liquidate_refuses_an_isolated_position_at_a_stale_mark() {
    let mut ctx = make_ctx();
    underwater_isolated_long(&mut ctx);
    at(&mut ctx, T0 + LIQ_AGE + 1);
    rejects(&mut ctx, ADMIN, &liquidate(KEEPER, M1), E_LIQ_STALE);
    rejects(&mut ctx, ADMIN, &liquidate(CAROL, M1), "liquidate: no open position");
    let above = "liquidate: position is above maintenance margin";
    rejects(&mut ctx, ADMIN, &liquidate(BOB, M1), above);
    storage::mutate_account(&mut ctx, KEEPER, |a| {
        a.liq_flags |= crate::types::LIQ_FLAG_IN_LIQUIDATION
    })
    .unwrap();
    ok(&mut ctx, ADMIN, &liquidate(KEEPER, M1));
    assert!(!flagged(&mut ctx, KEEPER), "the episode ran: no cross position, the flag ends");
    assert_eq!(pos(&mut ctx, KEEPER, M1).amount, 10, "and closed nothing at the stale mark");
}

/// **Q48 test 4 (C14).** A push is never affected: one carrying an OLD stamp accepted late
/// judges at the mark it just computed, however old its window, and liquidates.
#[test]
fn a_push_with_an_old_stamp_still_liquidates() {
    let mut ctx = make_ctx();
    underwater_isolated_long(&mut ctx);
    at(&mut ctx, T0 + 1_000);
    let logs = push(&mut ctx, M1, px(70), T0 + 600);
    assert!(staleness(&mut ctx, M1).0, "its window is 400 s old");
    assert_eq!(evs::<Liquidation>(&logs).len(), 1);
    assert!(backlog(&logs).is_empty(), "a push's sweep passes nothing over");
}

/// **Q48 test 6 (C7, C12; F test 6).** The shared rule is 3 intervals for both kinds. A cross
/// episode run by a DRAIN flags the account and cancels its orders (existing behaviour), closes
/// the fresh leg and skips the stale one — and the drain's row carries bit 5. A push whose
/// episode skips a stale leg reports it too.
#[test]
fn a_cross_episode_that_skips_a_stale_leg_sets_bit_5() {
    assert_eq!(crate::risk::cross_liquidation::STALE_MULT, 3);
    let mut mk = market(M1);
    mk.mark_ts = T0;
    assert!(!crate::risk::cross_liquidation::liq_mark_is_stale(&mk, T0 + LIQ_AGE));
    assert!(crate::risk::cross_liquidation::liq_mark_is_stale(&mk, T0 + LIQ_AGE + 1));

    for via_push in [false, true] {
        let mut ctx = make_ctx();
        push_all(&mut ctx, T0);
        trade(&mut ctx, M1, ALICE, BOB, BUY, px(100), 10);
        trade(&mut ctx, M2, ALICE, CAROL, BUY, px(100), 10);
        let resting = rest(&mut ctx, ALICE, M3, BUY, px(50), 1);
        set_wallet(&mut ctx, ALICE, usd(500));
        at(&mut ctx, T0 + 50);
        let logs = if via_push {
            push(&mut ctx, M1, px(60), T0 + 50)
        } else {
            // The crash already stored (window T0 + 45: fresh), the drain bit set.
            storage::save_mark(&mut ctx, M1, px(60), T0 + 45).unwrap();
            drain(&mut ctx, M1).1
        };
        assert_eq!(evs::<CrossLiquidationStarted>(&logs).len(), 1, "push {via_push}");
        let cancelled: Vec<_> = evs::<OrderCancelled>(&logs).iter().map(|c| c.orderId.0).collect();
        assert_eq!(cancelled, vec![resting], "the episode cancels first (C12)");
        let liq: Vec<u64> = evs::<Liquidation>(&logs).iter().map(|l| l.marketId).collect();
        assert_eq!(liq, vec![M1], "M2's 50 s old mark: skipped");
        assert_eq!(pos(&mut ctx, ALICE, M2).amount, 10);
        let rows = backlog(&logs);
        assert_eq!(rows.len(), 1, "push {via_push}");
        assert_eq!((rows[0].0, rows[0].2 & STALE_BIT), (M1, STALE_BIT), "push {via_push}");
        assert!(!rows[0].1, "bit 5 is not a deferral");
    }
}

// ── F: the row's place and the quiet cases ───────────────────────────────────────────────────

/// **F test 3 and 4.** No row when there is nothing to say: a clean push, the drain's fast path, a
/// halted push and a halted drain. On a funding boundary the row comes LAST, after
/// `FundingRateComputed`.
#[test]
fn the_backlog_row_is_rare_and_last() {
    let mut ctx = make_ctx();
    push_all(&mut ctx, T0);
    let logs = push(&mut ctx, M1, px(100), T0 + 15);
    assert!(backlog(&logs).is_empty(), "a clean push");
    let out = call(&mut ctx, KEEPER, &drainDeferredWorkCall { marketId: M1 }.abi_encode());
    assert!(!out.reverted);
    assert!(backlog(&JournalTr::take_logs(ctx.journal_mut())).is_empty(), "the fast path");
    set_status(&mut ctx, M1, 2);
    storage::save_deferred_work(&mut ctx, M1, true).unwrap();
    at(&mut ctx, T0 + 30);
    let logs = push(&mut ctx, M1, px(100), T0 + 30);
    assert!(backlog(&logs).is_empty(), "a halted push");
    let (more, logs) = drain(&mut ctx, M1);
    assert!(!more && backlog(&logs).is_empty(), "a halted drain");
    set_status(&mut ctx, M1, 0);

    // A funding market whose bit is set: the boundary push ends with the closing row.
    let mut m = storage::load_market(&mut ctx, M2).unwrap().unwrap();
    m.funding_interval = 60;
    storage::save_market(&mut ctx, &m).unwrap();
    at(&mut ctx, T0 + 45);
    push(&mut ctx, M2, px(100), T0 + 45);
    storage::save_deferred_work(&mut ctx, M2, true).unwrap();
    at(&mut ctx, T0 + 105);
    let logs = push(&mut ctx, M2, px(100), T0 + 105);
    let topics: Vec<_> = logs.iter().map(|l| l.data.topics()[0]).collect();
    let funding = crate::interface::IPerpDex::FundingRateComputed::SIGNATURE_HASH;
    assert!(topics.contains(&funding), "the epoch closed");
    assert_eq!(topics.last(), Some(&SweepBacklog::SIGNATURE_HASH), "the row is the last log");
    assert_eq!(backlog(&logs), vec![(M2, false, 0, 0)]);
}

/// **F test 4, at the shell.** The row is the HANDLER's last log, not the call's: the call shell
/// (`run_perp_dex_call`) drains the coalesced `AccountBalanceChanged` snapshots after the
/// dispatch, so a mark that survives the handler follows the row. Here an ISOLATED liquidation's
/// clearance fee (`InsuranceClear`, after the close published its owner) is that mark — on a push
/// and on a `drainDeferredWork`, each ending with the closing row of the `deferredWork` bit it
/// found.
#[test]
fn end_of_call_account_snapshots_follow_the_backlog_row() {
    for via_push in [false, true] {
        let mut ctx = make_ctx();
        underwater_isolated_long(&mut ctx);
        set_fee_rate(&mut ctx, M1, 5_000);
        at(&mut ctx, T0 + 15);
        let logs = if via_push {
            storage::save_deferred_work(&mut ctx, M1, true).unwrap();
            let _ = JournalTr::take_logs(ctx.journal_mut());
            push(&mut ctx, M1, px(70), T0 + 15)
        } else {
            drain(&mut ctx, M1).1
        };
        assert_eq!(evs::<Liquidation>(&logs).len(), 1, "push {via_push}");
        assert_eq!(pos(&mut ctx, KEEPER, M1).amount, 0, "push {via_push}");
        let fee = evs::<InsuranceFundChanged>(&logs).last().map(|e| e.delta);
        assert!(fee.is_some_and(|d| d > 0), "a clearance fee was charged (push {via_push})");
        assert_eq!(backlog(&logs), vec![(M1, false, 0, 0)], "the closing row (push {via_push})");

        let topics: Vec<_> = logs.iter().map(|l| l.data.topics()[0]).collect();
        let row = topics.iter().position(|t| *t == SweepBacklog::SIGNATURE_HASH).unwrap();
        let tail = &logs[row + 1..];
        assert!(!tail.is_empty(), "a snapshot follows the row (push {via_push})");
        let snapshots = evs::<AccountBalanceChanged>(tail);
        assert_eq!(snapshots.len(), tail.len(), "only snapshots follow it (push {via_push})");
        assert!(
            snapshots.iter().any(|s| s.user == KEEPER && s.reason == INSURANCE_CLEAR),
            "the liquidated owner's clearance-fee row (push {via_push})"
        );
    }
}
