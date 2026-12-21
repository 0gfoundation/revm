//! v46 E — the liquidation quarantine's view and the admin's re-arm
//! (`docs/perpdex-v46-spec.md` §2.6, §5.8, §6.7, §7.2 E), on this suite's multi-market fixture
//! (the real cross gate) and its fault vehicle: a fee-charging maker (MAKER, maker fee 0.1%) on
//! M1's book with the fee recipient — the admin — unset. A candidate's close writes first and then
//! reaches that maker, whose fee credit refuses: a fault after writes, so the sweep rolls the
//! attempt back and QUARANTINES the candidate (T4). Restoring the admin removes the fault (the
//! "fixing release"); the admin's re-arm runs with the admin restored for that call only.
//!
//! Every test that provokes a skip holds `lock_tripwire_counter` + `allow_sweep_skip`.

use super::*;
use crate::interface::IPerpDex::{
    getLiquidationQuarantineCall, rearmLiquidationCall, LiquidationRearmed, SweepItemSkipped,
};

/// The fee-free bidder (a plain ISOLATED account of the fixture).
const FREE: Address = KEEPER;
/// The mark every fault scene sits at: a 3x long of $100 is below maintenance there.
const MARK: u64 = px(75);
const ISOLATED_KIND: u8 = 0;
const CROSS_KIND: u8 = 1;

fn loser(i: u8) -> Address {
    Address::from([0x60 + i; 20])
}

/// `user`, funded, ISOLATED at 3x on M1, long `qty` at $100 against BOB.
fn isolated_long(ctx: &mut TestCtx, user: Address, qty: u64) {
    JournalTr::load_account(ctx.journal_mut(), user).unwrap();
    set_wallet(ctx, user, WALLET);
    // The fixture's own accounts but ALICE are ISOLATED already.
    let current = crate::margin::margin_type::effective_margin_type(&pos(ctx, user, M1));
    if current != MarginType::Isolated {
        set_type(ctx, user, M1, ISOLATED);
    }
    set_leverage(ctx, user, M1, 3);
    trade(ctx, M1, user, BOB, BUY, px(100), qty);
}

/// The vehicle on M1: FREE bids 5 @ $75 (a loser of 5 closes on it alone), MAKER (maker fee 0.1%)
/// bids 100 @ $74 (a loser of 10 reaches it and faults); the mark at [`MARK`]; the fee recipient
/// unset.
fn arm_fault(ctx: &mut TestCtx) {
    let fees = crate::types::UserFeeRates { maker_fee_ppm: 1_000, taker_fee_ppm: 0 };
    storage::save_user_fee_rates(ctx, MAKER, fees).unwrap();
    rest(ctx, FREE, M1, BUY, MARK, 5);
    rest(ctx, MAKER, M1, BUY, px(74), 100);
    set_mark(ctx, M1, MARK);
    storage::save_admin(ctx, Address::ZERO).unwrap();
    storage::flush_account_snapshots(ctx).unwrap();
    let _ = JournalTr::take_logs(ctx.journal_mut());
}

/// The fix ships: the fee recipient is back.
fn fix(ctx: &mut TestCtx) {
    storage::save_admin(ctx, ADMIN).unwrap();
}

/// `drainDeferredWork(M1)` with its bit set first (the drain's fast path skips a clean market).
fn drain(ctx: &mut TestCtx) -> Vec<Log> {
    storage::save_deferred_work(ctx, M1, true).unwrap();
    let _ = JournalTr::take_logs(ctx.journal_mut());
    ok(ctx, KEEPER, &drainDeferredWorkCall { marketId: M1 }.abi_encode())
}

fn rearm_input(user: Address, m: u64, kind: u8) -> Vec<u8> {
    rearmLiquidationCall { user, marketId: m, kind }.abi_encode()
}

/// The admin's re-arm, with the admin restored for this call only (the fault stays armed if it
/// was); its `LiquidationRearmed`, checked.
fn rearm(ctx: &mut TestCtx, user: Address, m: u64, kind: u8) {
    let admin = storage::load_admin(ctx).unwrap();
    fix(ctx);
    let _ = JournalTr::take_logs(ctx.journal_mut());
    let logs = ok(ctx, ADMIN, &rearm_input(user, m, kind));
    storage::save_admin(ctx, admin).unwrap();
    let e = evs::<LiquidationRearmed>(&logs);
    assert_eq!(logs.len(), 1, "the event is the call's only log");
    assert_eq!((e[0].user, e[0].marketId, e[0].kind, e[0].by), (user, m, kind, ADMIN));
}

/// `getLiquidationQuarantine(user)`, statically.
fn view(ctx: &mut TestCtx, user: Address) -> (bool, bool, Vec<u64>) {
    let input = getLiquidationQuarantineCall { user }.abi_encode();
    let out = run_perp_dex_call(&input, 30_000_000, KEEPER, U256::ZERO, true, ctx).unwrap();
    assert!(!out.reverted, "{}", revert_reason(&out));
    let r = getLiquidationQuarantineCall::abi_decode_returns(&out.bytes).unwrap();
    (r.inLiquidation, r.crossQuarantined, r.isolatedMarketIds)
}

fn quarantined_skips(logs: &[Log]) -> Vec<(Address, u8)> {
    let skips = evs::<SweepItemSkipped>(logs);
    skips.iter().filter(|s| s.quarantined).map(|s| (s.user, s.kind)).collect()
}

fn liq_flags(ctx: &mut TestCtx, user: Address) -> u8 {
    storage::load_account(ctx, user).unwrap().liq_flags
}

/// **E test 1.** One drain quarantines an ISOLATED candidate (CAROL) and a CROSS one (ALICE) by
/// injected faults; the view lists them. Every refusal is write-free: calldata, auth, unknown
/// market, invalid kind, and each kind's own — with no fallthrough (kind 1 on an account with only
/// an isolated quarantine, kind 0 on a CROSSED position or a flat one). Kind 0 and kind 1 then
/// clear exactly their flag and emit `LiquidationRearmed`.
#[test]
fn the_view_lists_both_kinds_and_each_re_arm_clears_exactly_its_flag() {
    let _lock = crate::trading::tests::lock_tripwire_counter();
    let _allow = crate::sweep_skip::allow_sweep_skip();
    let mut ctx = make_ctx();
    long_10_on_m1(&mut ctx, usd(300));
    isolated_long(&mut ctx, CAROL, 10);
    arm_fault(&mut ctx);
    let logs = drain(&mut ctx);
    let mut skipped = quarantined_skips(&logs);
    skipped.sort();
    assert_eq!(skipped, vec![(ALICE, CROSS_KIND), (CAROL, ISOLATED_KIND)]);
    assert_eq!(view(&mut ctx, CAROL), (false, false, vec![M1]));
    assert_eq!(view(&mut ctx, ALICE), (false, true, vec![]));
    assert_eq!(view(&mut ctx, BOB), (false, false, vec![]));
    fix(&mut ctx);

    let mut short = rearm_input(CAROL, M1, ISOLATED_KIND);
    short.truncate(short.len() - 1);
    rejects(&mut ctx, ADMIN, &short, "rearmLiquidation: invalid calldata");
    let input = rearm_input(CAROL, M1, ISOLATED_KIND);
    rejects(&mut ctx, KEEPER, &input, "not authorised: caller is not admin");
    rejects(&mut ctx, CAROL, &input, "not authorised: caller is not admin");
    rejects(&mut ctx, ADMIN, &rearm_input(CAROL, 99, 0), "rearmLiquidation: unknown market");
    rejects(&mut ctx, ADMIN, &rearm_input(CAROL, M1, 2), "rearmLiquidation: invalid kind");
    rejects(&mut ctx, ADMIN, &rearm_input(CAROL, M1, 0xff), "rearmLiquidation: invalid kind");
    let no_account = "rearmLiquidation: account not quarantined";
    rejects(&mut ctx, ADMIN, &rearm_input(CAROL, M1, CROSS_KIND), no_account);
    let no_position = "rearmLiquidation: position not quarantined";
    // ALICE's M1 position is CROSSED: its quarantine is the account's.
    rejects(&mut ctx, ADMIN, &rearm_input(ALICE, M1, ISOLATED_KIND), no_position);
    rejects(&mut ctx, ADMIN, &rearm_input(CAROL, M2, ISOLATED_KIND), no_position);

    let carol = pos(&mut ctx, CAROL, M1);
    rearm(&mut ctx, CAROL, M1, ISOLATED_KIND);
    let mut want = carol;
    want.liq_quarantined = false;
    assert_eq!(pos(&mut ctx, CAROL, M1), want, "only the flag moved");
    assert_eq!(view(&mut ctx, CAROL), (false, false, vec![]));
    rejects(&mut ctx, ADMIN, &rearm_input(CAROL, M1, ISOLATED_KIND), no_position);

    let alice = storage::load_account(&mut ctx, ALICE).unwrap();
    rearm(&mut ctx, ALICE, M3, CROSS_KIND);
    let mut want = alice;
    want.liq_flags = 0;
    assert_eq!(storage::load_account(&mut ctx, ALICE).unwrap(), want, "only bit 1 moved");
    assert_eq!(view(&mut ctx, ALICE), (false, false, vec![]));
    rejects(&mut ctx, ADMIN, &rearm_input(ALICE, M1, CROSS_KIND), no_account);
}

/// **E test 2.** Both flags at once — the account's cross quarantine and its ISOLATED position's in
/// M2: each kind clears only its own; the view tracks both.
#[test]
fn with_both_flags_set_each_kind_clears_only_its_own() {
    let mut ctx = make_ctx();
    long_10_on_m1(&mut ctx, usd(10_000));
    set_type(&mut ctx, ALICE, M2, ISOLATED);
    trade(&mut ctx, M2, ALICE, CAROL, BUY, px(100), 1);
    storage::quarantine_position(&mut ctx, ALICE, M2).unwrap();
    storage::mutate_account(&mut ctx, ALICE, |a| a.liq_flags |= crate::types::LIQ_FLAG_QUARANTINED)
        .unwrap();
    assert_eq!(view(&mut ctx, ALICE), (false, true, vec![M2]));

    rearm(&mut ctx, ALICE, M2, ISOLATED_KIND);
    assert_eq!(view(&mut ctx, ALICE), (false, true, vec![]));
    assert_eq!(liq_flags(&mut ctx, ALICE), crate::types::LIQ_FLAG_QUARANTINED);
    rearm(&mut ctx, ALICE, M1, CROSS_KIND);
    assert_eq!(view(&mut ctx, ALICE), (false, false, vec![]));
}

/// **E test 3.** A quarantine that ended with its position (the owner closed it) leaves nothing to
/// re-arm: `position not quarantined`.
#[test]
fn a_flat_target_is_not_quarantined() {
    let _lock = crate::trading::tests::lock_tripwire_counter();
    let _allow = crate::sweep_skip::allow_sweep_skip();
    let mut ctx = make_ctx();
    isolated_long(&mut ctx, CAROL, 10);
    arm_fault(&mut ctx);
    assert_eq!(quarantined_skips(&drain(&mut ctx)), vec![(CAROL, ISOLATED_KIND)]);
    fix(&mut ctx);
    ok(&mut ctx, CAROL, &order_flags(M1, SELL, px(74), 10, IOC, RO));
    let p = pos(&mut ctx, CAROL, M1);
    assert_eq!((p.amount, p.liq_quarantined), (0, false));
    let no_position = "rearmLiquidation: position not quarantined";
    rejects(&mut ctx, ADMIN, &rearm_input(CAROL, M1, ISOLATED_KIND), no_position);
}

/// **E tests 4 and 6.** Re-armed with the fault still there, the next sweep faults on the
/// candidate again and re-quarantines it (`SweepItemSkipped`, nothing else of the attempt
/// survives). Re-armed after the fix, a candidate below maintenance is liquidated.
#[test]
fn a_re_armed_candidate_is_judged_by_the_next_sweep() {
    let _lock = crate::trading::tests::lock_tripwire_counter();
    let _allow = crate::sweep_skip::allow_sweep_skip();
    let mut ctx = make_ctx();
    isolated_long(&mut ctx, CAROL, 10);
    arm_fault(&mut ctx);
    assert_eq!(quarantined_skips(&drain(&mut ctx)), vec![(CAROL, ISOLATED_KIND)]);
    // The quarantine holds: the next sweep passes it over.
    assert!(quarantined_skips(&drain(&mut ctx)).is_empty());

    // A premature re-arm: the fault recurs and quarantines it again — at the cost of one of the
    // sweep's fault slots and `max(1, spent)` of its steps (an isolated attempt: one), which the
    // drain's closing row reports.
    rearm(&mut ctx, CAROL, M1, ISOLATED_KIND);
    let before = pos(&mut ctx, CAROL, M1);
    let logs = drain(&mut ctx);
    assert_eq!(quarantined_skips(&logs), vec![(CAROL, ISOLATED_KIND)]);
    assert!(evs::<Liquidation>(&logs).is_empty());
    let rows = evs::<crate::interface::IPerpDex::SweepBacklog>(&logs);
    assert_eq!(rows.len(), 1, "the drained bit's closing row");
    assert_eq!((rows[0].moreRemaining, rows[0].liquidationSteps), (false, 1), "max(1, spent)");
    let mut want = before;
    want.liq_quarantined = true;
    assert_eq!(pos(&mut ctx, CAROL, M1), want);

    // After the fix: re-armed, liquidated.
    fix(&mut ctx);
    rearm(&mut ctx, CAROL, M1, ISOLATED_KIND);
    let logs = drain(&mut ctx);
    assert!(quarantined_skips(&logs).is_empty());
    let l = evs::<Liquidation>(&logs);
    assert_eq!((l.len(), l[0].user, l[0].marketId), (1, CAROL, M1));
    assert_eq!(pos(&mut ctx, CAROL, M1).amount, 0);
}

/// **E test 6, healthy.** Re-armed after the fix while the mark has recovered: the sweep leaves the
/// position alone, the flag stays clear, and it trades normally again (a non-reduce-only order).
#[test]
fn a_healthy_re_armed_candidate_is_left_alone_and_trades_normally() {
    let _lock = crate::trading::tests::lock_tripwire_counter();
    let _allow = crate::sweep_skip::allow_sweep_skip();
    let mut ctx = make_ctx();
    isolated_long(&mut ctx, CAROL, 10);
    arm_fault(&mut ctx);
    assert_eq!(quarantined_skips(&drain(&mut ctx)), vec![(CAROL, ISOLATED_KIND)]);
    // Quarantined, an opening order is refused (reduce-only).
    fix(&mut ctx);
    set_mark(&mut ctx, M1, px(100));
    let open = order(M1, BUY, px(60), 1, GTC);
    assert!(call(&mut ctx, CAROL, &open).reverted, "a quarantined position trades reduce-only");

    rearm(&mut ctx, CAROL, M1, ISOLATED_KIND);
    let before = pos(&mut ctx, CAROL, M1);
    let logs = drain(&mut ctx);
    assert!(evs::<Liquidation>(&logs).is_empty() && quarantined_skips(&logs).is_empty());
    assert_eq!(pos(&mut ctx, CAROL, M1), before, "healthy: left alone, the flag clear");
    rest(&mut ctx, CAROL, M1, BUY, px(60), 1);
}

/// **E test 6, ADL.** A cross holder whose account quarantine is re-armed is an ADL counterparty
/// again (`adl_passes_over_a_quarantined_cross_holder`, with the re-arm in between).
#[test]
fn a_re_armed_cross_holder_is_an_adl_counterparty_again() {
    let mut ctx = make_ctx();
    set_type(&mut ctx, CAROL, M1, CROSSED);
    trade(&mut ctx, M1, ALICE, BOB, BUY, px(100), 5);
    trade(&mut ctx, M1, ALICE, CAROL, BUY, px(100), 5);
    set_wallet(&mut ctx, ALICE, usd(300));
    storage::mutate_account(&mut ctx, CAROL, |a| a.liq_flags |= crate::types::LIQ_FLAG_QUARANTINED)
        .unwrap();
    rearm(&mut ctx, CAROL, M1, CROSS_KIND);
    let logs = tick(&mut ctx, M1, px(80));
    let mut winners: Vec<Address> = adls(&logs).iter().map(|a| a.1).collect();
    winners.sort();
    winners.dedup();
    assert_eq!(winners, vec![BOB, CAROL]);
}

/// The scene of E test 5: losers L1–L4 (10 each: they reach MAKER and fault) then L5 (5: it closes
/// on FREE's bid alone), all ISOLATED on M1. The first drain quarantines L1–L4 — the 4-fault cap
/// stops it there, so L5 is untried.
fn four_quarantined_and_one_untried() -> TestCtx {
    let mut ctx = make_ctx();
    for i in 1..=4 {
        isolated_long(&mut ctx, loser(i), 10);
    }
    isolated_long(&mut ctx, loser(5), 5);
    arm_fault(&mut ctx);
    let skipped: Vec<Address> = quarantined_skips(&drain(&mut ctx)).iter().map(|s| s.0).collect();
    assert_eq!(skipped, (1..=4).map(loser).collect::<Vec<_>>());
    assert_ne!(pos(&mut ctx, loser(5), M1).amount, 0, "the cap left L5 untried");
    ctx
}

/// **E test 5 (D5, N1).** With the fault still there, three re-armed candidates fault again and
/// use three of the sweep's four fault slots: the sweep goes on past them and liquidates L5. Four
/// re-armed candidates use all four: the fourth stops the sweep, L5 waits, and the next drain (the
/// four quarantined again, passed over at no cost) liquidates it.
#[test]
fn faulting_re_arms_use_the_sweeps_fault_slots() {
    let _lock = crate::trading::tests::lock_tripwire_counter();
    let _allow = crate::sweep_skip::allow_sweep_skip();
    assert_eq!(crate::sweep_skip::MAX_APPLY_FAULTS_PER_SWEEP, 4);

    let mut ctx = four_quarantined_and_one_untried();
    for i in 1..=3 {
        rearm(&mut ctx, loser(i), M1, ISOLATED_KIND);
    }
    let logs = drain(&mut ctx);
    let skipped: Vec<Address> = quarantined_skips(&logs).iter().map(|s| s.0).collect();
    assert_eq!(skipped, (1..=3).map(loser).collect::<Vec<_>>(), "three fault again");
    let l = evs::<Liquidation>(&logs);
    assert_eq!((l.len(), l[0].user), (1, loser(5)), "the sweep went on past them");

    let mut ctx = four_quarantined_and_one_untried();
    for i in 1..=4 {
        rearm(&mut ctx, loser(i), M1, ISOLATED_KIND);
    }
    let reg = storage::load_position_registry(&mut ctx, M1).unwrap();
    let i = reg.iter().position(|u| *u == loser(4)).unwrap();
    let unchecked = u32::try_from(reg.len() - i - 1).unwrap();
    assert!(unchecked > 0 && reg[i + 1..].contains(&loser(5)));
    let logs = drain(&mut ctx);
    let skipped: Vec<Address> = quarantined_skips(&logs).iter().map(|s| s.0).collect();
    assert_eq!(skipped, (1..=4).map(loser).collect::<Vec<_>>(), "four fault again");
    assert!(evs::<Liquidation>(&logs).is_empty(), "the fourth fault stopped the sweep");
    assert_ne!(pos(&mut ctx, loser(5), M1).amount, 0, "L5 waits");
    // The stop is not a deferral (`moreRemaining` false: the bit the drain found is cleared), and
    // the row counts what it never reached.
    assert_eq!(backlog(&logs), vec![(M1, false, 0, unchecked)]);
    assert_eq!(deferred_of(&mut ctx, M1), 0);
    let logs = drain(&mut ctx);
    assert!(quarantined_skips(&logs).is_empty());
    assert_eq!(evs::<Liquidation>(&logs)[0].user, loser(5));
}

/// **E test 7 (D6).** `-2023` stays while ANY account flag remains set: a kind-1 re-arm with bit 0
/// (in liquidation) still set, and a kind-0 re-arm on an account whose bit 1 is set.
#[test]
fn minus_2023_stays_while_any_account_flag_is_set() {
    let mut ctx = make_ctx();
    long_10_on_m1(&mut ctx, usd(10_000));
    set_type(&mut ctx, ALICE, M2, ISOLATED);
    trade(&mut ctx, M2, ALICE, CAROL, BUY, px(100), 1);
    let both = crate::types::LIQ_FLAG_IN_LIQUIDATION | crate::types::LIQ_FLAG_QUARANTINED;
    storage::mutate_account(&mut ctx, ALICE, |a| a.liq_flags = both).unwrap();
    storage::quarantine_position(&mut ctx, ALICE, M2).unwrap();
    let open = |m| order(m, BUY, px(90), 1, GTC);
    let refused = crate::trading::IN_LIQUIDATION_REJECT;

    rearm(&mut ctx, ALICE, M1, CROSS_KIND);
    assert_eq!(liq_flags(&mut ctx, ALICE), crate::types::LIQ_FLAG_IN_LIQUIDATION);
    assert_eq!(view(&mut ctx, ALICE), (true, false, vec![M2]));
    rejects(&mut ctx, ALICE, &open(M3), refused);

    storage::mutate_account(&mut ctx, ALICE, |a| a.liq_flags = crate::types::LIQ_FLAG_QUARANTINED)
        .unwrap();
    rearm(&mut ctx, ALICE, M2, ISOLATED_KIND);
    assert!(!pos(&mut ctx, ALICE, M2).liq_quarantined);
    rejects(&mut ctx, ALICE, &open(M2), refused);
    rejects(&mut ctx, ALICE, &open(M3), refused);
}

/// **E test 8.** A keeper's `liquidate()` after a premature re-arm meets the fault: the CALLER's
/// transaction reverts with it and a manual call quarantines nothing. After the fix it liquidates.
#[test]
fn liquidate_after_a_premature_re_arm_reverts_and_quarantines_nothing() {
    let _lock = crate::trading::tests::lock_tripwire_counter();
    let _allow = crate::sweep_skip::allow_sweep_skip();
    let mut ctx = make_ctx();
    isolated_long(&mut ctx, CAROL, 10);
    arm_fault(&mut ctx);
    assert_eq!(quarantined_skips(&drain(&mut ctx)), vec![(CAROL, ISOLATED_KIND)]);
    rearm(&mut ctx, CAROL, M1, ISOLATED_KIND);
    let before = pos(&mut ctx, CAROL, M1);
    {
        let _backstop = crate::call::allow_backstop();
        let out = call(&mut ctx, KEEPER, &liquidate(CAROL, M1));
        assert!(out.reverted);
        assert_eq!(revert_reason(&out), FEE_FAULT);
    }
    assert_eq!(pos(&mut ctx, CAROL, M1), before, "nothing quarantined, nothing moved");
    fix(&mut ctx);
    let logs = ok(&mut ctx, KEEPER, &liquidate(CAROL, M1));
    assert_eq!(evs::<Liquidation>(&logs)[0].user, CAROL);
    assert_eq!(pos(&mut ctx, CAROL, M1).amount, 0);
}

/// **E test 9.** `save_position`'s assertion (only `quarantine_position` / `rearm_position` write
/// the flag) holds across a re-arm followed by a fill in the same block; on a HALTED market the
/// re-arm is accepted and nothing is judged until the resume.
#[test]
fn a_re_arm_keeps_the_invariants_and_is_accepted_on_a_halted_market() {
    let _lock = crate::trading::tests::lock_tripwire_counter();
    let _allow = crate::sweep_skip::allow_sweep_skip();
    let mut ctx = make_ctx();
    isolated_long(&mut ctx, CAROL, 10);
    arm_fault(&mut ctx);
    assert_eq!(quarantined_skips(&drain(&mut ctx)), vec![(CAROL, ISOLATED_KIND)]);
    fix(&mut ctx);
    // Re-armed, then a fill on the same position in the same block: no assertion trips.
    rearm(&mut ctx, CAROL, M1, ISOLATED_KIND);
    ok(&mut ctx, CAROL, &order_flags(M1, SELL, px(74), 1, IOC, RO));
    let p = pos(&mut ctx, CAROL, M1);
    assert_eq!((p.amount, p.liq_quarantined), (9, false));

    // Halted: the quarantine set again, the re-arm accepted, the drain judges nothing.
    storage::quarantine_position(&mut ctx, CAROL, M1).unwrap();
    let mut mk = storage::load_market(&mut ctx, M1).unwrap().unwrap();
    mk.status = crate::types::TRADING_STATUS_HALTED;
    storage::save_market(&mut ctx, &mk).unwrap();
    rearm(&mut ctx, CAROL, M1, ISOLATED_KIND);
    let before = pos(&mut ctx, CAROL, M1);
    let logs = drain(&mut ctx);
    assert!(evs::<Liquidation>(&logs).is_empty(), "no sweep runs on a halted market");
    assert_eq!(pos(&mut ctx, CAROL, M1), before);
    // Resumed: the next sweep judges it (below maintenance at the $75 mark).
    mk.status = crate::types::TRADING_STATUS_NORMAL;
    storage::save_market(&mut ctx, &mk).unwrap();
    let logs = drain(&mut ctx);
    assert_eq!(evs::<Liquidation>(&logs)[0].user, CAROL);
}

// ── v46 F: the rows of a faulting sweep (`docs/perpdex-v46-spec.md` §7.2 F tests 5 and 7) ─────

/// Every `SweepBacklog` row of `logs`, as `(marketId, moreRemaining, deferredLegs,
/// uncheckedPositions)`.
fn backlog(logs: &[Log]) -> Vec<(u64, bool, u8, u32)> {
    evs::<crate::interface::IPerpDex::SweepBacklog>(logs)
        .into_iter()
        .map(|b| (b.marketId, b.moreRemaining, b.deferredLegs, b.uncheckedPositions))
        .collect()
}

/// **F test 5 (C6).** The 4-fault cap stops a PUSH's sweep (the bit clear, no deferral of its
/// own): still ONE row, `moreRemaining = false`, and `uncheckedPositions = len − i − 1` — the
/// faulted candidate `i` (L4) was examined, the entries after it (L5 among them) were not.
#[test]
fn the_fault_cap_stop_reports_what_it_left_unchecked() {
    let _lock = crate::trading::tests::lock_tripwire_counter();
    let _allow = crate::sweep_skip::allow_sweep_skip();
    let mut ctx = make_ctx();
    for i in 1..=4 {
        isolated_long(&mut ctx, loser(i), 10);
    }
    isolated_long(&mut ctx, loser(5), 5);
    arm_fault(&mut ctx);
    let reg = storage::load_position_registry(&mut ctx, M1).unwrap();
    let i = reg.iter().position(|u| *u == loser(4)).unwrap();
    let unchecked = u32::try_from(reg.len() - i - 1).unwrap();
    assert!(reg[i + 1..].contains(&loser(5)));
    assert_eq!(deferred_of(&mut ctx, M1), 0);

    let logs = tick_at(&mut ctx, M1, MARK, 15);
    assert_eq!(quarantined_skips(&logs).len(), 4, "the cap");
    assert!(evs::<Liquidation>(&logs).is_empty());
    assert_eq!(backlog(&logs), vec![(M1, false, 0, unchecked)]);
    assert_eq!(deferred_of(&mut ctx, M1), 0, "the stop sets no deferral");
}

/// **F test 7 (N4).** A cross episode run by M3's drain closes the trigger leg, SKIPS the stale M2
/// leg — and then FAULTS on M1 (MAKER's fee). The attempt is reverted and its locals restored:
/// the skip it noted is gone, so the drain's row carries no bit 5. With the fault fixed, the same
/// episode completes past the skip, and the row carries it.
#[test]
fn a_reverted_episode_does_not_report_its_stale_skip() {
    use crate::interface::SWEEP_LEG_STALE_MARK;
    let _lock = crate::trading::tests::lock_tripwire_counter();
    let _allow = crate::sweep_skip::allow_sweep_skip();
    for faulting in [true, false] {
        let mut ctx = make_ctx();
        // ALICE (CROSSED): M3 the trigger, M2 the stale leg (the larger MM, so it comes before
        // M1 in the close order), M1 the faulting one. `E = $500 − $250` against `Σ MM = $475`.
        trade(&mut ctx, M3, ALICE, BOB, BUY, px(100), 1);
        trade(&mut ctx, M2, ALICE, CAROL, BUY, px(100), 20);
        trade(&mut ctx, M1, ALICE, BOB, BUY, px(100), 10);
        set_mark(&mut ctx, M2, px(100));
        ctx.block.timestamp = U256::from(100);
        set_mark(&mut ctx, M1, px(100));
        set_mark(&mut ctx, M3, px(100));
        arm_fault(&mut ctx);
        set_wallet(&mut ctx, ALICE, usd(500));
        if !faulting {
            fix(&mut ctx);
        }
        // The premise, asserted: the close order (D2, `cross_liquidation_spec::ep_close_order_*`)
        // is the trigger market, then the other cross legs by `MM_k` descending — so the stale M2
        // is reached, and skipped, BEFORE M1 faults. Were M1 first, the fault would revert the
        // attempt before any skip and the faulting branch's missing bit would prove nothing.
        let mut legs = Vec::new();
        crate::margin::view::cross_health(&mut ctx, ALICE, Some(&mut legs)).unwrap();
        let mm = |m: u64| legs.iter().find(|l| l.market_id == m).unwrap().mm;
        assert!(mm(M2) > mm(M1), "M2 before M1 in the close order: {legs:?}");
        storage::save_deferred_work(&mut ctx, M3, true).unwrap();
        let _ = JournalTr::take_logs(ctx.journal_mut());
        let logs = ok(&mut ctx, KEEPER, &drainDeferredWorkCall { marketId: M3 }.abi_encode());
        let rows = backlog(&logs);
        assert_eq!(rows.len(), 1, "faulting {faulting}");
        if faulting {
            assert_eq!(quarantined_skips(&logs), vec![(ALICE, CROSS_KIND)]);
            assert_eq!(rows[0].2 & SWEEP_LEG_STALE_MARK, 0, "the reverted skip is not reported");
        } else {
            assert!(quarantined_skips(&logs).is_empty());
            let closed: Vec<u64> = evs::<Liquidation>(&logs).iter().map(|l| l.marketId).collect();
            assert_eq!(closed, vec![M3, M1], "the trigger first; M2, before M1, skipped");
            assert_eq!(rows[0].2 & SWEEP_LEG_STALE_MARK, SWEEP_LEG_STALE_MARK);
        }
    }
}
