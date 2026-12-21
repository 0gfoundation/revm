//! v44 V3: the trigger budget of one oracle tick or drain (`run_deferred_sweeps`).
//!
//! Fires that PLACE a child order (fixed stop-loss / take-profit and trailing, combined) spend at
//! most `MAX_TRIGGER_ACTIONS_PER_UPDATE` = 30 of the 50 sweep actions, and the liquidation sweep
//! gets `50 − placing fires` (at least 20). Fires that place nothing (reason 6 or 11) spend their
//! own `MAX_NOOP_FIRES_PER_UPDATE` = 64. Either cap at 0 stops the walk with a deferral.
//!
//! Fixture: the `risk::tests` market (base 0, price 2 decimals, funding off, no book, so the mark
//! is the index). The crash tick goes from $100 to $85. At $85:
//! * a REAL stop is a reduce-only SELL stop-market of 1 at $90 owned by a healthy 1x long of
//!   `QTY`: it always has something to close, so its fire PLACES a market child, which expires
//!   unfilled (the book is empty) — a placing fire;
//! * a DUMMY is the same conditional owned by an account with no position: it fires with nothing
//!   to close and is spent as `ReduceOnlyWouldOpen` (6) — a no-op fire;
//! * an underwater long is `liquidation_cap::seed_underwater_longs`' 5x long of `QTY` (below
//!   maintenance, solvent), closed by ADL against WHALE.
//!
//! The walk takes the down list from the price nearest the mark, so conditionals at $90.01 or
//! $90.02 fire before those at $90.00, each level in placement order.
use super::liquidation_cap::{seed_underwater_longs, still_open};
use super::*;
use crate::interface::IPerpDex::{
    placeAlgoOrderCall, AlgoOrderCancelled, AlgoOrderTriggered, Liquidation, OrderPlaced, Trade,
};
use crate::risk::{
    MAX_NOOP_FIRES_PER_UPDATE, MAX_SWEEP_ACTIONS_PER_UPDATE, MAX_TRIGGER_ACTIONS_PER_UPDATE,
};
use crate::types::{AlgoOrderType, CancelReason, TimeInForce};

type Id = [u8; 32];

const RO: u8 = 1;
/// The real stops' trigger, $90.00.
const TRIGGER: u64 = 9_000;
/// The crash tick's index and mark, $85.00.
const CRASH: u64 = 8_500;

const PLACING: usize = MAX_TRIGGER_ACTIONS_PER_UPDATE as usize;
const NOOP: usize = MAX_NOOP_FIRES_PER_UPDATE as usize;
const SWEEP: usize = MAX_SWEEP_ACTIONS_PER_UPDATE as usize;

/// The `k`-th stop owner. `0xB7…`: clear of `seed_underwater_longs`' `[i; 20]` and of WHALE.
fn stopper(k: u8) -> Address {
    let mut b = [0xB7u8; 20];
    b[19] = k;
    Address::from(b)
}

/// The `k`-th account with no position. `0xA7…`, for the same reason.
fn dummy_owner(k: u8) -> Address {
    let mut b = [0xA7u8; 20];
    b[19] = k;
    Address::from(b)
}

/// A reduce-only SELL conditional of 1 for `owner`.
fn conditional(
    ctx: &mut TestCtx,
    owner: Address,
    kind: AlgoOrderType,
    trigger: u64,
    price: u64,
    tif: TimeInForce,
) -> Id {
    let out = crate::trading::algo::run_place_algo_order(
        &placeAlgoOrderCall {
            algoType: 0,
            marketId: MARKET_ID,
            side: Side::Sell as u8,
            orderType: kind as u8,
            triggerPrice: trigger,
            price,
            quantity: 1,
            tif: tif as u8,
            workingType: 0,
            clientAlgoId: FixedBytes::default(),
            flags: RO,
        }
        .abi_encode(),
        owner,
        ctx,
    )
    .unwrap();
    out[..32].try_into().unwrap()
}

fn stop_market(ctx: &mut TestCtx, owner: Address, trigger: u64) -> Id {
    conditional(ctx, owner, AlgoOrderType::StopMarket, trigger, 0, TimeInForce::Gtc)
}

/// A healthy 1x long of `QTY` @ $100 (equity $850 at $85 against a $141.67 requirement).
fn healthy_long(ctx: &mut TestCtx, owner: Address) {
    seed_position_account(ctx, owner, QTY, -ENTRY_VALUE, ENTRY_VALUE, 1, 0);
}

/// `n` real stops at `trigger`, 10 per fresh healthy long, owners `stopper(first..)`. Returns the
/// ids in placement order (= index FIFO order).
fn real_stops(ctx: &mut TestCtx, n: usize, trigger: u64, first: u8) -> Vec<Id> {
    let mut ids = Vec::new();
    for k in 0..n.div_ceil(10) {
        let owner = stopper(first + k as u8);
        healthy_long(ctx, owner);
        for _ in 0..(n - ids.len()).min(10) {
            ids.push(stop_market(ctx, owner, trigger));
        }
    }
    ids
}

/// `n` dummies at `trigger`, 32 per position-free owner (the per-market conditional cap), owners
/// `dummy_owner(0..)`.
fn dummies(ctx: &mut TestCtx, n: usize, trigger: u64) -> Vec<Id> {
    let mut ids = Vec::new();
    let mut k = 0u8;
    while ids.len() < n {
        let owner = dummy_owner(k);
        k += 1;
        assert_eq!(position(ctx, owner).amount, 0, "a dummy owner holds no position");
        for _ in 0..(n - ids.len()).min(crate::trading::algo::MAX_ALGO_ORDERS_PER_MARKET) {
            ids.push(stop_market(ctx, owner, trigger));
        }
    }
    ids
}

/// The $100 → $85 oracle tick; its logs.
fn crash(ctx: &mut TestCtx) -> Vec<primitives::Log> {
    let _ = JournalTr::take_logs(ctx.journal_mut());
    oracle_tick(ctx, CRASH, 31);
    assert_eq!(storage::load_mark_price(ctx, MARKET_ID).unwrap(), CRASH, "fixture: mark = index");
    JournalTr::take_logs(ctx.journal_mut())
}

/// `drainDeferredWork` → `(moreRemaining, logs)`.
fn drain(ctx: &mut TestCtx) -> (bool, Vec<primitives::Log>) {
    let out = crate::risk::run_drain_deferred_work(
        &drainDeferredWorkCall { marketId: MARKET_ID }.abi_encode(),
        ctx,
    )
    .unwrap();
    let more = drainDeferredWorkCall::abi_decode_returns(&out).unwrap();
    (more, JournalTr::take_logs(ctx.journal_mut()))
}

fn flag(ctx: &mut TestCtx) -> u8 {
    storage::load_market(ctx, MARKET_ID).unwrap().unwrap().deferred_work
}

/// The ids of every `AlgoOrderTriggered`, in stream order.
fn fired(logs: &[primitives::Log]) -> Vec<Id> {
    decode_events::<AlgoOrderTriggered>(logs).into_iter().map(|e| e.algoId.0).collect()
}

/// `(algoId, reason)` of every `AlgoOrderCancelled`, in stream order.
fn algo_cancels(logs: &[primitives::Log]) -> Vec<(Id, u8)> {
    decode_events::<AlgoOrderCancelled>(logs).into_iter().map(|e| (e.algoId.0, e.reason)).collect()
}

/// The ids among `of` of every `OrderPlaced` (a fired conditional's child carries its id; a
/// liquidation's close order is another id and is left out).
fn placed(logs: &[primitives::Log], of: &[Id]) -> Vec<Id> {
    decode_events::<OrderPlaced>(logs)
        .into_iter()
        .map(|e| e.orderId.0)
        .filter(|id| of.contains(id))
        .collect()
}

/// The user of every `Liquidation`, in stream order.
fn liquidated(logs: &[primitives::Log]) -> Vec<Address> {
    decode_events::<Liquidation>(logs).into_iter().map(|e| e.user).collect()
}

fn reasons(ids: &[Id], reason: CancelReason) -> Vec<(Id, u8)> {
    ids.iter().map(|id| (*id, reason as u8)).collect()
}

/// (g) The caps and their relation: the placing cap fits inside the sweep budget, so the
/// liquidations always keep at least 20. Mirrors the `const` assertion next to the caps.
#[test]
fn the_caps_are_30_placing_64_noop_and_20_left_for_liquidations() {
    assert_eq!(
        (MAX_TRIGGER_ACTIONS_PER_UPDATE, MAX_NOOP_FIRES_PER_UPDATE, MAX_SWEEP_ACTIONS_PER_UPDATE),
        (30, 64, 50)
    );
    const { assert!(MAX_TRIGGER_ACTIONS_PER_UPDATE <= MAX_SWEEP_ACTIONS_PER_UPDATE) };
    assert_eq!(MAX_SWEEP_ACTIONS_PER_UPDATE - MAX_TRIGGER_ACTIONS_PER_UPDATE, 20);
    let fresh = crate::trading::algo::TriggerBudgets::per_update();
    assert_eq!((fresh.placing, fresh.noop), (30, 64));
}

/// (a) 40 stops and 25 underwater longs: the tick fires 30 stops and liquidates 20 (50 − 30), with
/// the flag set; the drain fires the other 10 and liquidates the other 5, and clears it.
#[test]
fn forty_stops_and_twenty_five_underwater_split_thirty_twenty_then_ten_five() {
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    let losers = seed_underwater_longs(&mut ctx, 25);
    let stops = real_stops(&mut ctx, 40, TRIGGER, 0);

    let logs = crash(&mut ctx);
    assert_eq!(fired(&logs), stops[..PLACING].to_vec(), "the first 30 stops, in index order");
    assert_eq!(placed(&logs, &stops), stops[..PLACING].to_vec(), "each one placed its child");
    assert_eq!(liquidated(&logs), losers[..SWEEP - PLACING].to_vec(), "20 = 50 − 30");
    assert_eq!(still_open(&mut ctx, &losers), 5);
    assert_eq!(flag(&mut ctx), 1);

    let (more, logs) = drain(&mut ctx);
    assert!(!more);
    assert_eq!(fired(&logs), stops[PLACING..].to_vec());
    assert_eq!(liquidated(&logs), losers[SWEEP - PLACING..].to_vec());
    assert_eq!(still_open(&mut ctx, &losers), 0);
    assert_eq!(flag(&mut ctx), 0);
}

/// (b) 7 stops and 55 underwater longs: 7 fires, then 43 liquidations (50 − 7) on the tick; the
/// drain liquidates the last 12.
#[test]
fn seven_stops_leave_forty_three_liquidations() {
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    let losers = seed_underwater_longs(&mut ctx, 55);
    let stops = real_stops(&mut ctx, 7, TRIGGER, 0);

    let logs = crash(&mut ctx);
    assert_eq!(fired(&logs), stops);
    assert_eq!(liquidated(&logs), losers[..43].to_vec());
    assert_eq!(flag(&mut ctx), 1);

    let (more, logs) = drain(&mut ctx);
    assert!(!more);
    assert!(fired(&logs).is_empty());
    assert_eq!(liquidated(&logs), losers[43..].to_vec());
    assert_eq!(flag(&mut ctx), 0);
}

/// (c) The owner's accepted consequence: stop #31 belongs to an underwater long. The tick fires
/// the first 30 and stops; the liquidation sweep then liquidates that owner, and its cancel-all
/// spends the stop as `AlgoOrderCancelled(Liquidation = 3)` — it never triggers. The trigger leg's
/// deferral is a conservative one: the drain finds nothing left and clears the flag.
#[test]
fn stop_thirty_one_of_an_underwater_owner_is_liquidated_and_its_stop_cancelled() {
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    let losers = seed_underwater_longs(&mut ctx, 1);
    let stops = real_stops(&mut ctx, 30, TRIGGER, 0);
    let late = stop_market(&mut ctx, losers[0], TRIGGER);

    let logs = crash(&mut ctx);
    assert_eq!(fired(&logs), stops, "#31 is not reached");
    assert_eq!(liquidated(&logs), losers);
    assert_eq!(position(&mut ctx, losers[0]).amount, 0);
    assert_eq!(algo_cancels(&logs), vec![(late, CancelReason::Liquidation as u8)]);
    assert!(storage::load_order(&mut ctx, &late).unwrap().is_none());
    assert!(storage::load_user_algo_orders(&mut ctx, losers[0], MARKET_ID).unwrap().is_empty());
    assert_eq!(flag(&mut ctx), 1, "the trigger walk stopped on its cap with an entry left");

    let (more, logs) = drain(&mut ctx);
    assert!(!more);
    assert!(fired(&logs).is_empty() && liquidated(&logs).is_empty());
    assert_eq!(flag(&mut ctx), 0);
}

/// (d) Exactly 30 placing fires and a healthy book: all fire, NO flag (the walk ended on the
/// market, not on the cap, and the liquidations kept their 20). The drain is the read-only no-op.
#[test]
fn exactly_thirty_fires_on_a_healthy_book_raise_no_flag() {
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    let stops = real_stops(&mut ctx, PLACING, TRIGGER, 0);

    let logs = crash(&mut ctx);
    assert_eq!(fired(&logs), stops);
    assert!(liquidated(&logs).is_empty());
    assert_eq!(flag(&mut ctx), 0);

    let before = ctx.perp_write_count();
    let (more, logs) = drain(&mut ctx);
    assert!(!more && logs.is_empty());
    assert_eq!(ctx.perp_write_count(), before, "a no-op drain writes nothing");
}

/// (f) 70 stops at one mark: the tick fires 30 (flag set), the first drain 30 more (`more`), the
/// second the last 10 (`!more`, flag clear) — a keeper's `while (drain())` loop.
#[test]
fn seventy_stops_take_the_tick_and_two_drains() {
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    let stops = real_stops(&mut ctx, 70, TRIGGER, 0);

    let logs = crash(&mut ctx);
    assert_eq!(fired(&logs), stops[..30].to_vec());
    assert_eq!(flag(&mut ctx), 1);

    let (more, logs) = drain(&mut ctx);
    assert!(more, "30 more fired and 10 are still due");
    assert_eq!(fired(&logs), stops[30..60].to_vec());
    assert_eq!(flag(&mut ctx), 1);

    let (more, logs) = drain(&mut ctx);
    assert!(!more);
    assert_eq!(fired(&logs), stops[60..].to_vec());
    assert_eq!(flag(&mut ctx), 0);
    assert!(storage::load_algo_down_prices(&mut ctx, MARKET_ID).unwrap().is_empty());
}

/// (h) The v0.1 front-running attack, closed (Q19). One account with NO position rests 30
/// reduce-only conditionals one tick past the mark ($90.01), ahead of 5 real stops ($90.00). On
/// the crossing tick all 30 dummies are spent as `ReduceOnlyWouldOpen` (6) on the no-op cap, all 5
/// real stops fire and place in the same call, and the liquidations get 45 (50 − 5 placing fires).
#[test]
fn thirty_position_free_dummies_do_not_crowd_out_real_stops() {
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    let losers = seed_underwater_longs(&mut ctx, 50);
    let dummy = dummies(&mut ctx, 30, TRIGGER + 1);
    assert_eq!(
        storage::load_user_algo_orders(&mut ctx, dummy_owner(0), MARKET_ID).unwrap(),
        dummy,
        "one account holds all 30"
    );
    let real = real_stops(&mut ctx, 5, TRIGGER, 0);

    let logs = crash(&mut ctx);
    let mut want = dummy.clone();
    want.extend_from_slice(&real);
    assert_eq!(fired(&logs), want, "every dummy, then every real stop, in one call");
    assert_eq!(algo_cancels(&logs), reasons(&dummy, CancelReason::ReduceOnlyWouldOpen));
    let all: Vec<Id> = dummy.iter().chain(&real).copied().collect();
    assert_eq!(placed(&logs, &all), real, "only the real stops placed a child");
    assert_eq!(liquidated(&logs), losers[..45].to_vec(), "50 − 5 placing fires");
    assert_eq!(flag(&mut ctx), 1, "5 losers left");

    let (more, logs) = drain(&mut ctx);
    assert!(!more);
    assert_eq!(liquidated(&logs), losers[45..].to_vec());
    assert_eq!(flag(&mut ctx), 0);
}

/// (i) More dummies than the no-op cap: 65 of them (three position-free accounts: 32 + 32 + 1, the
/// per-market conditional cap) ahead of one real stop. The call spends 64 on the no-op cap, stops
/// the walk with the flag set — the real stop not reached — and the liquidations get the full 50.
/// The drain spends the 65th dummy, fires the real stop, and liquidates the rest.
#[test]
fn sixty_five_dummies_spend_the_noop_cap_and_the_drain_reaches_the_real_stop() {
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    let losers = seed_underwater_longs(&mut ctx, 55);
    let dummy = dummies(&mut ctx, NOOP + 1, TRIGGER + 1);
    let real = real_stops(&mut ctx, 1, TRIGGER, 0);

    let logs = crash(&mut ctx);
    assert_eq!(fired(&logs), dummy[..NOOP].to_vec());
    assert_eq!(algo_cancels(&logs), reasons(&dummy[..NOOP], CancelReason::ReduceOnlyWouldOpen));
    let all: Vec<Id> = dummy.iter().chain(&real).copied().collect();
    assert!(placed(&logs, &all).is_empty());
    assert_eq!(liquidated(&logs), losers[..SWEEP].to_vec(), "no placing fire: all 50");
    assert_eq!(flag(&mut ctx), 1);
    assert!(storage::load_order(&mut ctx, &real[0]).unwrap().is_some(), "not reached");

    let (more, logs) = drain(&mut ctx);
    assert!(!more);
    assert_eq!(fired(&logs), vec![dummy[NOOP], real[0]]);
    assert_eq!(algo_cancels(&logs), reasons(&dummy[NOOP..], CancelReason::ReduceOnlyWouldOpen));
    assert_eq!(placed(&logs, &all), real);
    assert_eq!(liquidated(&logs), losers[SWEEP..].to_vec());
    assert_eq!(flag(&mut ctx), 0);
}

/// (k) A fire whose child is REFUSED (`TriggerRejected`, 10: a fired FOK with nothing to fill) or
/// EXPIRES unfilled (a market child into an empty book) reached its placement, so it is charged
/// to the 30, not to the no-op cap. 15 FOK stops ($90.02) and 15 market stops ($90.01) take all
/// 30; 5 more market stops ($90.00) wait for the drain, and the liquidations get 20 (50 − 30).
#[test]
fn refused_and_unfilled_children_are_placing_fires() {
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    let losers = seed_underwater_longs(&mut ctx, 25);
    let owner = stopper(0);
    healthy_long(&mut ctx, owner);
    let fok: Vec<Id> = (0..15)
        .map(|_| {
            conditional(&mut ctx, owner, AlgoOrderType::Stop, TRIGGER + 2, 8_400, TimeInForce::Fok)
        })
        .collect();
    let unfilled = real_stops(&mut ctx, 15, TRIGGER + 1, 1);
    let late = real_stops(&mut ctx, 5, TRIGGER, 3);

    let logs = crash(&mut ctx);
    let mut want = fok.clone();
    want.extend_from_slice(&unfilled);
    assert_eq!(fired(&logs), want);
    assert_eq!(algo_cancels(&logs), reasons(&fok, CancelReason::TriggerRejected));
    let all: Vec<Id> = fok.iter().chain(&unfilled).chain(&late).copied().collect();
    assert_eq!(
        placed(&logs, &all),
        unfilled,
        "a refused child is log-clean; an unfilled one was placed"
    );
    assert!(decode_events::<Trade>(&logs).is_empty(), "nothing filled");
    assert_eq!(position(&mut ctx, owner).amount, QTY);
    assert_eq!(liquidated(&logs), losers[..20].to_vec());
    assert_eq!(flag(&mut ctx), 1);

    let (more, logs) = drain(&mut ctx);
    assert!(!more);
    assert_eq!(fired(&logs), late);
    assert_eq!(liquidated(&logs), losers[20..].to_vec());
    assert_eq!(flag(&mut ctx), 0);
}

/// (l) A fire whose placement FAULTED (`TriggerFaulted`, 12 — here the fault sweeps' forced skip,
/// which fails the fire at its placement as if it had faulted after writing) reached its placement
/// too, so it is a PLACING fire, one of the 30 (Q19). 31 real stops and 25 underwater longs, the
/// first stop's fire forced to fault: the tick fires 30 — the faulted one, spent with reason 12,
/// and 29 that place — liquidates 20 (50 − 30) and sets the flag, stop #31 waiting for the drain.
/// Charged to the no-op cap instead, the faulted fire would have let all 31 fire on the tick, past
/// the 30 cap. The drain fires #31 and liquidates the other 5. (The forced skip fails ONE item;
/// one is enough to tell the two charges apart.)
#[cfg(feature = "fault-inject")]
#[test]
fn a_faulted_fire_is_a_placing_fire() {
    // The skip is provoked on purpose (the strict check opted out), and it ticks the process-wide
    // skip counter other tests read.
    let _lock = crate::trading::tests::lock_tripwire_counter();
    let _allow = crate::sweep_skip::allow_sweep_skip();
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    let losers = seed_underwater_longs(&mut ctx, 25);
    let stops = real_stops(&mut ctx, PLACING + 1, TRIGGER, 0);

    let forced = crate::fault::force_skip(&crate::fault::SkipRecord {
        kind: crate::sweep_skip::SkipKind::TriggerFire,
        user: stopper(0),
        market_id: MARKET_ID,
        item_id: stops[0],
        spent: 0,
        quarantined: false,
        reason: crate::fault::FAULT_REASON.into(),
        adl_before: 0,
        adl_at_fault: 0,
        deferred_before: false,
        deferred_at_fault: false,
    });
    let logs = crash(&mut ctx);
    assert!(crate::fault::forced_skip_consumed(), "the first stop's fire was not reached");
    drop(forced);
    assert_eq!(fired(&logs), stops[..PLACING].to_vec(), "the faulted fire and 29 more: 30");
    assert_eq!(algo_cancels(&logs), reasons(&stops[..1], CancelReason::TriggerFaulted));
    assert_eq!(placed(&logs, &stops), stops[1..PLACING].to_vec(), "the faulted one placed nothing");
    assert_eq!(liquidated(&logs), losers[..SWEEP - PLACING].to_vec(), "20 = 50 − 30");
    assert!(storage::load_order(&mut ctx, &stops[PLACING]).unwrap().is_some(), "#31 waits");
    assert_eq!(flag(&mut ctx), 1);

    let (more, logs) = drain(&mut ctx);
    assert!(!more);
    assert_eq!(fired(&logs), stops[PLACING..].to_vec());
    assert_eq!(liquidated(&logs), losers[SWEEP - PLACING..].to_vec());
    assert_eq!(flag(&mut ctx), 0);
}

// ── v46 F: the `SweepBacklog` rows of these budgets (`docs/perpdex-v46-spec.md` §5.9, §7.2 F) ──

/// Every `SweepBacklog` row of `logs`, as `(moreRemaining, deferredLegs, uncheckedPositions,
/// liquidationSteps, placingFires, noopFires)`.
fn backlog(logs: &[primitives::Log]) -> Vec<(bool, u8, u32, u16, u16, u16)> {
    decode_events::<crate::interface::IPerpDex::SweepBacklog>(logs)
        .into_iter()
        .map(|b| {
            assert_eq!(b.marketId, MARKET_ID);
            (
                b.moreRemaining,
                b.deferredLegs,
                b.uncheckedPositions,
                b.liquidationSteps,
                b.placingFires,
                b.noopFires,
            )
        })
        .collect()
}

/// The registry entries the liquidation sweep never reached when it stopped on its budget right
/// after liquidating the `n`-th of `losers`: every entry after that one (Q73, `len − i`).
fn unchecked_after(ctx: &mut TestCtx, losers: &[Address], n: usize) -> u32 {
    let reg = storage::load_position_registry(ctx, MARKET_ID).unwrap();
    let (idx, _) = reg.iter().enumerate().filter(|(_, u)| losers.contains(u)).nth(n - 1).unwrap();
    u32::try_from(reg.len() - (idx + 1)).unwrap()
}

/// **F test 1.** The tick of (b) stops on the step budget: ONE row, its last log —
/// `moreRemaining`, the liquidations' bit (16), the 12 losers and every other entry the sweep
/// never reached (`len − i`), 43 steps, 7 placing fires. The drain that finishes the work emits
/// the closing row (`moreRemaining = false`, 12 steps); the next clean tick emits nothing.
#[test]
fn f1_a_tick_stopped_on_the_step_budget_reports_its_backlog_and_the_drain_closes_it() {
    use crate::interface::SWEEP_LEG_LIQUIDATIONS;
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    let losers = seed_underwater_longs(&mut ctx, 55);
    real_stops(&mut ctx, 7, TRIGGER, 0);
    let unchecked = unchecked_after(&mut ctx, &losers, 43);
    assert!(unchecked >= 12, "the 12 losers left at least");

    let logs = crash(&mut ctx);
    assert_eq!(backlog(&logs), vec![(true, SWEEP_LEG_LIQUIDATIONS, unchecked, 43, 7, 0)]);
    let last = logs.last().unwrap().data.topics()[0];
    assert_eq!(last, crate::interface::IPerpDex::SweepBacklog::SIGNATURE_HASH, "the last log");

    let (more, logs) = drain(&mut ctx);
    assert!(!more);
    assert_eq!(backlog(&logs), vec![(false, 0, 0, 12, 0, 0)], "the closing row");

    let _ = JournalTr::take_logs(ctx.journal_mut());
    oracle_tick(&mut ctx, CRASH, 46);
    assert!(backlog(&JournalTr::take_logs(ctx.journal_mut())).is_empty(), "nothing to report");
}

/// **F test 2.** The crowds: (a)'s 30 placing fires stop the fixed-trigger walk (bit 1, value 2)
/// and leave the liquidations 20 of 50 (bit 4, value 16); (i)'s 64 no-op fires stop it on the
/// no-op cap with the liquidations given the full 50.
#[test]
fn f2_a_trigger_crowd_reports_its_legs_and_its_fires() {
    use crate::interface::{SWEEP_LEG_LIQUIDATIONS, SWEEP_LEG_TRIGGERS};
    let legs = SWEEP_LEG_TRIGGERS | SWEEP_LEG_LIQUIDATIONS;

    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    let losers = seed_underwater_longs(&mut ctx, 25);
    real_stops(&mut ctx, 40, TRIGGER, 0);
    let unchecked = unchecked_after(&mut ctx, &losers, SWEEP - PLACING);
    let logs = crash(&mut ctx);
    assert_eq!(backlog(&logs), vec![(true, legs, unchecked, 20, 30, 0)]);
    let (_, logs) = drain(&mut ctx);
    assert_eq!(backlog(&logs), vec![(false, 0, 0, 5, 10, 0)]);

    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    let losers = seed_underwater_longs(&mut ctx, 55);
    dummies(&mut ctx, NOOP + 1, TRIGGER + 1);
    real_stops(&mut ctx, 1, TRIGGER, 0);
    let unchecked = unchecked_after(&mut ctx, &losers, SWEEP);
    let logs = crash(&mut ctx);
    assert_eq!(backlog(&logs), vec![(true, legs, unchecked, 50, 0, 64)]);
}
