//! T4: a liquidation candidate whose attempt faults is SKIPPED (and, after its checkpoint opened,
//! QUARANTINED) — never the tick.
//!
//! The deterministic fault vehicle (no `fault-inject`): a fee-charging maker on the book with the
//! fee recipient unset (`storage::save_admin(ZERO)`). A candidate's apply writes first — its
//! funding settle, its cancel-all — and its book leg then reaches that maker, whose fee credit
//! refuses (`placeOrder: fee recipient not initialised`, `settlement::settle_maker_fill_registry`):
//! a fault AFTER writes. With the admin unset no oracle tick is accepted, so these tests set the
//! mark as a fixture and run the sweep through `drainDeferredWork` (permissionless), which runs the
//! same `run_deferred_sweeps` at the stored mark.
//!
//! Every test that provokes a skip holds `lock_tripwire_counter` + `allow_sweep_skip`.

use super::*;
use crate::interface::IPerpDex::{Liquidation, OrderCancelled, SweepItemSkipped};
use crate::sweep_skip::{last_perp_sweep_skip, MAX_APPLY_FAULTS_PER_SWEEP};

const BOB: Address = address!("b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0");
/// A fee-free maker.
const FREE: Address = address!("f4ee000000000000000000000000000000000000");
const FAULT: &str = "placeOrder: fee recipient not initialised";
/// ALICE's resting ask, far above the market (it must survive her rolled-back cancel-all).
const ASK: u64 = 12_000;

fn skips(logs: &[primitives::Log]) -> Vec<SweepItemSkipped> {
    decode_events::<SweepItemSkipped>(logs)
}

/// `(user, kind, quarantined, reason)` of each skip — for messages (the event has no `Debug`).
fn brief(s: &[SweepItemSkipped]) -> Vec<(Address, u8, bool, String)> {
    s.iter().map(|e| (e.user, e.kind, e.quarantined, e.reason.clone())).collect()
}

/// `drainDeferredWork` with the bit set first (a fixture: the drain's fast path skips a clean
/// market). Returns its logs.
fn drain_sweep(ctx: &mut TestCtx) -> Vec<primitives::Log> {
    storage::save_deferred_work(ctx, MARKET_ID, true).unwrap();
    let _ = JournalTr::take_logs(ctx.journal_mut());
    crate::risk::funding::run_drain_deferred_work(
        &drainDeferredWorkCall { marketId: MARKET_ID }.abi_encode(),
        ctx,
    )
    .unwrap();
    JournalTr::take_logs(ctx.journal_mut())
}

fn deferred_work(ctx: &mut TestCtx) -> u8 {
    storage::load_market(ctx, MARKET_ID).unwrap().unwrap().deferred_work
}

fn fund(ctx: &mut TestCtx, user: Address, maker_fee_ppm: i64) {
    storage::save_account(
        ctx,
        user,
        UserAccount {
            perp_wallet_balance: 1_000_000_000_000,
            maker_fee_ppm,
            ..UserAccount::default()
        },
        AccountUpdateReason::Adjustment,
    )
    .unwrap();
}

/// `losers` isolated 5x longs at $100 (registry order), then the book: FREE bids 5 @ $92, MAKER
/// (maker fee 0.1%) bids `fee_qty` @ $90 — both inside the default 10% band around the $85 mark.
/// Mark $85 (every loser below maintenance), the fee recipient unset. A loser of [`QTY`] fills
/// FREE's 5 and then reaches MAKER: it faults after writing; one of 5 stays on FREE.
fn world(losers: &[(Address, i64)], fee_qty: u64) -> TestCtx {
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    for &(u, qty) in losers {
        JournalTr::load_account(ctx.journal_mut(), u).unwrap();
        seed_position_account(
            &mut ctx,
            u,
            qty,
            -ENTRY_VALUE / QTY * qty,
            MARGIN / QTY * qty,
            5,
            USER_WALLET as i64,
        );
    }
    JournalTr::load_account(ctx.journal_mut(), FREE).unwrap();
    fund(&mut ctx, FREE, 0);
    fund(&mut ctx, MAKER, 1_000);
    place_order(&mut ctx, FREE, Side::Buy as u8, 9_200, 5);
    place_order(&mut ctx, MAKER, Side::Buy as u8, LONG_LIQ_PRICE, fee_qty);
    storage::save_mark_price(&mut ctx, MARKET_ID, 8_500).unwrap();
    storage::save_admin(&mut ctx, Address::ZERO).unwrap();
    storage::flush_account_snapshots(&mut ctx).unwrap();
    let _ = JournalTr::take_logs(ctx.journal_mut());
    ctx
}

fn quarantined(ctx: &mut TestCtx, user: Address) -> bool {
    storage::load_position(ctx, user, MARKET_ID).unwrap().liq_quarantined
}

/// **E2.** The victim's attempt fails after writing: it is rolled back, skipped and quarantined;
/// the drain is not reverted and a later candidate whose book leg stays on the fee-free maker is
/// still liquidated. Then the quarantine holds: no later sweep, no `liquidate()`; and it ends
/// with the position.
#[test]
fn an_isolated_candidate_that_fails_after_writing_is_skipped_and_quarantined() {
    let _lock = crate::trading::tests::lock_tripwire_counter();
    let _allow = crate::sweep_skip::allow_sweep_skip();
    let mut ctx = world(&[(ALICE, QTY), (BOB, 5)], 20);
    // ALICE's own resting order, which her cancel-all would have removed.
    place_order(&mut ctx, ALICE, Side::Sell as u8, ASK, 1);
    let _ = JournalTr::take_logs(ctx.journal_mut());
    let alice_before = position(&mut ctx, ALICE);
    let alice_wallet = storage::load_account(&mut ctx, ALICE).unwrap();
    let (skips_before, _, _) = last_perp_sweep_skip();

    let logs = drain_sweep(&mut ctx);
    let s = skips(&logs);
    assert_eq!(s.len(), 1, "exactly one skip: {:?}", brief(&s));
    assert_eq!(
        (s[0].user, s[0].marketId, s[0].itemId.0, s[0].kind, s[0].quarantined, s[0].reason.as_str()),
        (ALICE, MARKET_ID, [0u8; 32], 0, true, FAULT)
    );
    // Nothing of ALICE's attempt survives: no Liquidation, no cancel, her order still rests.
    assert!(decode_events::<Liquidation>(&logs).iter().all(|l| l.user != ALICE));
    assert!(decode_events::<OrderCancelled>(&logs).iter().all(|c| c.user != ALICE));
    assert_eq!(storage::load_ask_count(&mut ctx, MARKET_ID, ASK).unwrap(), 1);
    let mut want = alice_before.clone();
    want.liq_quarantined = true;
    assert_eq!(position(&mut ctx, ALICE), want, "only the flag moved");
    assert_eq!(storage::load_account(&mut ctx, ALICE).unwrap(), alice_wallet);
    // BOB, later in the registry, closed on FREE's bid.
    assert_eq!(position(&mut ctx, BOB).amount, 0, "the later candidate is still liquidated");
    assert_eq!(decode_events::<Liquidation>(&logs).len(), 1);
    assert_eq!(deferred_work(&mut ctx), 0, "a skip reports no deferral");
    assert_eq!(last_perp_sweep_skip(), (skips_before + 1, 0, MARKET_ID));

    // The next sweep passes the quarantined position over: no skip, no liquidation, no deferral.
    let logs = drain_sweep(&mut ctx);
    assert!(skips(&logs).is_empty() && decode_events::<Liquidation>(&logs).is_empty());
    assert_eq!(deferred_work(&mut ctx), 0);
    assert_eq!(last_perp_sweep_skip().0, skips_before + 1);

    // A keeper's liquidate() is refused, write-clean.
    let (trips_before, _) = crate::call::last_perp_write_then_revert();
    let writes = ctx.perp_write_count();
    let out = run_perp_dex_call(
        &liquidateCall { user: ALICE, marketId: MARKET_ID }.abi_encode(),
        30_000_000,
        KEEPER,
        U256::ZERO,
        false,
        &mut ctx,
    )
    .unwrap();
    assert!(out.reverted);
    assert_eq!(
        <alloy_sol_types::Revert as alloy_sol_types::SolError>::abi_decode(&out.bytes).unwrap().reason,
        crate::risk::LIQUIDATE_POSITION_QUARANTINED_REJECT
    );
    assert_eq!(ctx.perp_write_count(), writes, "the refusal wrote");
    assert_eq!(crate::call::last_perp_write_then_revert().0, trips_before);

    // ALICE closes it herself, reduce-only (the fee recipient restored): the quarantine ends with
    // the position's life.
    storage::save_admin(&mut ctx, ADMIN).unwrap();
    // Oracle-only price pushes (v44 V2b): the admin is this fixture's oracle too.
    storage::save_oracle(&mut ctx, ADMIN).unwrap();
    let close = placeOrderCall {
        marketId: MARKET_ID,
        side: Side::Sell as u8,
        price: 0,
        quantity: QTY as u64,
        orderType: 1,
        tif: 0,
        clientOrderId: FixedBytes::default(),
        flags: 1,
    }
    .abi_encode();
    run_place_order(&close, ALICE, &mut ctx).unwrap();
    let p = position(&mut ctx, ALICE);
    assert_eq!((p.amount, p.liq_quarantined), (0, false), "closed, and the flag with it");
}

/// **A2.** A SHARED fault — the one fee-charging maker every candidate's book leg reaches —
/// quarantines at most `MAX_APPLY_FAULTS_PER_SWEEP` (4) candidates per sweep: the sweep stops
/// there, the rest are untouched (no flag, no write), and no deferral is reported for the stop.
#[test]
fn a_shared_fault_quarantines_at_most_four_candidates_per_sweep() {
    let _lock = crate::trading::tests::lock_tripwire_counter();
    let _allow = crate::sweep_skip::allow_sweep_skip();
    let losers: Vec<(Address, i64)> =
        (1..=6u8).map(|i| (Address::from([0x50 + i; 20]), QTY)).collect();
    let mut ctx = world(&losers, 100);
    let before: Vec<PerpPosition> = losers.iter().map(|&(u, _)| position(&mut ctx, u)).collect();
    assert_eq!(MAX_APPLY_FAULTS_PER_SWEEP, 4);

    let logs = drain_sweep(&mut ctx);
    let s = skips(&logs);
    assert_eq!(
        s.iter().map(|e| (e.user, e.quarantined)).collect::<Vec<_>>(),
        losers[..4].iter().map(|&(u, _)| (u, true)).collect::<Vec<_>>(),
        "the first four in registry order"
    );
    for (i, &(u, _)) in losers.iter().enumerate() {
        let mut want = before[i].clone();
        want.liq_quarantined = i < 4;
        assert_eq!(position(&mut ctx, u), want, "candidate {i}");
    }
    assert!(decode_events::<Liquidation>(&logs).is_empty());
    assert_eq!(deferred_work(&mut ctx), 0, "the fault cap reports no deferral");

    // The next sweep tries the two left (the four are passed over at no cost) and quarantines them.
    let logs = drain_sweep(&mut ctx);
    assert_eq!(
        skips(&logs).iter().map(|e| e.user).collect::<Vec<_>>(),
        losers[4..].iter().map(|&(u, _)| u).collect::<Vec<_>>()
    );
    assert!(losers.iter().all(|&(u, _)| quarantined(&mut ctx, u)));
    // And then nothing is left to try.
    assert!(skips(&drain_sweep(&mut ctx)).is_empty());
}

/// **A3.** A fault BEFORE the candidate's checkpoint — here a corrupt SHARED blob the isolated
/// check reads (the market's `FundingState`) — skips every candidate that reaches it WITHOUT a
/// flag, a budget charge or a deferral, re-reported every pass, with at most
/// `MAX_PRECHECK_SKIP_EVENTS_PER_SWEEP` (4) events per sweep (the rest counted node-locally only),
/// and it never counts toward the apply cap.
#[test]
fn a_pre_checkpoint_fault_skips_without_quarantine_and_caps_its_events() {
    let _lock = crate::trading::tests::lock_tripwire_counter();
    let _allow = crate::sweep_skip::allow_sweep_skip();
    let losers: Vec<(Address, i64)> =
        (1..=6u8).map(|i| (Address::from([0x60 + i; 20]), QTY)).collect();
    let mut ctx = world(&losers, 100);
    storage::save_admin(&mut ctx, ADMIN).unwrap();
    // Oracle-only price pushes (v44 V2b): the admin is this fixture's oracle too.
    storage::save_oracle(&mut ctx, ADMIN).unwrap();
    ctx.perp_store(perp_core::keys::funding_state_key(MARKET_ID), vec![0xc1]);
    let before: Vec<PerpPosition> = losers.iter().map(|&(u, _)| position(&mut ctx, u)).collect();

    for pass in 0..2 {
        let (n0, _, _) = last_perp_sweep_skip();
        let logs = drain_sweep(&mut ctx);
        let s = skips(&logs);
        assert_eq!(s.len(), 4, "pass {pass}: the pre-checkpoint events are capped: {:?}", brief(&s));
        for (e, &(u, _)) in s.iter().zip(&losers) {
            assert_eq!((e.user, e.kind, e.quarantined), (u, 0, false), "pass {pass}");
            assert!(e.reason.contains("decode"), "pass {pass}: {}", e.reason);
        }
        assert_eq!(last_perp_sweep_skip().0, n0 + 6, "pass {pass}: every skip is counted");
        for (i, &(u, _)) in losers.iter().enumerate() {
            assert_eq!(position(&mut ctx, u), before[i], "pass {pass}: candidate {i} untouched");
        }
        assert_eq!(deferred_work(&mut ctx), 0, "pass {pass}: no deferral");
    }
}

/// **E4.** A quarantined candidate costs NO budget, opens no checkpoint and reports no deferral —
/// passed over in the probe, before the budget check. The absorbing short is seeded FIRST here, so
/// a quarantined loser can be the registry's LAST entry: after the 50 liquidations that spend the
/// budget, nothing live is left, so nothing is deferred (a live candidate there would be the
/// conservative `Stop` deferral).
#[test]
fn a_quarantined_candidate_costs_no_budget_no_checkpoint_and_no_deferral() {
    for quarantined_at in [0usize, 50] {
        let mut ctx = make_ctx();
        setup_market(&mut ctx);
        seed_absorbing_short(&mut ctx, 51);
        let users: Vec<Address> = (1..=51u8)
            .map(|i| {
                let u = Address::from([i; 20]);
                seed_position_account(&mut ctx, u, QTY, -ENTRY_VALUE, MARGIN, 5, 0);
                u
            })
            .collect();
        storage::quarantine_position(&mut ctx, users[quarantined_at], MARKET_ID).unwrap();
        let _ = JournalTr::take_logs(ctx.journal_mut());

        super::liquidation_cap::oracle_update_at(&mut ctx, 8_500, 31);
        for (i, &u) in users.iter().enumerate() {
            assert_eq!(
                position(&mut ctx, u).amount != 0,
                i == quarantined_at,
                "quarantined at {quarantined_at}: user {i}"
            );
        }
        assert!(quarantined(&mut ctx, users[quarantined_at]));
        assert_eq!(deferred_work(&mut ctx), 0, "quarantined at {quarantined_at}");
    }
}

/// **E6.** `settle_skip_locals` restores the ADL budget, the deferral and the stale-mark note
/// (v46 F, spec N4) and charges `max(1, spent)` steps.
#[test]
fn settle_skip_locals_restores_and_charges() {
    use crate::risk::liquidation::{settle_skip_locals, SweepLocals};
    let before = SweepLocals { budget: 5, adl_budget: 128, deferred: false, stale_passed: false };
    // A cross episode that had spent 3 steps and 28 ADL fills, set the deferral and skipped a
    // stale leg.
    let (mut budget, mut adl, mut deferred, mut stale) = (2, 100, true, true);
    assert_eq!(settle_skip_locals(before, &mut budget, &mut adl, &mut deferred, &mut stale), 3);
    assert_eq!((budget, adl, deferred, stale), (2, 128, false, false));
    // An isolated attempt (its step is charged only on success): spent 0, charged 1.
    let (mut budget, mut adl, mut deferred, mut stale) = (5, 90, true, false);
    assert_eq!(settle_skip_locals(before, &mut budget, &mut adl, &mut deferred, &mut stale), 0);
    assert_eq!((budget, adl, deferred, stale), (4, 128, false, false));
    // A deferral and a stale note set BEFORE the attempt stay set.
    let before = SweepLocals { budget: 1, adl_budget: 7, deferred: true, stale_passed: true };
    let (mut budget, mut adl, mut deferred, mut stale) = (1, 0, true, true);
    assert_eq!(settle_skip_locals(before, &mut budget, &mut adl, &mut deferred, &mut stale), 0);
    assert_eq!((budget, adl, deferred, stale), (0, 7, true, true));
}

/// Fault sweep (`fault-inject`) of the Q6 maker-capped tick with a CLEARANCE FEE (the testnet 5000
/// bps of the close credit): the
/// book leg stops on the distinct-maker cap and sets the deferral, and the fee charge then writes
/// — so a fault there is a skip whose attempt had set `deferred`, and the skip must restore it
/// (amendment A10: with a zero fee no write follows the deferral, and the restore would go
/// unexercised). Every skip is checked exactly against its forced-skip reference.
#[cfg(feature = "fault-inject")]
#[test]
fn fault_sweep_a_maker_capped_tick() {
    use crate::tests::fault_sweep::{maybe_sweep, Sweeping};
    let mut ctx = make_ctx();
    super::liquidation_cap::maker_capped_fixture(&mut ctx, 130, 130);
    let mut market = storage::load_market(&mut ctx, MARKET_ID).unwrap().unwrap();
    market.liquidation_fee_rate_bps = 5_000;
    storage::save_market(&mut ctx, &market).unwrap();
    advance_block_to(&mut ctx, 31);
    let _ = JournalTr::take_logs(ctx.journal_mut());
    let tick = updateIndexPriceCall { marketId: MARKET_ID, indexPrice: LONG_LIQ_PRICE, timestamp: 31 }
        .abi_encode();

    let _lock = crate::trading::tests::lock_tripwire_counter();
    let sweeping = Sweeping::start(1);
    maybe_sweep(&ctx, ADMIN, &tick, 30_000_000);
    let s = sweeping.finish();
    println!("fault sweep maker-capped tick: {s:?}");
    assert!(s.absorbed.liquidation_skip > 0, "{s:?}");
    assert_eq!(s.absorbed.liquidation_skip, s.fatal_in_item.liquidation, "{s:?}");
    assert!(s.deferred_restores > 0, "no skip exercised the deferral restore: {s:?}");
}

/// Fault sweep (`fault-inject`) of an ADL-BUDGET-BOUND tick (spec I.7): 14 underwater longs whose
/// counterparties hold one unit each, so every liquidation costs `QTY` ADL fills and the shared
/// 128-fill budget runs out at the 13th — and still would with any one candidate skipped (13 ×
/// `QTY` > 128). A skipped candidate that had spent ADL fills must give them back to the sweep: a
/// skip that kept them spent would starve the LAST candidate, and the trial's state would part from
/// its forced-skip reference (which skips before spending any). The other sweeps restore ADL fills
/// too (`adl_restores`), but in none of them does the budget bind after the skip, so they cannot
/// tell a missing restore from a correct one.
///
/// About 1,460 hooked writes, each faulted twice, and a forced-skip reference per skip: ~9 s in a
/// release build, ~2 min in a debug one — so it runs in release (`--release --features
/// fault-inject`, and the full sweep) and is ignored in a debug build.
#[cfg(feature = "fault-inject")]
#[test]
#[cfg_attr(debug_assertions, ignore = "~2 min in a debug build; runs with --release")]
fn fault_sweep_an_adl_budget_bound_tick() {
    use crate::interface::IPerpDex::Adl;
    use crate::tests::fault_sweep::{maybe_sweep, Sweeping};
    let world = || {
        let mut ctx = make_ctx();
        setup_market(&mut ctx);
        let users = super::liquidation_cap::seed_underwater_longs_fragmented(&mut ctx, 14);
        advance_block_to(&mut ctx, 31);
        let _ = JournalTr::take_logs(ctx.journal_mut());
        (ctx, users)
    };
    let tick = updateIndexPriceCall { marketId: MARKET_ID, indexPrice: 8_500, timestamp: 31 }
        .abi_encode();

    // The premise, on the un-faulted tick: the ADL budget is what stops it, with a candidate
    // still open and the deferral reported.
    {
        let (mut ctx, users) = world();
        let out = run_perp_dex_call(&tick, 30_000_000, ADMIN, U256::ZERO, false, &mut ctx).unwrap();
        assert!(!out.reverted);
        let logs = JournalTr::take_logs(ctx.journal_mut());
        assert_eq!(
            decode_events::<Adl>(&logs).len(),
            128, // `ADL_BUDGET_PER_UPDATE`
            "the premise: the tick spends the whole ADL budget"
        );
        assert!(super::liquidation_cap::still_open(&mut ctx, &users) > 0, "the premise: a backlog");
        assert_eq!(deferred_work(&mut ctx), 1);
    }

    let (ctx, _) = world();
    let _lock = crate::trading::tests::lock_tripwire_counter();
    let sweeping = Sweeping::start(1);
    maybe_sweep(&ctx, ADMIN, &tick, 30_000_000);
    let s = sweeping.finish();
    println!("fault sweep ADL-budget-bound tick: {s:?}");
    assert!(s.absorbed.liquidation_skip > 0, "{s:?}");
    assert_eq!(s.absorbed.liquidation_skip, s.fatal_in_item.liquidation, "{s:?}");
    assert!(s.adl_restores > 0, "no skip exercised the ADL-budget restore: {s:?}");
}


/// The T2 floor / cap liquidation vehicles (`risk::liquidation`'s APPLY in
/// `SiloOverflow::Liquidation` mode), each ready for a drain: ALICE's isolated long of 10 owing
/// `1e19` at index `1e20` (FLOOR — `M` below `−(2^63 − 1)`) on an empty book, with a fund of 0 or
/// of `1e18`, or into MAKER's bid at $100; and the CAP short of the D5-d test (`M = i64::MAX +
/// 900`, mark `9_223_372_036_854`) closed into MAKER's ask with a 125 bps fee.
#[cfg(feature = "fault-inject")]
fn silo_floor_and_cap_worlds() -> Vec<(&'static str, TestCtx)> {
    const INDEX: i128 = 100_000_000_000_000_000_000;
    let mut worlds = vec![];
    for (name, fund, maker_bid) in [
        ("floor, fund 0", 0i128, false),
        ("floor, fund 1e18", 1_000_000_000_000_000_000, false),
        ("floor, into a bid", 0, true),
    ] {
        let mut ctx = make_ctx();
        setup_market(&mut ctx);
        save_position(&mut ctx, QTY, -ENTRY_VALUE);
        if maker_bid {
            place_maker_order(&mut ctx, Side::Buy as u8, ENTRY_PRICE, QTY as u64);
        }
        set_funding_index(&mut ctx, INDEX);
        storage::save_insurance_fund(&mut ctx, fund).unwrap();
        worlds.push((name, ctx));
    }
    const MARK: u64 = 9_223_372_036_854;
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    let mut market = storage::load_market(&mut ctx, MARKET_ID).unwrap().unwrap();
    market.price_decimals = 0;
    market.max_price = MARK;
    market.max_quantity = 1;
    market.liquidation_fee_rate_bps = 5_000;
    storage::save_market(&mut ctx, &market).unwrap();
    storage::save_mark_price(&mut ctx, MARKET_ID, MARK).unwrap();
    storage::save_account(
        &mut ctx,
        MAKER,
        UserAccount { perp_wallet_balance: i128::from(i64::MAX), ..UserAccount::default() },
        AccountUpdateReason::Adjustment,
    )
    .unwrap();
    try_place_order(&mut ctx, MAKER, Side::Sell as u8, MARK, 1).expect("MAKER's ask rests");
    storage::save_position(
        &mut ctx,
        ALICE,
        MARKET_ID,
        &PerpPosition {
            amount: -1,
            v_quote_balance: 1_000_000,
            margin: i64::MAX - 100,
            leverage: 1,
            last_funding_index: 0,
            ..crate::margin::margin_type::never_set_position()
        },
        AccountUpdateReason::Adjustment,
    )
    .unwrap();
    set_funding_index(&mut ctx, 1_000);
    worlds.push(("cap, closed with a fee", ctx));
    for (_, ctx) in &mut worlds {
        storage::save_deferred_work(ctx, MARKET_ID, true).unwrap();
        let _ = JournalTr::take_logs(ctx.journal_mut());
    }
    worlds
}

/// Fault sweep (`fault-inject`) of the T2 floor / cap liquidation APPLY through the drain's system
/// loop ([`silo_floor_and_cap_worlds`]). Its new writes — the floor's insurance-fund absorption
/// between `FundingSettled` and the group header (in `u64` pieces), and the cap's spill onto the
/// owner's wallet after `save_position` — sit inside the candidate's checkpoint like every other
/// write of its attempt: every hooked write faulted must be an EXACT skip (checked against the
/// forced-skip reference). The premise, on an un-faulted drain: each vehicle really reaches the
/// floor's fund rows or the cap's spill.
#[cfg(feature = "fault-inject")]
#[test]
fn fault_sweep_the_silo_floor_and_cap_liquidations() {
    use crate::interface::IPerpDex::{FundingSettled, InsuranceFundChanged, InsuranceFundDepleted};
    use crate::tests::fault_sweep::{maybe_sweep, Sweeping};
    let drain = drainDeferredWorkCall { marketId: MARKET_ID }.abi_encode();
    for (name, mut ctx) in silo_floor_and_cap_worlds() {
        let w0 = storage::load_account(&mut ctx, ALICE).unwrap().perp_wallet_balance;
        let out = run_perp_dex_call(&drain, 30_000_000, KEEPER, U256::ZERO, false, &mut ctx)
            .unwrap();
        assert!(!out.reverted, "{name}");
        let logs = JournalTr::take_logs(ctx.journal_mut());
        assert_eq!(decode_events::<FundingSettled>(&logs).len(), 1, "{name}: settled");
        assert!(decode_events::<Liquidation>(&logs).len() <= 1, "{name}");
        assert!(skips(&logs).is_empty(), "{name}: the un-faulted drain skips nothing");
        if name.starts_with("floor") {
            let fund_rows = decode_events::<InsuranceFundChanged>(&logs).len()
                + decode_events::<InsuranceFundDepleted>(&logs).len();
            assert!(fund_rows > 0, "{name}: the floor's absorption");
        } else {
            // The fee is half the exact close credit `1_776_707`, the spill included (O17, H4 —
            // `a_capped_silo_closed_by_its_liquidation_is_charged_on_the_exact_close_credit`).
            let w = storage::load_account(&mut ctx, ALICE).unwrap().perp_wallet_balance;
            assert_eq!(w, w0 + 888_354, "{name}: the spill and the close credit, less the fee");
            assert_eq!(position(&mut ctx, ALICE).amount, 0, "{name}: closed");
        }
    }

    let _lock = crate::trading::tests::lock_tripwire_counter();
    for (name, ctx) in silo_floor_and_cap_worlds() {
        let sweeping = Sweeping::start(1);
        maybe_sweep(&ctx, KEEPER, &drain, 30_000_000);
        let s = sweeping.finish();
        println!("fault sweep {name}: {s:?}");
        assert!(s.absorbed.liquidation_skip > 0, "{name}: {s:?}");
        assert_eq!(s.absorbed.liquidation_skip, s.fatal_in_item.liquidation, "{name}: {s:?}");
    }
}

// ── ADL passes over quarantined holders (T4 E7) ──────────────────────────────────────────────────

/// ALICE an isolated long of 10 underwater at $85 with an empty book (her rest goes to ADL), and
/// two profitable shorts of 10: W_HI at 10x (ranks first), W_LO at 5x.
fn adl_world() -> (TestCtx, Address, Address) {
    let (w_hi, w_lo) = (Address::from([0xA1; 20]), Address::from([0xA2; 20]));
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    seed_position_account(&mut ctx, ALICE, QTY, -ENTRY_VALUE, MARGIN, 5, 0);
    seed_position_account(&mut ctx, w_hi, -QTY, ENTRY_VALUE, MARGIN / 2, 10, 0);
    seed_position_account(&mut ctx, w_lo, -QTY, ENTRY_VALUE, MARGIN, 5, 0);
    let _ = JournalTr::take_logs(ctx.journal_mut());
    (ctx, w_hi, w_lo)
}

/// **F.** A quarantined holder is not an ADL counterparty: with the highest-ranked winner
/// quarantined the fills go to the next one in rank order, and the quarantined position is left
/// exactly as it was.
#[test]
fn adl_passes_over_quarantined_holders() {
    use crate::interface::IPerpDex::Adl;
    // Control: W_HI ranks first and takes the whole residual.
    let (mut ctx, w_hi, w_lo) = adl_world();
    super::liquidation_cap::oracle_update_at(&mut ctx, 8_500, 31);
    let logs = JournalTr::take_logs(ctx.journal_mut());
    let adl: Vec<Address> = decode_events::<Adl>(&logs).iter().map(|a| a.adlUser).collect();
    assert_eq!(adl, vec![w_hi], "the premise: W_HI ranks first");

    let (mut ctx, w_hi, w_lo2) = adl_world();
    assert_eq!(w_lo, w_lo2);
    storage::quarantine_position(&mut ctx, w_hi, MARKET_ID).unwrap();
    let hi_before = position(&mut ctx, w_hi);
    super::liquidation_cap::oracle_update_at(&mut ctx, 8_500, 31);
    let logs = JournalTr::take_logs(ctx.journal_mut());
    let adl: Vec<Address> = decode_events::<Adl>(&logs).iter().map(|a| a.adlUser).collect();
    assert_eq!(adl, vec![w_lo], "the fills went to the next holder");
    assert_eq!(position(&mut ctx, w_hi), hi_before, "the quarantined holder is untouched");
    assert_eq!(position(&mut ctx, ALICE).amount, 0);
}
