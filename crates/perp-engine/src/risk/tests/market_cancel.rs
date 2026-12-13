//! v44 V5b — the market-wide cancel (`docs/perpdex-v44-spec.md` §2.8 Q40–Q49, §5.8, §6.8, §7.2
//! V5b; owner decisions 2026-12-13 「5.都做吧」 and Q41 「1. 同意」).
//!
//! `cancelMarketOrders(marketId)`: the admin, or the guardian, cancels every order of a HALTED
//! market — at most 256 LIVE removals per call, stale ids free, no stored cursor — walking asks far
//! → near, bids far → near, the fixed trigger index (up, then down) and the trailing structure
//! (SELL, then BUY), every order with reason 13. A call that cancelled anything emits one
//! `MarketOrdersCancelled`; the call that ends `done` resets the price2 basis. Corrupt state is
//! `[INVARIANT]` and reverts the call.
//!
//! Every call goes through the full shell (the write-then-revert tripwire watching), except the
//! level-drain helper's unit test. The fault rollback is `undo_backstop`'s and `fault_sweep`'s; a
//! cross episode from another market cancelling between two calls is
//! `cross_liquidation::market_cancel`'s; the trailing structure's own consistency after a drain is
//! the trailing suite's.

use super::cancel_all::{
    aggregates, arm, call, fixture, fund, ok, open_algo_orders, open_orders, reason, rest,
    take_book, tick, writes, BID, BUY, CP, RO, SELL,
};
use super::*;
use crate::interface::IPerpDex::{
    cancelAllOrdersCall, cancelMarketOrdersCall, cancelOrderCall, setGlobalStatusCall,
    setGuardianAddressCall, setMarketManagerAddressCall, setMarketStatusCall,
    setOracleAddressCall, AlgoOrderCancelled, MarkPriceUpdated, MarketOrdersCancelled,
    OrderCancelled,
};
use crate::risk::MAX_MARKET_CANCEL_PER_CALL;
use crate::storage::keys::{
    price_basis_ewma_key, price_basis_window_key, trail_link_key, trail_pending_level_key,
};
use crate::trading::algo::trailing;
use crate::types::{AlgoOrderType, PriceBasisEwma, BASIS_MODE_EWMA, BASIS_MODE_WINDOW};

const GUARDIAN: Address = address!("9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a");
const STRANGER: Address = address!("5555555555555555555555555555555555555555");
const MARKET_CANCEL: u8 = CancelReason::MarketCancel as u8;

const E_ROLE: &str = "not authorised: caller is not admin or guardian";
const E_NOT_HALTED: &str = "cancelMarketOrders: market is not halted";
const E_UNKNOWN: &str = "cancelMarketOrders: unknown market";

// ── helpers ──────────────────────────────────────────────────────────────────────────────────

/// `cancel_all::fixture(alice_long)` (the widest band, MAKER / KEEPER / WHALE funded, ALICE a 1x
/// long) with GUARDIAN installed.
fn world(alice_long: i64) -> TestCtx {
    let mut ctx = fixture(alice_long);
    JournalTr::load_account(ctx.journal_mut(), GUARDIAN).unwrap();
    ok(&mut ctx, ADMIN, &setGuardianAddressCall { guardian: GUARDIAN }.abi_encode());
    ctx
}

/// The market's own status and the global one, thrown by the GUARDIAN (0 = leave it).
fn statuses(ctx: &mut TestCtx, market: u8, global: u8) {
    if market != 0 {
        ok(ctx, GUARDIAN, &setMarketStatusCall { marketId: MARKET_ID, status: market }.abi_encode());
    }
    if global != 0 {
        ok(ctx, GUARDIAN, &setGlobalStatusCall { status: global }.abi_encode());
    }
}

fn halt(ctx: &mut TestCtx) {
    statuses(ctx, 2, 0);
}

fn resume(ctx: &mut TestCtx) {
    ok(ctx, GUARDIAN, &setMarketStatusCall { marketId: MARKET_ID, status: 0 }.abi_encode());
}

fn input(market_id: u64) -> Vec<u8> {
    cancelMarketOrdersCall { marketId: market_id }.abi_encode()
}

/// `cancelMarketOrders(MARKET_ID)` by `caller`, which must succeed: `(orders, algo, done)`, the
/// writes it made and its logs.
fn cancel_market(ctx: &mut TestCtx, caller: Address) -> ((u32, u32, bool), u64, Vec<primitives::Log>) {
    let w = writes(ctx);
    let (ret, logs) = ok(ctx, caller, &input(MARKET_ID));
    let r = cancelMarketOrdersCall::abi_decode_returns(&ret).unwrap();
    ((r.cancelledOrders, r.cancelledAlgoOrders, r.done), writes(ctx) - w, logs)
}

/// A refusal with exactly `text`: no write, no log.
fn refused(ctx: &mut TestCtx, caller: Address, input: &[u8], text: &str) {
    let w = writes(ctx);
    let (out, logs) = call(ctx, caller, input);
    assert!(out.reverted, "expected `{text}`, the call succeeded");
    assert_eq!(reason(&out), text);
    assert_eq!(writes(ctx), w, "{text}: a write");
    assert!(logs.is_empty(), "{text}: a log");
}

/// `(user, id)` of every `OrderCancelled` in `logs`, in order — each with reason 13.
fn book_cancels(logs: &[primitives::Log]) -> Vec<(Address, [u8; 32])> {
    decode_events::<OrderCancelled>(logs)
        .into_iter()
        .map(|e| {
            assert_eq!((e.marketId, e.reason), (MARKET_ID, MARKET_CANCEL));
            (e.user, e.orderId.0)
        })
        .collect()
}

/// `(user, id)` of every `AlgoOrderCancelled` in `logs`, in order — each with reason 13.
fn algo_cancels(logs: &[primitives::Log]) -> Vec<(Address, [u8; 32])> {
    decode_events::<AlgoOrderCancelled>(logs)
        .into_iter()
        .map(|e| {
            assert_eq!((e.marketId, e.reason), (MARKET_ID, MARKET_CANCEL));
            (e.user, e.algoId.0)
        })
        .collect()
}

/// Every `MarketOrdersCancelled` in `logs`: `(marketId, orders, algo, done, by)`.
fn summaries(logs: &[primitives::Log]) -> Vec<(u64, u32, u32, bool, Address)> {
    decode_events::<MarketOrdersCancelled>(logs)
        .into_iter()
        .map(|e| (e.marketId, e.cancelledOrders, e.cancelledAlgoOrders, e.done, e.by))
        .collect()
}

fn user(i: usize) -> Address {
    let mut b = [0u8; 20];
    b[0] = 0x6b;
    b[12..].copy_from_slice(&(i as u64).to_be_bytes());
    Address::from(b)
}

/// `n` funded users, each resting 13 single-lot bids (9_400 … 9_520) then 12 single-lot asks
/// (10_100 … 10_210), user after user — so every level is shared, FIFO by user. Returns the
/// `(owner, id)` order the drain must cancel them in: asks highest level first, then bids lowest
/// level first, FIFO within a level.
fn seed_book(ctx: &mut TestCtx, n: usize) -> Vec<(Address, [u8; 32])> {
    let (mut bids, mut asks) = (Vec::new(), Vec::new());
    for i in 0..n {
        let u = user(i);
        fund(ctx, u);
        for j in 0..13u64 {
            let price = 9_400 + 10 * j;
            bids.push((price, bids.len(), u, rest(ctx, u, BUY, price, 1)));
        }
        for j in 0..12u64 {
            let price = 10_100 + 10 * j;
            asks.push((price, asks.len(), u, rest(ctx, u, SELL, price, 1)));
        }
    }
    asks.sort_by_key(|&(price, seq, _, _)| (std::cmp::Reverse(price), seq));
    bids.sort_by_key(|&(price, seq, _, _)| (price, seq));
    asks.into_iter().chain(bids).map(|(_, _, u, id)| (u, id)).collect()
}

fn book_is_empty(ctx: &mut TestCtx) -> bool {
    storage::load_bid_prices(ctx, MARKET_ID).unwrap().is_empty()
        && storage::load_ask_prices(ctx, MARKET_ID).unwrap().is_empty()
        && storage::load_best_bid(ctx, MARKET_ID).unwrap() == 0
        && storage::load_best_ask(ctx, MARKET_ID).unwrap() == 0
}

fn blob(ctx: &mut TestCtx, key: primitives::B256) -> Vec<u8> {
    storage::load_blob(ctx, key).unwrap()
}

// ── §7.2 V5b item 1: the role matrix ─────────────────────────────────────────────────────────

/// **The admin and the guardian may; nobody else** (Q40). With no guardian set, only the admin
/// passes: the would-be guardian and the zero address are refused. Once set, the guardian passes
/// (the summary event names who called), and the market manager, the oracle, a trader and a
/// stranger are refused — all before any write. Revoking the guardian (zero) takes the power away
/// again. Refusal order (Q41): the calldata, then the role, then the market, then the status.
#[test]
fn only_the_admin_or_the_guardian_may_cancel_a_market() {
    const ORACLE_ROLE: Address = address!("c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1");
    const MANAGER_ROLE: Address = address!("d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1");
    let mut ctx = fixture(10);
    for a in [GUARDIAN, STRANGER, ORACLE_ROLE, MANAGER_ROLE] {
        JournalTr::load_account(ctx.journal_mut(), a).unwrap();
    }
    rest(&mut ctx, ALICE, BUY, 9_900, 1);
    ok(&mut ctx, ADMIN, &setMarketStatusCall { marketId: MARKET_ID, status: 2 }.abi_encode());
    // No guardian: the admin only.
    for who in [GUARDIAN, STRANGER, Address::ZERO] {
        refused(&mut ctx, who, &input(MARKET_ID), E_ROLE);
    }
    // The refusal order: calldata before the role, the role before the market, the market before
    // the status.
    refused(&mut ctx, STRANGER, &cancelMarketOrdersCall::SELECTOR, "cancelMarketOrders: invalid calldata");
    refused(&mut ctx, STRANGER, &input(99), E_ROLE);
    refused(&mut ctx, ADMIN, &input(99), E_UNKNOWN);

    // The roles: a guardian, an oracle and a market manager of their own.
    ok(&mut ctx, ADMIN, &setGuardianAddressCall { guardian: GUARDIAN }.abi_encode());
    ok(&mut ctx, ADMIN, &setOracleAddressCall { oracle: ORACLE_ROLE }.abi_encode());
    ok(&mut ctx, ADMIN, &setMarketManagerAddressCall { manager: MANAGER_ROLE }.abi_encode());
    for who in [MANAGER_ROLE, ORACLE_ROLE, ALICE, STRANGER, Address::ZERO] {
        refused(&mut ctx, who, &input(MARKET_ID), E_ROLE);
    }
    let (got, _, logs) = cancel_market(&mut ctx, GUARDIAN);
    assert_eq!(got, (1, 0, true));
    assert_eq!(summaries(&logs), vec![(MARKET_ID, 1, 0, true, GUARDIAN)]);
    resume(&mut ctx);
    rest(&mut ctx, ALICE, BUY, 9_900, 1);
    halt(&mut ctx);
    let (got, _, logs) = cancel_market(&mut ctx, ADMIN);
    assert_eq!(got, (1, 0, true));
    assert_eq!(summaries(&logs), vec![(MARKET_ID, 1, 0, true, ADMIN)]);
    // Revoked: the former guardian is a stranger again.
    ok(&mut ctx, ADMIN, &setGuardianAddressCall { guardian: Address::ZERO }.abi_encode());
    refused(&mut ctx, GUARDIAN, &input(MARKET_ID), E_ROLE);
}

// ── §7.2 V5b item 2: halted only ─────────────────────────────────────────────────────────────

/// **Only a HALTED market** (Q41, owner-confirmed): its EFFECTIVE status must be halted — its own
/// halt, or the global one. Normal and reduce-only, reached either way, are refused write-free and
/// the orders stay; every halted combination clears them.
#[test]
fn only_a_halted_market_may_be_cancelled() {
    for (market, global, allowed) in [
        (0u8, 0u8, false),
        (1, 0, false),
        (0, 1, false),
        (1, 1, false),
        (2, 0, true),
        (0, 2, true),
        (1, 2, true),
        (2, 1, true),
    ] {
        let case = format!("market {market}, global {global}");
        let mut ctx = world(10);
        let id = rest(&mut ctx, ALICE, BUY, 9_900, 1);
        statuses(&mut ctx, market, global);
        if allowed {
            let (got, _, _) = cancel_market(&mut ctx, ADMIN);
            assert_eq!(got, (1, 0, true), "[{case}]");
            assert!(storage::load_order(&mut ctx, &id).unwrap().is_none(), "[{case}]");
        } else {
            refused(&mut ctx, ADMIN, &input(MARKET_ID), E_NOT_HALTED);
            assert!(storage::load_order(&mut ctx, &id).unwrap().is_some(), "[{case}]");
        }
    }
}

// ── §7.2 V5b item 3: more than 256, the walk order, convergence ──────────────────────────────

/// **More than 256 orders converge in capped calls, far → near.** Twelve users rest 300 single-lot
/// orders over 25 shared levels. The first call cancels exactly 256 — every ask from the highest
/// level down, then the bids from the lowest level up, FIFO within a level — returns `done =
/// false` and emits `(256, 0, false)`. The second cancels the last 44 and ends `done`. Then: no
/// price level, no best, every user's lists empty and aggregates zero.
#[test]
fn more_than_256_orders_drain_far_to_near_in_capped_calls() {
    let mut ctx = world(10);
    let order = seed_book(&mut ctx, 12);
    assert_eq!(order.len(), 300);
    halt(&mut ctx);

    let (got, _, logs) = cancel_market(&mut ctx, GUARDIAN);
    assert_eq!(got, (MAX_MARKET_CANCEL_PER_CALL, 0, false));
    assert_eq!(book_cancels(&logs), order[..256].to_vec(), "asks high → low, then bids low → high");
    assert_eq!(summaries(&logs), vec![(MARKET_ID, 256, 0, false, GUARDIAN)]);
    assert_eq!(logs.len(), 257, "256 cancels, then the summary");
    assert!(!book_is_empty(&mut ctx));

    let (got, _, logs) = cancel_market(&mut ctx, ADMIN);
    assert_eq!(got, (44, 0, true));
    assert_eq!(book_cancels(&logs), order[256..].to_vec());
    assert_eq!(summaries(&logs), vec![(MARKET_ID, 44, 0, true, ADMIN)]);
    assert!(book_is_empty(&mut ctx));
    for i in 0..12 {
        let u = user(i);
        assert!(open_orders(&mut ctx, u).is_empty(), "user {i}");
        assert_eq!(aggregates(&mut ctx, u), (0, 0, 0, 0), "user {i}");
    }
}

/// **A call that stops mid-level trims that level's FIFO, so no call re-reads the ids the calls
/// before it cancelled** (review GAS-1). Three accounts rest 200 single-lot bids each at 9_500: one
/// level of 600, FIFO by account. The ordinary cancel only lowers a level's live count and leaves
/// the id in its FIFO (lazy queue), so without the trim call `k` would re-probe the `(k − 1) · 256`
/// ids the calls before it cancelled — the last call here 512 dead records before its 88 live
/// ones. A call reads the records of its snapshot of the FIFO from the front, so the FIFO each call
/// leaves is what the next one reads: here exactly the live ids, in order, under the same live
/// count — 344 after the first call, 88 after the second — and the third drains the level.
#[test]
fn a_call_that_stops_mid_level_trims_that_levels_fifo() {
    let mut ctx = world(10);
    let mut ids = Vec::new();
    for i in 0..3 {
        let u = user(i);
        fund(&mut ctx, u);
        for _ in 0..crate::trading::algo::MAX_OPEN_ORDERS_PER_MARKET {
            ids.push(rest(&mut ctx, u, BUY, BID, 1));
        }
    }
    assert_eq!(storage::load_bid_level(&mut ctx, MARKET_ID, BID).unwrap(), ids);
    halt(&mut ctx);
    let level = |ctx: &mut TestCtx| {
        let fifo = storage::load_bid_level(ctx, MARKET_ID, BID).unwrap();
        (fifo, storage::load_bid_count(ctx, MARKET_ID, BID).unwrap())
    };

    let (got, _, logs) = cancel_market(&mut ctx, GUARDIAN);
    assert_eq!(got, (256, 0, false));
    let cancelled: Vec<[u8; 32]> = book_cancels(&logs).into_iter().map(|(_, id)| id).collect();
    assert_eq!(cancelled, ids[..256].to_vec());
    assert_eq!(level(&mut ctx), (ids[256..].to_vec(), 344), "trimmed to the live ids");
    let (got, _, _) = cancel_market(&mut ctx, GUARDIAN);
    assert_eq!(got, (256, 0, false));
    assert_eq!(level(&mut ctx), (ids[512..].to_vec(), 88), "trimmed again");
    let (got, _, logs) = cancel_market(&mut ctx, GUARDIAN);
    assert_eq!(got, (88, 0, true));
    assert_eq!(summaries(&logs), vec![(MARKET_ID, 88, 0, true, GUARDIAN)]);
    assert_eq!(level(&mut ctx), (Vec::new(), 0));
    assert!(book_is_empty(&mut ctx));
}

// ── §7.2 V5b item 4: stale ids are free ──────────────────────────────────────────────────────

/// **Stale ids cost nothing** (Q42): MAKER's 40 cancelled bids leave 40 stale ids AHEAD of
/// KEEPER's live one in the 9_500 FIFO, and a trigger level holds an id with no record. With
/// exactly 256 live orders (KEEPER's bid and 255 asks), ONE call cancels all of them, drops the
/// stale entries on the way, and ends `done`.
#[test]
fn stale_ids_are_free() {
    let mut ctx = world(10);
    let makers: Vec<[u8; 32]> = (0..40).map(|_| rest(&mut ctx, MAKER, BUY, BID, 1)).collect();
    let keeper = rest(&mut ctx, KEEPER, BUY, BID, 1);
    for id in makers {
        let input = cancelOrderCall { orderId: id.into(), marketId: MARKET_ID }.abi_encode();
        ok(&mut ctx, MAKER, &input);
    }
    assert_eq!(storage::load_bid_level(&mut ctx, MARKET_ID, BID).unwrap().len(), 41);
    assert_eq!(storage::load_bid_count(&mut ctx, MARKET_ID, BID).unwrap(), 1);
    storage::algo_index_insert(&mut ctx, MARKET_ID, false, 9_000, [0xee; 32]).unwrap();
    for i in 0..5 {
        let u = user(i);
        fund(&mut ctx, u);
        for j in 0..51u64 {
            rest(&mut ctx, u, SELL, 10_100 + 10 * j, 1);
        }
    }
    halt(&mut ctx);

    let (got, _, logs) = cancel_market(&mut ctx, GUARDIAN);
    assert_eq!(got, (256, 0, true), "the stale ids took none of the 256");
    assert_eq!(book_cancels(&logs).last(), Some(&(KEEPER, keeper)));
    assert_eq!(summaries(&logs), vec![(MARKET_ID, 256, 0, true, GUARDIAN)]);
    assert!(book_is_empty(&mut ctx));
    assert!(storage::load_bid_level(&mut ctx, MARKET_ID, BID).unwrap().is_empty());
    assert!(storage::load_algo_down_prices(&mut ctx, MARKET_ID).unwrap().is_empty());
    assert!(storage::load_algo_level(&mut ctx, MARKET_ID, false, 9_000).unwrap().is_empty());
}

// ── §7.2 V5b item 5: every conditional kind ──────────────────────────────────────────────────

/// **Every conditional kind goes with reason 13, in the walk's order, and the trailing structure
/// ends empty.** ALICE holds a trailing stop RE-ARMED for real by the touch cap (a fixed stop at
/// 9_900), a STOP_MARKET, a TAKE_PROFIT limit, a closePosition stop, an active and a pending
/// trailing SELL; KEEPER a BUY stop, an active and a pending trailing BUY; MAKER six bids. One call
/// (15 < 256): the six bids, then the fixed index — up ascending (10_000, 10_500), down descending
/// (9_900, 9_000, 8_800) — then the trailing SELL side (directory head, then pending), then BUY.
/// Afterwards both trigger lists are empty, no link is left, the trailing meta reads empty
/// (`dir_len = 0`, `pend_front = 0` on both sides) and every list is empty.
#[test]
fn every_conditional_kind_goes_with_reason_13_and_the_trailing_structure_empties() {
    let mut ctx = world(100);
    for _ in 0..70 {
        rest(&mut ctx, MAKER, BUY, BID, 1);
    }
    let rearmed = arm(&mut ctx, ALICE, AlgoOrderType::TrailingStopMarket, SELL, 0, 100, 100, RO);
    tick(&mut ctx, BID, 31);
    let r = storage::load_order(&mut ctx, &rearmed).unwrap().expect("re-armed");
    assert_eq!((r.trigger_price, r.trigger_up, r.trail_bps), (9_900, false, 100));
    let makers: Vec<(Address, [u8; 32])> = storage::load_bid_level(&mut ctx, MARKET_ID, BID)
        .unwrap()
        .into_iter()
        .filter(|id| storage::load_order(&mut ctx, id).unwrap().is_some())
        .map(|id| (MAKER, id))
        .collect();
    assert_eq!(makers.len(), 6);

    seed_position_account(&mut ctx, KEEPER, -50, 50 * 100_000_000, 50 * 100_000_000, 1, 1 << 50);
    let stop = arm(&mut ctx, ALICE, AlgoOrderType::StopMarket, SELL, 9_000, 0, 5, RO);
    let tp = arm(&mut ctx, ALICE, AlgoOrderType::TakeProfit, SELL, 10_500, 10_490, 5, RO);
    let cp = arm(&mut ctx, ALICE, AlgoOrderType::StopMarket, SELL, 8_800, 0, 0, CP);
    let pending = arm(&mut ctx, ALICE, AlgoOrderType::TrailingStopMarket, SELL, 10_200, 100, 5, RO);
    let active = arm(&mut ctx, ALICE, AlgoOrderType::TrailingStopMarket, SELL, 0, 200, 5, RO);
    let k_stop = arm(&mut ctx, KEEPER, AlgoOrderType::StopMarket, BUY, 10_000, 0, 5, RO);
    let k_active = arm(&mut ctx, KEEPER, AlgoOrderType::TrailingStopMarket, BUY, 0, 100, 5, RO);
    let k_pending = arm(&mut ctx, KEEPER, AlgoOrderType::TrailingStopMarket, BUY, 9_000, 100, 5, RO);
    assert!(!trailing::is_empty(&mut ctx, MARKET_ID).unwrap());
    halt(&mut ctx);

    let (got, _, logs) = cancel_market(&mut ctx, GUARDIAN);
    assert_eq!(got, (6, 9, true));
    assert_eq!(book_cancels(&logs), makers);
    let want = vec![
        (KEEPER, k_stop),
        (ALICE, tp),
        (ALICE, rearmed),
        (ALICE, stop),
        (ALICE, cp),
        (ALICE, active),
        (ALICE, pending),
        (KEEPER, k_active),
        (KEEPER, k_pending),
    ];
    assert_eq!(algo_cancels(&logs), want);
    assert_eq!(summaries(&logs), vec![(MARKET_ID, 6, 9, true, GUARDIAN)]);

    assert!(trailing::is_empty(&mut ctx, MARKET_ID).unwrap());
    assert!(storage::load_algo_up_prices(&mut ctx, MARKET_ID).unwrap().is_empty());
    assert!(storage::load_algo_down_prices(&mut ctx, MARKET_ID).unwrap().is_empty());
    for (_, id) in &want {
        assert!(trailing::load_link(&mut ctx, id).unwrap().is_none());
        assert!(storage::load_order(&mut ctx, id).unwrap().is_none());
    }
    for u in [ALICE, KEEPER, MAKER] {
        assert!(open_orders(&mut ctx, u).is_empty() && open_algo_orders(&mut ctx, u).is_empty());
    }
    assert!(book_is_empty(&mut ctx));
}

/// **The 256 budget is shared with the conditional legs, and runs out inside them without a
/// cursor** (Q42, Q46, Q48). Ten users' 250 book orders take the first 250 units; then the fixed
/// leg meets ALICE's ten reduce-only stops queued at 9_000 and her two active trailing stops wait
/// behind them.
///
/// * Budget out in the FIXED leg: the first call cancels the 250 and the first six stops in FIFO
///   order — `(250, 6, false)` — and the level keeps exactly the four it could not pay for, each
///   still armed and still in her list (dropping one with the prefix would orphan it: no index
///   entry, so it could never fire nor be drained, while `done` came back true). The trailing leg
///   is not reached. The second call takes the last four stops, then both trailing stops (directory
///   head first): `(0, 6, true)`.
/// * Budget out in the TRAILING leg: 254 book orders and three active trailing stops. The first
///   call cancels the 254 and the first two trailing stops — `(254, 2, false)` — and the third
///   keeps its record and its link; the second call takes it: `(0, 1, true)`.
#[test]
fn the_budget_runs_out_inside_the_fixed_and_the_trailing_legs() {
    // Out in the fixed leg.
    let mut ctx = world(100);
    let book = seed_book(&mut ctx, 10);
    let stops: Vec<[u8; 32]> = (0..10)
        .map(|_| arm(&mut ctx, ALICE, AlgoOrderType::StopMarket, SELL, 9_000, 0, 1, RO))
        .collect();
    let t1 = arm(&mut ctx, ALICE, AlgoOrderType::TrailingStopMarket, SELL, 0, 100, 1, RO);
    let t2 = arm(&mut ctx, ALICE, AlgoOrderType::TrailingStopMarket, SELL, 0, 200, 1, RO);
    halt(&mut ctx);

    let (got, _, logs) = cancel_market(&mut ctx, GUARDIAN);
    assert_eq!(got, (250, 6, false));
    assert_eq!(book_cancels(&logs), book);
    let alice = |ids: &[[u8; 32]]| ids.iter().map(|id| (ALICE, *id)).collect::<Vec<_>>();
    assert_eq!(algo_cancels(&logs), alice(&stops[..6]), "the first six, in FIFO order");
    assert_eq!(summaries(&logs), vec![(MARKET_ID, 250, 6, false, GUARDIAN)]);
    assert_eq!(storage::load_algo_level(&mut ctx, MARKET_ID, false, 9_000).unwrap(), stops[6..]);
    assert_eq!(storage::load_algo_down_prices(&mut ctx, MARKET_ID).unwrap(), vec![9_000]);
    for id in &stops[6..] {
        let r = storage::load_order(&mut ctx, id).unwrap().expect("still armed");
        assert_eq!((r.trigger_price, r.trigger_up), (9_000, false));
    }
    let mut left = stops[6..].to_vec();
    left.extend([t1, t2]);
    assert_eq!(open_algo_orders(&mut ctx, ALICE), left, "the four stops, then both trailing");
    assert!(!trailing::is_empty(&mut ctx, MARKET_ID).unwrap(), "the trailing leg not reached");

    let (got, _, logs) = cancel_market(&mut ctx, GUARDIAN);
    assert_eq!(got, (0, 6, true));
    assert_eq!(algo_cancels(&logs), alice(&left));
    assert_eq!(summaries(&logs), vec![(MARKET_ID, 0, 6, true, GUARDIAN)]);
    assert!(storage::load_algo_down_prices(&mut ctx, MARKET_ID).unwrap().is_empty());
    assert!(storage::load_algo_level(&mut ctx, MARKET_ID, false, 9_000).unwrap().is_empty());
    assert!(trailing::is_empty(&mut ctx, MARKET_ID).unwrap());
    for id in &left {
        assert!(storage::load_order(&mut ctx, id).unwrap().is_none());
        assert!(trailing::load_link(&mut ctx, id).unwrap().is_none());
    }
    assert!(open_algo_orders(&mut ctx, ALICE).is_empty());

    // Out in the trailing leg.
    let mut ctx = world(100);
    let mut book = seed_book(&mut ctx, 10);
    for _ in 0..4 {
        book.push((MAKER, rest(&mut ctx, MAKER, BUY, BID, 1)));
    }
    // The walk's order (a stable sort keeps each level's FIFO): asks highest first, then bids
    // lowest first, MAKER's four behind the ten at 9_500.
    book.sort_by_key(|&(_, id)| {
        let o = storage::load_order(&mut ctx, &id).unwrap().unwrap();
        (o.side == Side::Buy, if o.side == Side::Sell { u64::MAX - o.price } else { o.price })
    });
    let trailing_ids: Vec<[u8; 32]> = [100u64, 200, 300]
        .into_iter()
        .map(|cb| arm(&mut ctx, ALICE, AlgoOrderType::TrailingStopMarket, SELL, 0, cb, 1, RO))
        .collect();
    halt(&mut ctx);

    let (got, _, logs) = cancel_market(&mut ctx, GUARDIAN);
    assert_eq!(got, (254, 2, false));
    assert_eq!(book_cancels(&logs), book);
    assert_eq!(algo_cancels(&logs), alice(&trailing_ids[..2]));
    assert_eq!(summaries(&logs), vec![(MARKET_ID, 254, 2, false, GUARDIAN)]);
    let last = trailing_ids[2];
    assert!(storage::load_order(&mut ctx, &last).unwrap().is_some(), "the third keeps its record");
    assert!(trailing::load_link(&mut ctx, &last).unwrap().is_some(), "… and its link");
    assert_eq!(open_algo_orders(&mut ctx, ALICE), vec![last]);
    assert!(!trailing::is_empty(&mut ctx, MARKET_ID).unwrap());

    let (got, _, logs) = cancel_market(&mut ctx, GUARDIAN);
    assert_eq!(got, (0, 1, true));
    assert_eq!(algo_cancels(&logs), alice(&[last]));
    assert!(trailing::is_empty(&mut ctx, MARKET_ID).unwrap());
    assert!(trailing::load_link(&mut ctx, &last).unwrap().is_none());
    assert!(storage::load_order(&mut ctx, &last).unwrap().is_none());
    assert!(book_is_empty(&mut ctx));
}

/// **A fixed-index entry is live only if its record is armed at THAT level** (Q46). Two kinds of
/// foreign entry, each behind a MAKER bid the walk cancels first:
///
/// * a record still armed but elsewhere — ALICE's stop armed at 8_800 (down) listed again in the
///   down level 9_000, or in the UP level 9_000 — is `[INVARIANT]`: the call reverts and leaves
///   both levels, both lists and the record as they were (a silent skip would leave a level that
///   never empties, and `done` would never come);
/// * a record already triggered (`trigger_price == 0`; here a resting GTC of another market under
///   its own id) is stale: dropped with the level at no budget cost. With exactly 256 live book
///   orders ahead of it, one call cancels all 256, drops the entry, deletes the level and ends
///   `done`; the record it named is untouched.
#[test]
fn a_fixed_index_entry_is_live_only_if_armed_at_that_level() {
    for trigger_up in [false, true] {
        let mut ctx = world(10);
        let maker = rest(&mut ctx, MAKER, BUY, 9_800, 1);
        let stop = arm(&mut ctx, ALICE, AlgoOrderType::StopMarket, SELL, 8_800, 0, 1, RO);
        storage::algo_index_insert(&mut ctx, MARKET_ID, trigger_up, 9_000, stop).unwrap();
        halt(&mut ctx);
        let state = move |ctx: &mut TestCtx| -> Vec<String> {
            vec![
                format!("{:?}", storage::load_bid_prices(ctx, MARKET_ID).unwrap()),
                format!("{:?}", storage::load_algo_up_prices(ctx, MARKET_ID).unwrap()),
                format!("{:?}", storage::load_algo_down_prices(ctx, MARKET_ID).unwrap()),
                format!("{:?}", storage::load_algo_level(ctx, MARKET_ID, trigger_up, 9_000).unwrap()),
                format!("{:?}", storage::load_algo_level(ctx, MARKET_ID, false, 8_800).unwrap()),
                format!("{:?}", storage::load_order(ctx, &maker).unwrap()),
                format!("{:?}", storage::load_order(ctx, &stop).unwrap()),
            ]
        };
        let case = format!("listed again at 9_000, up: {trigger_up}");
        reverts_invariant(&mut ctx, &state, "is not armed there", &case);
    }

    // Already triggered: a GTC of market 2 under its own id, listed in the down level 9_000.
    let mut ctx = world(10);
    let mut book = seed_book(&mut ctx, 10);
    for _ in 0..6 {
        book.push((MAKER, rest(&mut ctx, MAKER, BUY, BID, 1)));
    }
    assert_eq!(book.len(), MAX_MARKET_CANCEL_PER_CALL as usize);
    let other = [0xd2; 32];
    let mut rec = storage::load_order(&mut ctx, &book[0].1).unwrap().unwrap();
    rec.market_id = MARKET_ID + 1;
    assert_eq!(rec.trigger_price, 0);
    storage::save_order(&mut ctx, &other, &rec).unwrap();
    storage::algo_index_insert(&mut ctx, MARKET_ID, false, 9_000, other).unwrap();
    halt(&mut ctx);

    let (got, _, logs) = cancel_market(&mut ctx, GUARDIAN);
    assert_eq!(got, (256, 0, true), "the triggered entry took none of the 256");
    assert!(algo_cancels(&logs).is_empty());
    assert_eq!(summaries(&logs), vec![(MARKET_ID, 256, 0, true, GUARDIAN)]);
    assert!(storage::load_algo_down_prices(&mut ctx, MARKET_ID).unwrap().is_empty());
    assert!(storage::load_algo_level(&mut ctx, MARKET_ID, false, 9_000).unwrap().is_empty());
    assert_eq!(storage::load_order(&mut ctx, &other).unwrap(), Some(rec), "untouched");
    assert!(book_is_empty(&mut ctx));
}

// ── §7.2 V5b item 6: the level drain ─────────────────────────────────────────────────────────

/// **The fixed-level drain writes each level ONCE** (Q46): dropping a prefix of a level is one
/// write of that level; dropping what is left deletes the level and removes its price — two
/// writes, whatever the count; dropping nothing writes nothing; dropping more than the level holds
/// is `[INVARIANT]`.
#[test]
fn the_level_drain_writes_each_level_once() {
    let mut ctx = world(10);
    let ids: Vec<[u8; 32]> = (1..=5u8).map(|i| [i; 32]).collect();
    for id in &ids {
        storage::algo_index_insert(&mut ctx, MARKET_ID, true, 12_000, *id).unwrap();
    }
    storage::algo_index_insert(&mut ctx, MARKET_ID, true, 13_000, [9; 32]).unwrap();
    let remove_front = |ctx: &mut TestCtx, n: usize| -> u64 {
        let w = writes(ctx);
        storage::algo_index_remove_front(ctx, MARKET_ID, true, 12_000, n).unwrap();
        writes(ctx) - w
    };
    assert_eq!(remove_front(&mut ctx, 0), 0, "nothing to drop: no write");
    assert_eq!(remove_front(&mut ctx, 2), 1, "a prefix: the level, once");
    assert_eq!(storage::load_algo_level(&mut ctx, MARKET_ID, true, 12_000).unwrap(), ids[2..]);
    assert_eq!(storage::load_algo_up_prices(&mut ctx, MARKET_ID).unwrap(), vec![12_000, 13_000]);
    assert_eq!(remove_front(&mut ctx, 3), 2, "the rest: the level deleted, the price removed");
    let key = crate::storage::keys::algo_up_level_key(MARKET_ID, 12_000);
    assert!(blob(&mut ctx, key).is_empty(), "the level key is gone");
    assert_eq!(storage::load_algo_up_prices(&mut ctx, MARKET_ID).unwrap(), vec![13_000]);
    let err = storage::algo_index_remove_front(&mut ctx, MARKET_ID, true, 13_000, 2).unwrap_err();
    assert!(format!("{err:?}").contains("[INVARIANT]"), "{err:?}");
    // Emptying a level whose price the list does not hold (the list corrupted under it) is
    // `[INVARIANT]` too: the level would be deleted with its price, if listed, left behind.
    storage::algo_index_insert(&mut ctx, MARKET_ID, true, 14_000, [7; 32]).unwrap();
    let up = crate::storage::keys::algo_up_prices_key(MARKET_ID);
    storage::store_blob(&mut ctx, up, &storage::encode(&vec![13_000u64]).unwrap()).unwrap();
    let err = storage::algo_index_remove_front(&mut ctx, MARKET_ID, true, 14_000, 1).unwrap_err();
    assert!(format!("{err:?}").contains("is not in the sorted list"), "{err:?}");
}

// ── §7.2 V5b item 7: the summary event, an empty market, the basis reset ────────────────────

/// **Nothing live: `(0, 0, true)`, no event — and only the basis reset is written.** An empty
/// market whose basis is clear writes nothing at all. One whose book was emptied by its owner
/// (ALICE's bid placed, so the 30 s window holds her mid sample, then cancelled) and whose EWMA
/// basis is set: the `done` call deletes exactly those two blobs — two writes — and emits nothing;
/// a repeat writes nothing.
#[test]
fn nothing_live_writes_only_the_basis_reset_and_emits_nothing() {
    let mut ctx = world(10);
    halt(&mut ctx);
    let (got, wrote, logs) = cancel_market(&mut ctx, GUARDIAN);
    assert_eq!((got, wrote, logs.len()), ((0, 0, true), 0, 0), "an empty, clear market");

    let mut ctx = world(10);
    let id = rest(&mut ctx, ALICE, BUY, 9_900, 1);
    ok(&mut ctx, ALICE, &cancelOrderCall { orderId: id.into(), marketId: MARKET_ID }.abi_encode());
    let ewma = PriceBasisEwma { basis_scaled: -500 * crate::math::INDEX_SCALE as i128, last_sample_ts: 15 };
    storage::save_price_basis_ewma(&mut ctx, MARKET_ID, &ewma).unwrap();
    for key in [price_basis_window_key(MARKET_ID), price_basis_ewma_key(MARKET_ID)] {
        assert!(!blob(&mut ctx, key).is_empty(), "the fixture holds a basis");
    }
    halt(&mut ctx);
    let (got, wrote, logs) = cancel_market(&mut ctx, GUARDIAN);
    assert_eq!(got, (0, 0, true));
    assert_eq!(wrote, 2, "the two deletes, nothing else");
    assert!(logs.is_empty(), "nothing cancelled: no event");
    for key in [price_basis_window_key(MARKET_ID), price_basis_ewma_key(MARKET_ID)] {
        assert!(blob(&mut ctx, key).is_empty(), "reset");
    }
    let (got, wrote, logs) = cancel_market(&mut ctx, GUARDIAN);
    assert_eq!((got, wrote, logs.len()), ((0, 0, true), 0, 0), "a repeat writes nothing");
}

// ── §7.2 V5b item 8: the first push after the resume ─────────────────────────────────────────

/// **After halt → drain → resume, the first push publishes price2 = index** (Q47), on a WINDOW and
/// on an EWMA market. The pre-halt book is one bid at $95, 5% under the $100 index (one more filled
/// against ALICE's sell: the last trade is $95), so before the halt the push at 45 publishes the
/// clamped stale basis, price2 = 9_700 (index − 3%). The drain cancels the bid (done) and resets
/// the basis; after the resume the push at 60 publishes price2 = 10_000 = the index, and the mark
/// is median(price1, index, last trade) — not 9_700 as the stale sample (or EWMA) would have made
/// it. And the book matches again.
#[test]
fn after_the_drain_the_first_push_publishes_price2_at_the_index() {
    for basis_mode in [BASIS_MODE_WINDOW, BASIS_MODE_EWMA] {
        let case = format!("basis mode {basis_mode}");
        let mut ctx = world(0);
        let mut m = storage::load_market(&mut ctx, MARKET_ID).unwrap().unwrap();
        m.basis_mode = basis_mode;
        storage::save_market(&mut ctx, &m).unwrap();
        let mark_event = |logs: &[primitives::Log]| {
            let mut evs = decode_events::<MarkPriceUpdated>(logs);
            assert_eq!(evs.len(), 1);
            evs.remove(0)
        };
        let e = mark_event(&tick(&mut ctx, 10_000, 15));
        assert_eq!((e.price2, e.markPrice), (10_000, 10_000), "[{case}] an empty book");
        rest(&mut ctx, MAKER, BUY, BID, 2);
        assert_eq!(take_book(&mut ctx, ALICE, SELL, BID, 1).len(), 1, "[{case}] a trade at $95");
        let e = mark_event(&tick(&mut ctx, 10_000, 45));
        assert_eq!(e.price2, 9_700, "[{case}] the stale basis, clamped");

        halt(&mut ctx);
        let (got, _, _) = cancel_market(&mut ctx, GUARDIAN);
        assert_eq!(got, (1, 0, true), "[{case}]");
        resume(&mut ctx);

        let e = mark_event(&tick(&mut ctx, 10_000, 60));
        assert_eq!((e.indexPrice, e.price2), (10_000, 10_000), "[{case}] price2 = index");
        let last = storage::load_last_traded_price(&mut ctx, MARKET_ID).unwrap();
        assert_eq!(last, BID, "[{case}] the last trade is left alone");
        let mut three = [e.price1, e.indexPrice, last];
        three.sort();
        assert_eq!(e.markPrice, three[1], "[{case}] mark = median(price1, index, last trade)");
        assert_eq!(e.markPrice, 10_000, "[{case}]");

        // The book matches again.
        let ask = rest(&mut ctx, MAKER, SELL, 10_050, 1);
        assert_eq!(take_book(&mut ctx, ALICE, BUY, 10_050, 1), vec![ask], "[{case}]");
    }
}

// ── §7.2 V5b item 10: a corrupt trailing structure ───────────────────────────────────────────

/// What a reverted call must leave as it was: ALICE's conditional list, each order record and
/// trailing link, the trailing meta's emptiness, the book's price lists.
fn trailing_world(ctx: &mut TestCtx, ids: &[[u8; 32]]) -> Vec<String> {
    let mut w = vec![
        format!("{:?}", storage::load_user_algo_orders(ctx, ALICE, MARKET_ID).unwrap()),
        format!("{:?}", trailing::is_empty(ctx, MARKET_ID).unwrap()),
        format!("{:?}", storage::load_bid_prices(ctx, MARKET_ID).unwrap()),
    ];
    for id in ids {
        w.push(format!("{:?}", storage::load_order(ctx, id).unwrap()));
        w.push(format!("{:?}", trailing::load_link(ctx, id).unwrap()));
    }
    w
}

/// A call the undo backstop must roll back: it reverts with an `[INVARIANT]` reason containing
/// `want`, logs nothing and leaves `state` as it was. The backstop's strict test-build check is
/// opted out for it.
fn reverts_invariant(
    ctx: &mut TestCtx,
    state: &dyn Fn(&mut TestCtx) -> Vec<String>,
    want: &str,
    case: &str,
) {
    let _lock = crate::trading::tests::lock_tripwire_counter();
    let _allow = crate::call::allow_backstop();
    let before = state(ctx);
    let (out, logs) = call(ctx, GUARDIAN, &input(MARKET_ID));
    assert!(out.reverted, "[{case}] a corrupt market must not drain");
    let why = reason(&out);
    assert!(why.starts_with("[INVARIANT]") && why.contains(want), "[{case}] {why}");
    assert!(logs.is_empty(), "[{case}] a log");
    assert_eq!(state(ctx), before, "[{case}] the rollback left a trace");
}

/// **A corrupt trailing structure reverts the call with `[INVARIANT]` — it neither hangs nor skips**
/// (Q48). ALICE holds two activated trailing SELLs (callbacks 1% and 2%: the 1% one heads the
/// directory) and one pending, with a book bid ahead of them in the walk. Separately: the head's
/// LINK deleted, the head's ORDER RECORD deleted, the pending level's QUEUE deleted. Each time the
/// call reverts with the structure's own reason, the bid's cancel and every unlink rolled back.
#[test]
fn a_corrupt_trailing_structure_reverts_with_an_invariant() {
    type Corrupt = fn(&mut TestCtx, [u8; 32]);
    let cases: [(&str, Corrupt, &str); 3] = [
        ("the head's link", |ctx, head| {
            storage::store_blob(ctx, trail_link_key(&head), &[]).unwrap()
        }, "trailing: corrupt head link"),
        ("the head's record", |ctx, head| {
            storage::delete_order(ctx, &head).unwrap()
        }, "trailing: corrupt trailing id without order"),
        ("the pending level's queue", |ctx, _| {
            let key = trail_pending_level_key(MARKET_ID, Side::Sell as u8, 10_500);
            storage::store_blob(ctx, key, &[]).unwrap()
        }, "trailing: corrupt pending level"),
    ];
    for (what, corrupt, want) in cases {
        let mut ctx = world(100);
        rest(&mut ctx, MAKER, BUY, 9_800, 1);
        let head = arm(&mut ctx, ALICE, AlgoOrderType::TrailingStopMarket, SELL, 0, 100, 5, RO);
        let second = arm(&mut ctx, ALICE, AlgoOrderType::TrailingStopMarket, SELL, 0, 200, 5, RO);
        let pending =
            arm(&mut ctx, ALICE, AlgoOrderType::TrailingStopMarket, SELL, 10_500, 100, 5, RO);
        halt(&mut ctx);
        corrupt(&mut ctx, head);
        let ids = [head, second, pending];
        reverts_invariant(&mut ctx, &move |ctx| trailing_world(ctx, &ids), want, what);
    }
}

// ── §7.2 V5b item 11: a foreign record under a book id ───────────────────────────────────────

/// **A record that does not rest at the level walked reverts the call with `[INVARIANT]`, and no
/// level count moves** (Q49). MAKER's bid rests at 9_800; pushed behind it in that level's FIFO
/// (count 2): (a) the id of ALICE's untriggered stop, (b) the id of KEEPER's bid resting at 9_900.
/// The walk cancels MAKER's bid, then meets the foreign record and refuses before it reaches the
/// cancel; the revert restores MAKER's bid and both counts.
#[test]
fn a_foreign_record_under_a_book_id_reverts_with_an_invariant() {
    for conditional in [true, false] {
        let mut ctx = world(10);
        let maker = rest(&mut ctx, MAKER, BUY, 9_800, 1);
        let foreign = if conditional {
            arm(&mut ctx, ALICE, AlgoOrderType::StopMarket, SELL, 9_000, 0, 1, RO)
        } else {
            rest(&mut ctx, KEEPER, BUY, 9_900, 1)
        };
        storage::push_bid_order(&mut ctx, MARKET_ID, 9_800, foreign).unwrap();
        assert_eq!(storage::load_bid_count(&mut ctx, MARKET_ID, 9_800).unwrap(), 2);
        halt(&mut ctx);
        let state = move |ctx: &mut TestCtx| -> Vec<String> {
            vec![
                format!("{:?}", storage::load_bid_count(ctx, MARKET_ID, 9_800).unwrap()),
                format!("{:?}", storage::load_bid_count(ctx, MARKET_ID, 9_900).unwrap()),
                format!("{:?}", storage::load_bid_prices(ctx, MARKET_ID).unwrap()),
                format!("{:?}", storage::load_order(ctx, &maker).unwrap()),
                format!("{:?}", storage::load_order(ctx, &foreign).unwrap()),
            ]
        };
        let case = if conditional { "a conditional's id" } else { "another level's order" };
        reverts_invariant(&mut ctx, &state, "does not rest there", case);
        assert_eq!(storage::load_bid_count(&mut ctx, MARKET_ID, 9_800).unwrap(), 2);
    }
}

/// **A listed trigger price with no id behind it reverts the call with `[INVARIANT]`** (Q46, Q45).
/// MAKER's bid comes first in the walk, then ALICE's stop at 9_000; the down list also lists 8_800,
/// whose level was deleted under it. Consuming nothing there, the walk would drop nothing, the price
/// would stay listed, and every call would end `done = false` having spent nothing and emitted
/// nothing — the operator's loop would never end and never see an error. Instead the call reverts,
/// and the revert restores MAKER's bid, the stop and both lists.
#[test]
fn a_listed_trigger_price_with_no_id_reverts_with_an_invariant() {
    let mut ctx = world(10);
    let maker = rest(&mut ctx, MAKER, BUY, 9_800, 1);
    let stop = arm(&mut ctx, ALICE, AlgoOrderType::StopMarket, SELL, 9_000, 0, 1, RO);
    storage::algo_index_insert(&mut ctx, MARKET_ID, false, 8_800, [0xee; 32]).unwrap();
    let level = crate::storage::keys::algo_down_level_key(MARKET_ID, 8_800);
    storage::store_blob(&mut ctx, level, &[]).unwrap();
    assert_eq!(storage::load_algo_down_prices(&mut ctx, MARKET_ID).unwrap(), vec![9_000, 8_800]);
    halt(&mut ctx);
    let state = move |ctx: &mut TestCtx| -> Vec<String> {
        vec![
            format!("{:?}", storage::load_bid_prices(ctx, MARKET_ID).unwrap()),
            format!("{:?}", storage::load_algo_down_prices(ctx, MARKET_ID).unwrap()),
            format!("{:?}", storage::load_algo_level(ctx, MARKET_ID, false, 9_000).unwrap()),
            format!("{:?}", storage::load_user_algo_orders(ctx, ALICE, MARKET_ID).unwrap()),
            format!("{:?}", storage::load_order(ctx, &maker).unwrap()),
            format!("{:?}", storage::load_order(ctx, &stop).unwrap()),
        ]
    };
    reverts_invariant(&mut ctx, &state, "is listed but holds no id", "an empty listed level");
}

// ── §7.2 V5b item 12: `done` from the receipts ───────────────────────────────────────────────

/// **Reading `done` from receipts** (Q44): every call that ends `done = false` emitted
/// `MarketOrdersCancelled` (it cancelled 256); a successful call that emits nothing left the
/// market done. 300 orders: the first call `(256, 0, false)` with its event; then the owners
/// cancel what is left themselves (`cancelAllOrders` is allowed while halted); the next call finds
/// nothing live — `(0, 0, true)`, NO event, only the basis reset written — and a third writes
/// nothing at all.
#[test]
fn done_is_read_from_the_receipts() {
    let mut ctx = world(10);
    let order = seed_book(&mut ctx, 12);
    halt(&mut ctx);
    let (got, _, logs) = cancel_market(&mut ctx, GUARDIAN);
    assert_eq!(got, (256, 0, false));
    assert_eq!(summaries(&logs), vec![(MARKET_ID, 256, 0, false, GUARDIAN)], "done = false emits");
    let mut owners: Vec<Address> = order[256..].iter().map(|(u, _)| *u).collect();
    owners.dedup();
    for u in owners {
        ok(&mut ctx, u, &cancelAllOrdersCall { marketId: MARKET_ID }.abi_encode());
    }
    assert!(book_is_empty(&mut ctx));
    let (got, wrote, logs) = cancel_market(&mut ctx, GUARDIAN);
    assert_eq!(got, (0, 0, true));
    assert!(logs.is_empty(), "done with nothing cancelled: no event");
    assert_eq!(wrote, 1, "only the window's reset");
    assert!(blob(&mut ctx, price_basis_window_key(MARKET_ID)).is_empty());
    let (got, wrote, logs) = cancel_market(&mut ctx, GUARDIAN);
    assert_eq!((got, wrote, logs.len()), ((0, 0, true), 0, 0));
}
