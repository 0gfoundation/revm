//! The liquidation quarantine's state and lifecycle (T4, owner decision 3): who writes the flags,
//! and that they vanish with what they protect.
//!
//! * ISOLATED — `PerpPosition::liq_quarantined`: set by `storage::quarantine_position` alone,
//!   silently; carried by `storage::save_position` from the stored value while the position lives,
//!   and cleared when its life ends (a full close or a flip), by any route.
//! * CROSSED — `UserAccount::liq_flags` bit 1 (`LIQ_FLAG_QUARANTINED`): cleared, silently, at the
//!   end of the call that closes the account's LAST cross position, by any route
//!   (`risk::cross_liquidation::end_flag_without_cross_position`, through `save_position`'s settle
//!   record).
//!
//! The sweep that SETS them is not here (T4 E6); these tests set them directly.
use alloy_sol_types::{SolCall, SolError, SolEvent};
use context::{BlockEnv, CfgEnv, Context, ContextTr, Journal, JournalTr, TxEnv};
use database::InMemoryDB;
use primitives::{address, hardfork::SpecId, Address, FixedBytes, Log, B256, U256};

use crate::{
    host::PerpHost,
    interface::IPerpDex::{
        addPositionMarginCall, cancelOrderCall, placeOrderCall, setLeverageCall,
        setMarginTypeCall, CrossLiquidationEnded,
    },
    run_perp_dex_call, storage,
    types::{
        AccountUpdateReason, FundingState, MarginTiers, Market, PerpPosition, UserAccount,
        LIQ_FLAG_IN_LIQUIDATION, LIQ_FLAG_QUARANTINED,
    },
    PerpOutput, PERP_DEX_ADDRESS,
};

// ── Fixture (the cross-legs grid) ──────────────────────────────────────────────────────────────

type TestCtx = Context<BlockEnv, TxEnv, CfgEnv, InMemoryDB, Journal<InMemoryDB>, ()>;

const ALICE: Address = address!("1111111111111111111111111111111111111111");
const BOB: Address = address!("2222222222222222222222222222222222222222");
const ADMIN: Address = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
const USERS: [Address; 2] = [ALICE, BOB];

const M1: u64 = 1;
const M2: u64 = 2;
const M3: u64 = 3;
const MARKETS: [u64; 3] = [M1, M2, M3];
const USD: i64 = 1_000_000;
const WALLET: i64 = 1_000_000 * USD;

const BUY: u8 = 0;
const SELL: u8 = 1;
const GTC: u8 = 0;
const IOC: u8 = 1;
const ISOLATED: u8 = 1;
const REDUCE_ONLY: u8 = 1;

const fn px(dollars: u64) -> u64 {
    dollars * 100
}

fn market(id: u64) -> Market {
    Market {
        market_id: id,
        base_decimals: 0,
        price_decimals: 2,
        tick_size: 1,
        step_size: 1,
        min_quantity: 1,
        max_quantity: 1_000_000,
        max_price: 100_000_000,
        price_update_interval: 15,
        status: 0,
        funding_interval: 0,
        interest_rate: 0,
        liquidation_fee_rate_bps: 0,
        price_band_bps: 10_000,
        mark_price: px(100),
        tiers: MarginTiers::default(),
        basis_mode: 0,
        deferred_work: 0,
        cumulative_funding_index: 0,
        maker_fee_ppm: 0,
        taker_fee_ppm: 0,
        min_notional: 0,
        mark_ts: 0,
    }
}

/// The real gate. ALICE at the default (CROSSED) everywhere, at 3x; BOB, the liquidity, ISOLATED
/// everywhere.
fn make_ctx() -> TestCtx {
    let mut ctx: TestCtx = Context::new(InMemoryDB::default(), SpecId::CANCUN);
    for a in [PERP_DEX_ADDRESS].into_iter().chain(USERS) {
        JournalTr::load_account(ctx.journal_mut(), a).unwrap();
    }
    storage::save_admin(&mut ctx, ADMIN).unwrap();
    for id in MARKETS {
        crate::tests::save_live_market(&mut ctx, &market(id)).unwrap();
    }
    for u in USERS {
        let a = UserAccount { perp_wallet_balance: i128::from(WALLET), ..UserAccount::default() };
        storage::save_account(&mut ctx, u, a, AccountUpdateReason::Adjustment).unwrap();
    }
    storage::flush_account_snapshots(&mut ctx).unwrap();
    let _ = JournalTr::take_logs(ctx.journal_mut());
    for m in MARKETS {
        ok(&mut ctx, BOB, &setMarginTypeCall { marketId: m, marginType: ISOLATED }.abi_encode());
        ok(&mut ctx, ALICE, &setLeverageCall { marketId: m, leverage: 3 }.abi_encode());
    }
    ctx
}

fn call(ctx: &mut TestCtx, caller: Address, input: &[u8]) -> PerpOutput {
    run_perp_dex_call(input, 30_000_000, caller, U256::ZERO, false, ctx)
        .expect("a perp call must not hard-fail")
}

fn ok(ctx: &mut TestCtx, caller: Address, input: &[u8]) -> Vec<Log> {
    let out = call(ctx, caller, input);
    let reason =
        alloy_sol_types::Revert::abi_decode(&out.bytes).map(|r| r.reason).unwrap_or_default();
    assert!(!out.reverted, "call reverted: {reason}");
    JournalTr::take_logs(ctx.journal_mut())
}

fn order_flags(m: u64, side: u8, price: u64, qty: u64, tif: u8, flags: u8) -> Vec<u8> {
    placeOrderCall {
        marketId: m,
        side,
        price,
        quantity: qty,
        orderType: 0,
        tif,
        clientOrderId: FixedBytes::default(),
        flags,
    }
    .abi_encode()
}

fn order(m: u64, side: u8, price: u64, qty: u64, tif: u8) -> Vec<u8> {
    order_flags(m, side, price, qty, tif, 0)
}

/// `taker` takes `qty` from a GTC `maker` order at $100 on `m`: `side` is the TAKER's.
fn trade(ctx: &mut TestCtx, m: u64, taker: Address, maker: Address, side: u8, qty: u64) -> Vec<Log> {
    ok(ctx, maker, &order(m, 1 - side, px(100), qty, GTC));
    ok(ctx, taker, &order(m, side, px(100), qty, IOC))
}

/// [`trade`] with the taker's order reduce-only.
fn trade_reduce_only(
    ctx: &mut TestCtx,
    m: u64,
    taker: Address,
    maker: Address,
    side: u8,
    qty: u64,
) -> Vec<Log> {
    ok(ctx, maker, &order(m, 1 - side, px(100), qty, GTC));
    ok(ctx, taker, &order_flags(m, side, px(100), qty, IOC, REDUCE_ONLY))
}

fn pos(ctx: &mut TestCtx, user: Address, m: u64) -> PerpPosition {
    storage::load_position(ctx, user, m).unwrap()
}

fn flags(ctx: &mut TestCtx, user: Address) -> u8 {
    storage::load_account(ctx, user).unwrap().liq_flags
}

fn set_flags(ctx: &mut TestCtx, user: Address, bits: u8) {
    storage::mutate_account(ctx, user, |a| a.liq_flags |= bits).unwrap();
}

fn evs<E: SolEvent>(logs: &[Log]) -> Vec<E> {
    logs.iter()
        .filter(|l| l.data.topics().first() == Some(&E::SIGNATURE_HASH))
        .map(|l| E::decode_raw_log(l.data.topics(), &l.data.data).unwrap())
        .collect()
}

/// The block's net perp delta so far, by key.
fn delta(ctx: &TestCtx) -> std::collections::BTreeMap<B256, Vec<u8>> {
    ctx.journal_ref().inner.clone().take_perp_delta().into_iter().map(|(k, e)| (k, e.bytes)).collect()
}

/// Writes `user`'s position in `m` through `save_position` with `amount` (entry $100, an isolated
/// silo of $100 while open) — the door every fill comes through.
fn set_amount(ctx: &mut TestCtx, user: Address, m: u64, amount: i64) {
    let mut p = pos(ctx, user, m);
    p.amount = amount;
    p.v_quote_balance = -amount * px(100) as i64 * 10_000;
    p.margin = if amount == 0 { 0 } else { 100 * USD };
    storage::save_position(ctx, user, m, &p, AccountUpdateReason::Adjustment).unwrap();
}

/// BOB short 10 on `m`, ISOLATED, against ALICE.
fn bob_short_10(ctx: &mut TestCtx, m: u64) {
    trade(ctx, m, BOB, ALICE, SELL, 10);
    assert_eq!(pos(ctx, BOB, m).amount, -10, "fixture: BOB short 10");
    assert_eq!(pos(ctx, BOB, m).margin_type, ISOLATED);
}

// ── ISOLATED: the position flag ─────────────────────────────────────────────────────────────────

/// `quarantine_position` writes the one flag and NOTHING else: no other key of the block's delta
/// moves (registry, per-user index, cross legs, account), no account is marked for a snapshot or
/// recorded for the end-of-call settlement, no log; the end-of-call drain publishes nothing. And it
/// is idempotent: a second call writes nothing at all.
#[test]
fn quarantine_position_is_silent() {
    let mut ctx = make_ctx();
    bob_short_10(&mut ctx, M1);
    let before = pos(&mut ctx, BOB, M1);
    assert!(!before.liq_quarantined);
    let delta_before = delta(&ctx);
    let account_before = storage::load_account(&mut ctx, BOB).unwrap();
    let registry_before = storage::load_position_registry(&mut ctx, M1).unwrap();
    let markets_before = storage::load_user_markets(&mut ctx, BOB).unwrap();
    let legs_before = storage::load_cross_legs_ref(&mut ctx, BOB).unwrap().0.clone();

    storage::begin_perp_call(&mut ctx);
    storage::quarantine_position(&mut ctx, BOB, M1).unwrap();

    assert!(ctx.live().take_touched_accounts().is_empty(), "nobody marked for a snapshot");
    assert!(ctx.live().take_accounts_to_settle().is_empty(), "nobody recorded to settle");
    storage::flush_account_snapshots(&mut ctx).unwrap();
    assert!(JournalTr::take_logs(ctx.journal_mut()).is_empty(), "no log, no snapshot");

    let after = pos(&mut ctx, BOB, M1);
    assert_eq!(after, PerpPosition { liq_quarantined: true, ..before }, "only `lq` moved");
    let delta_after = delta(&ctx);
    let moved: Vec<B256> = delta_before
        .keys()
        .chain(delta_after.keys())
        .filter(|k| delta_before.get(*k) != delta_after.get(*k))
        .copied()
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    assert_eq!(moved, vec![storage::keys::position_key(BOB, M1)], "one key moved");
    assert_eq!(storage::load_account(&mut ctx, BOB).unwrap(), account_before);
    assert_eq!(storage::load_position_registry(&mut ctx, M1).unwrap(), registry_before);
    assert_eq!(storage::load_user_markets(&mut ctx, BOB).unwrap(), markets_before);
    assert_eq!(storage::load_cross_legs_ref(&mut ctx, BOB).unwrap().0, legs_before);

    let writes = ctx.perp_write_count();
    storage::quarantine_position(&mut ctx, BOB, M1).unwrap();
    assert_eq!(ctx.perp_write_count(), writes, "idempotent: no second write");
}

/// While the position LIVES, every write keeps the flag — `save_position` carries the stored value:
/// a partial reduce by a real fill, a margin top-up, a funding re-anchor, an order resting and
/// being cancelled (the aggregates-only route).
#[test]
fn save_position_keeps_the_flag_while_the_position_lives() {
    let mut ctx = make_ctx();
    bob_short_10(&mut ctx, M1);
    storage::quarantine_position(&mut ctx, BOB, M1).unwrap();

    // A partial reduce: BOB buys 4 back (reduce-only: a quarantined position trades nothing else,
    // T4 amendment A1).
    trade_reduce_only(&mut ctx, M1, BOB, ALICE, BUY, 4);
    let p = pos(&mut ctx, BOB, M1);
    assert_eq!((p.amount, p.liq_quarantined), (-6, true), "partial reduce");

    // A margin top-up.
    let m0 = p.margin;
    ok(&mut ctx, BOB, &addPositionMarginCall { marketId: M1, amount: 5 * USD as u64 }.abi_encode());
    let p = pos(&mut ctx, BOB, M1);
    assert_eq!((p.margin, p.liq_quarantined), (m0 + 5 * USD, true), "margin move");

    // A funding re-anchor: the index moves, the next position write settles it.
    let fs =
        FundingState { last_funding_rate: 0, next_funding_ts: 0, cumulative_funding_index: 7_000 };
    storage::save_funding_state(&mut ctx, M1, &fs).unwrap();
    ok(&mut ctx, BOB, &addPositionMarginCall { marketId: M1, amount: USD as u64 }.abi_encode());
    let p = pos(&mut ctx, BOB, M1);
    assert_eq!((p.last_funding_index, p.liq_quarantined), (7_000, true), "funding re-anchor");

    // An order rests (aggregates-only route; reduce-only, A1) and is cancelled.
    ok(&mut ctx, BOB, &order_flags(M1, BUY, px(50), 1, GTC, REDUCE_ONLY));
    let id = storage::load_buy_orders(&mut ctx, BOB, M1).unwrap()[0].order_id;
    assert!(pos(&mut ctx, BOB, M1).liq_quarantined, "resting order");
    ok(&mut ctx, BOB, &cancelOrderCall { orderId: id.into(), marketId: M1 }.abi_encode());
    assert!(pos(&mut ctx, BOB, M1).liq_quarantined, "cancel");
}

/// The life ENDS — the flag ends with it, by any route: a full close by a real fill, and a flip
/// (which also bumps `generation`); a position reopened afterwards starts unquarantined. A flat
/// write of a flat position keeps it false.
#[test]
fn save_position_clears_the_flag_when_the_life_ends() {
    let mut ctx = make_ctx();
    bob_short_10(&mut ctx, M1);
    storage::quarantine_position(&mut ctx, BOB, M1).unwrap();
    let g0 = pos(&mut ctx, BOB, M1).generation;

    // A full close, by a real fill (reduce-only: A1).
    trade_reduce_only(&mut ctx, M1, BOB, ALICE, BUY, 10);
    let p = pos(&mut ctx, BOB, M1);
    assert_eq!((p.amount, p.liq_quarantined, p.generation), (0, false, g0 + 1), "close");

    // Reopen: a new life, unquarantined.
    bob_short_10(&mut ctx, M1);
    assert!(!pos(&mut ctx, BOB, M1).liq_quarantined, "a reopened position starts clean");

    // A flip, through `save_position` directly: short 10 → long 5. (No trading route flips a
    // quarantined position any more — it trades reduce-only, A1 — but `save_position` clears the
    // flag on any life end whoever writes it.)
    storage::quarantine_position(&mut ctx, BOB, M1).unwrap();
    let g1 = pos(&mut ctx, BOB, M1).generation;
    set_amount(&mut ctx, BOB, M1, 5);
    let p = pos(&mut ctx, BOB, M1);
    assert_eq!((p.amount, p.liq_quarantined, p.generation), (5, false, g1 + 1), "flip");

    // The remainder of the flip lives on unquarantined; a further write keeps it so.
    set_amount(&mut ctx, BOB, M1, 3);
    assert!(!pos(&mut ctx, BOB, M1).liq_quarantined);
    set_amount(&mut ctx, BOB, M1, 0);
    set_amount(&mut ctx, BOB, M1, 0);
    assert!(!pos(&mut ctx, BOB, M1).liq_quarantined, "flat to flat");
}

/// `save_position` owns the flag: a caller's copy that disagrees with the stored value — one
/// loaded before the quarantine, written back after it — is a route bug, caught in debug builds.
/// (Release builds carry the stored value regardless.)
#[cfg(debug_assertions)]
#[test]
#[should_panic(expected = "only quarantine_position / rearm_position write liq_quarantined")]
fn a_copy_that_disagrees_with_the_stored_flag_is_caught() {
    let mut ctx = make_ctx();
    bob_short_10(&mut ctx, M1);
    let stale = pos(&mut ctx, BOB, M1);
    storage::quarantine_position(&mut ctx, BOB, M1).unwrap();
    let _ = storage::save_position(&mut ctx, BOB, M1, &stale, AccountUpdateReason::Adjustment);
}

/// And the settings routes may neither set nor clear it (`position_state_fields`).
#[cfg(debug_assertions)]
#[test]
#[should_panic(expected = "save_position_leverage_only on a path that changed more")]
fn a_settings_route_cannot_move_the_flag() {
    let mut ctx = make_ctx();
    bob_short_10(&mut ctx, M1);
    let mut p = pos(&mut ctx, BOB, M1);
    p.liq_quarantined = true;
    let _ = storage::save_position_leverage_only(&mut ctx, BOB, M1, p);
}

// ── CROSSED: the account bit ────────────────────────────────────────────────────────────────────

/// Bit 1 protects the account's CROSS positions, so it ends with the last of them — through the
/// shell, by the user's own reduce-only orders:
///
/// * one cross position: closing it clears the bit, silently (no `CrossLiquidationEnded`);
/// * two: closing one keeps it, closing the other clears it;
/// * an ISOLATED close leaves it while a cross position remains, and the last CROSS close ends it
///   while an isolated position remains;
/// * `0b11` (quarantined while in an episode): the last close ends BOTH — the quarantine silently,
///   the episode with its `CrossLiquidationEnded`.
#[test]
fn the_cross_quarantine_ends_with_the_last_cross_position() {
    // One cross position.
    let mut ctx = make_ctx();
    trade(&mut ctx, M1, ALICE, BOB, BUY, 10);
    set_flags(&mut ctx, ALICE, LIQ_FLAG_QUARANTINED);
    let logs = trade_reduce_only(&mut ctx, M1, ALICE, BOB, SELL, 10);
    assert_eq!(pos(&mut ctx, ALICE, M1).amount, 0);
    assert_eq!(flags(&mut ctx, ALICE), 0, "the last cross close cleared the quarantine");
    assert!(evs::<CrossLiquidationEnded>(&logs).is_empty(), "silently");

    // Two cross positions: the first close keeps the bit, the second clears it.
    let mut ctx = make_ctx();
    trade(&mut ctx, M1, ALICE, BOB, BUY, 10);
    trade(&mut ctx, M2, ALICE, BOB, SELL, 5);
    set_flags(&mut ctx, ALICE, LIQ_FLAG_QUARANTINED);
    trade_reduce_only(&mut ctx, M1, ALICE, BOB, SELL, 10);
    assert_eq!(flags(&mut ctx, ALICE), LIQ_FLAG_QUARANTINED, "a cross position remains");
    let logs = trade_reduce_only(&mut ctx, M2, ALICE, BOB, BUY, 5);
    assert_eq!(flags(&mut ctx, ALICE), 0, "the last one closed");
    assert!(evs::<CrossLiquidationEnded>(&logs).is_empty());

    // An isolated close does not end a cross quarantine.
    let mut ctx = make_ctx();
    ok(&mut ctx, ALICE, &setMarginTypeCall { marketId: M3, marginType: ISOLATED }.abi_encode());
    trade(&mut ctx, M1, ALICE, BOB, BUY, 10);
    trade(&mut ctx, M3, ALICE, BOB, BUY, 4);
    set_flags(&mut ctx, ALICE, LIQ_FLAG_QUARANTINED);
    trade_reduce_only(&mut ctx, M3, ALICE, BOB, SELL, 4);
    assert_eq!(pos(&mut ctx, ALICE, M3).amount, 0);
    assert_eq!(flags(&mut ctx, ALICE), LIQ_FLAG_QUARANTINED, "the cross position remains");
    trade_reduce_only(&mut ctx, M1, ALICE, BOB, SELL, 10);
    assert_eq!(flags(&mut ctx, ALICE), 0);

    // The last CROSS close ends it while an isolated position stays open: the account still holds
    // a position (`open_position_count` 1), so only the settle record's `has_liq_flags` arm sees
    // it.
    let mut ctx = make_ctx();
    ok(&mut ctx, ALICE, &setMarginTypeCall { marketId: M3, marginType: ISOLATED }.abi_encode());
    trade(&mut ctx, M1, ALICE, BOB, BUY, 10);
    trade(&mut ctx, M3, ALICE, BOB, BUY, 4);
    set_flags(&mut ctx, ALICE, LIQ_FLAG_QUARANTINED);
    let logs = trade_reduce_only(&mut ctx, M1, ALICE, BOB, SELL, 10);
    assert_eq!(pos(&mut ctx, ALICE, M3).amount, 4, "the isolated position is still open");
    assert_eq!(flags(&mut ctx, ALICE), 0, "the last cross close cleared the quarantine");
    assert!(evs::<CrossLiquidationEnded>(&logs).is_empty());

    // Quarantined while in an episode: the last close ends both, the episode with its event.
    let mut ctx = make_ctx();
    trade(&mut ctx, M1, ALICE, BOB, BUY, 10);
    set_flags(&mut ctx, ALICE, LIQ_FLAG_QUARANTINED | LIQ_FLAG_IN_LIQUIDATION);
    let logs = trade_reduce_only(&mut ctx, M1, ALICE, BOB, SELL, 10);
    assert_eq!(flags(&mut ctx, ALICE), 0, "both bits ended");
    let ended = evs::<CrossLiquidationEnded>(&logs);
    assert_eq!(ended.len(), 1, "the episode ends with its event");
    assert_eq!((ended[0].user, ended[0].marketId), (ALICE, M1));
}
