//! SIDE-1: changing `priceUpdateInterval` (P) or `fundingInterval` (F) through `updateMarket` while
//! a funding epoch runs.
//!
//! The premium slots are the multiples of the P in force when each is filled (an ABSOLUTE grid,
//! `PremiumIndexAccumulator::fill_slots_until`), so a P change takes effect from the epoch's last
//! filled slot and every accepted push lands its own sample; the boundary push fills every grid
//! slot strictly before `nextFundingTime`. Every number here is worked by hand; the "before" values
//! in the docs are what the engine did before the fix (umi `8203854e`).
//!
//! The world (`premium_world`): `setup_market` (P 15, F 0, interest 0) on the EWMA basis, a fixed
//! book 10_029 / 10_031 and a last trade at 10_030, so the mark sits at 10_030 while the EWMA basis
//! has not moved far and the premium index of a push is `(10_030 − index) · 10^6 / index` — read
//! back from each `MarkPriceUpdated` rather than assumed.

use super::*;
use crate::interface::IPerpDex::{updateMarketCall, FundingRateComputed, MarkPriceUpdated};
use alloy_sol_types::SolError;

const GAS: u64 = 10_000_000;

/// The fixture market's `updateMarket` with `(priceUpdateInterval, fundingInterval, interestRate)`
/// replaced, everything else as `setup_market` stored it.
fn update_input(p: u64, f: u64, interest: i64) -> Vec<u8> {
    updateMarketCall {
        marketId: MARKET_ID,
        tickSize: 1,
        stepSize: 1,
        minQuantity: 1,
        maxQuantity: 1_000_000,
        maxPrice: 1_000_000,
        priceUpdateInterval: p,
        fundingInterval: f,
        interestRate: interest,
        liquidationFeeRateBps: 0,
        priceBandBps: 0,
    }
    .abi_encode()
}

/// `updateMarket(p, f, interest)` as ADMIN through the call shell, asserted accepted; returns how
/// many perp writes it made.
fn update_market(ctx: &mut TestCtx, p: u64, f: u64, interest: i64) -> u64 {
    let writes = ctx.perp_write_count();
    let out =
        run_perp_dex_call(&update_input(p, f, interest), GAS, ADMIN, U256::ZERO, false, ctx).unwrap();
    assert!(
        !out.reverted,
        "updateMarket({p}, {f}, {interest}) reverted: {:?}",
        alloy_sol_types::Revert::abi_decode(&out.bytes).map(|r| r.reason)
    );
    let _ = JournalTr::take_logs(ctx.journal_mut());
    ctx.perp_write_count() - writes
}

/// `updateIndexPrice(index)` stamped `ts`, at block time `ts`, asserted accepted and published:
/// its `MarkPriceUpdated` and any `FundingRateComputed`.
fn push(ctx: &mut TestCtx, ts: u64, index: u64) -> (MarkPriceUpdated, Vec<FundingRateComputed>) {
    let (e, f) = push_opt(ctx, ts, index);
    (e.unwrap_or_else(|| panic!("push {ts}: no price event (a stale window?)")), f)
}

/// [`push`] that may be a stale window (no event).
fn push_opt(
    ctx: &mut TestCtx,
    ts: u64,
    index: u64,
) -> (Option<MarkPriceUpdated>, Vec<FundingRateComputed>) {
    advance_block_to(ctx, ts);
    let _ = JournalTr::take_logs(ctx.journal_mut());
    let out = run_perp_dex_call(
        &updateIndexPriceCall { marketId: MARKET_ID, indexPrice: index, timestamp: ts }.abi_encode(),
        GAS,
        ADMIN,
        U256::ZERO,
        false,
        ctx,
    )
    .unwrap();
    assert!(
        !out.reverted,
        "push {ts} reverted: {:?}",
        alloy_sol_types::Revert::abi_decode(&out.bytes).map(|r| r.reason)
    );
    let logs = JournalTr::take_logs(ctx.journal_mut());
    let mut events = mark_price_events(&logs);
    assert!(events.len() <= 1, "push {ts}: one price event at most");
    (events.pop(), decode_events::<FundingRateComputed>(&logs))
}

/// The premium index a push sampled, from its event: `(mark − index) · 10^6 / index`.
fn pi_of(e: &MarkPriceUpdated) -> i128 {
    (i128::from(e.markPrice) - i128::from(e.indexPrice)) * 1_000_000 / i128::from(e.indexPrice)
}

/// The accumulator as `(weighted_sum, sample_count, epoch_start_ts, last_pi, last_sample_ts)`.
fn acc(ctx: &mut TestCtx) -> (i128, u64, u64, i128, u64) {
    let a = storage::load_premium_accumulator(ctx, MARKET_ID).unwrap();
    (a.weighted_sum, a.sample_count, a.epoch_start_ts, a.last_pi, a.last_sample_ts)
}

/// The settlement a push published: `(fundingRate, avgPremiumIndex, sampleCount, timestamp)`.
fn settled(f: &[FundingRateComputed]) -> Option<(i64, i128, u64, u64)> {
    assert!(f.len() <= 1, "one settlement per push at most");
    f.first().map(|f| (f.fundingRate, f.avgPremiumIndex, f.sampleCount, f.timestamp))
}

/// `setup_market` on the EWMA basis with a fixed book (10_029 / 10_031) and last trade (10_030).
fn premium_world() -> TestCtx {
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    let mut m = storage::load_market(&mut ctx, MARKET_ID).unwrap().unwrap();
    m.basis_mode = crate::types::BASIS_MODE_EWMA;
    storage::save_market(&mut ctx, &m).unwrap();
    storage::save_best_bid(&mut ctx, MARKET_ID, 10_029).unwrap();
    storage::save_best_ask(&mut ctx, MARKET_ID, 10_031).unwrap();
    storage::save_last_traded_price(&mut ctx, MARKET_ID, 10_030).unwrap();
    ctx
}

/// [`premium_world`] with funding on (P 15, F 60) and the epoch started by a push at 1515
/// (PI 3_000, `nextFundingTime` 1575) — the epoch's first slot is OFF the 10 s grid.
fn epoch_at_1515() -> TestCtx {
    let mut ctx = premium_world();
    assert_eq!(update_market(&mut ctx, 15, 60, 0), 1, "funding on, on a clean clock: the Market");
    let (e, f) = push(&mut ctx, 1_515, 10_000);
    assert_eq!((pi_of(&e), e.nextFundingTime, settled(&f)), (3_000, 1_575, None));
    assert_eq!(acc(&mut ctx), (3_000, 1, 1_515, 3_000, 1_515));
    ctx
}

/// T-E1, the audit's engine probe. `priceUpdateInterval` cut 15 → 10 with the epoch's first slot at
/// 1515: every push on the new grid lands its own sample, so the accumulator and the PREDICTED rate
/// follow the premium, and the boundary push forward-fills 1570 — the last 10 s slot before
/// `nextFundingTime` 1575 — at weight 7:
///
/// ```text
/// slots  1515 3_000 w1 | 1520 3_000 (fwd) w2 | 1530 1_998 w3 | 1540 3_003 w4 | 1550 998 w5
///        1560 3_006 w6 | 1570 3_006 (fwd, at the boundary) w7
/// Σ = 71_074, Σw = 28 → avg 2_538 → rate = 2_538 + clamp(0 − 2_538, ±500) = 2_038
/// ```
///
/// Before: the slots walked 1525, 1535, … (`1515 + k · 10`), no push ever landed, the accumulator
/// went (9_000, 2) → (18_000, 3) → (30_000, 4) → (45_000, 5) at the stale 3_000, the predicted rate
/// stayed 2_500, and the boundary settled `(2_500, 3_000, 6)` — none of the real premia counted.
#[test]
fn side1_a_price_interval_cut_mid_epoch_keeps_sampling() {
    let mut ctx = epoch_at_1515();
    assert_eq!(update_market(&mut ctx, 10, 60, 0), 1, "a P-only change writes the Market alone");
    // (window, index, its PI, accumulator after, predicted rate)
    for (ts, index, pi, after, predicted) in [
        (1_530u64, 10_010u64, 1_998i128, (14_994i128, 3u64, 1_515u64, 1_998i128, 1_530u64), 1_999i64),
        (1_540, 9_990, 3_003, (27_006, 4, 1_515, 3_003, 1_540), 2_200),
        (1_550, 10_020, 998, (31_996, 5, 1_515, 998, 1_550), 1_633),
        (1_560, 9_980, 3_006, (50_032, 6, 1_515, 3_006, 1_560), 1_882),
    ] {
        let (e, f) = push(&mut ctx, ts, index);
        assert_eq!(pi_of(&e), pi, "push {ts}");
        assert_eq!(settled(&f), None);
        assert_eq!(acc(&mut ctx), after, "push {ts} lands its own slot");
        assert_eq!(e.fundingRate, predicted, "push {ts}: the predicted rate follows the samples");
        assert_eq!(e.nextFundingTime, 1_575);
    }
    let (e, f) = push(&mut ctx, 1_580, 10_000);
    assert_eq!(settled(&f), Some((2_038, 2_538, 7, 1_580)), "1570 is the epoch's 7th slot");
    let funding = storage::load_funding_state(&mut ctx, MARKET_ID).unwrap();
    assert_eq!((funding.last_funding_rate, funding.cumulative_funding_index), (2_038, 10_030 * 2_038));
    assert_eq!(pi_of(&e), 3_000);
    // The next boundary, 1575 + 60 = 1635, is rounded UP onto the 10 s grid (S1): 1640, so the
    // next epoch starts at 1640 − 60 = 1580, this push's own window.
    assert_eq!(e.nextFundingTime, 1_640);
    assert_eq!(acc(&mut ctx), (3_000, 1, 1_580, 3_000, 1_580));
}

/// S1, the rollover snap: after a P change leaves the funding phase off the new grid, only the
/// TRANSITIONAL epoch (the one running at the change) settles late — at the first window after its
/// off-grid boundary; every later boundary is on the new grid and settles exactly at the published
/// `nextFundingTime`. A push every second from 1516 to 2400, epoch started at 1515 (boundary 1575):
///
/// ```text
/// P 10: settles 1580, 1640, 1700, …  nextFundingTime after each: 1640, 1700, 1760, …
/// P 20: settles 1580, 1640, 1700, …  (1635 rounds up to 1640)
/// P 60: settles 1620, 1680, 1740, …  (1635 rounds up to 1680)
/// ```
///
/// Before (no snap), every later epoch settled `P − phase` seconds behind its published boundary,
/// for good: at P 60 the published 1635, 1695, 1755, … settled at 1680, 1740, 1800, … — 45 s late,
/// every epoch (5 s at P 10 and P 20).
#[test]
fn side1_every_epoch_after_a_price_interval_change_settles_on_its_boundary() {
    for (p, first_settle, next_after) in [(10u64, 1_580u64, 1_640u64), (20, 1_580, 1_640), (60, 1_620, 1_680)]
    {
        let mut ctx = epoch_at_1515();
        assert_eq!(update_market(&mut ctx, p, 60, 0), 1);
        // (settlement window, nextFundingTime published by that push)
        let mut rows = Vec::new();
        for ts in 1_516..2_400u64 {
            let (e, f) = push_opt(&mut ctx, ts, 10_000);
            if let Some((_, _, _, at)) = settled(&f) {
                rows.push((at, e.expect("a settling push publishes").nextFundingTime));
            }
        }
        assert_eq!(rows[0], (first_settle, next_after), "P {p}: the transitional epoch");
        assert!(rows.len() >= 10, "P {p}: {rows:?}");
        for w in rows.windows(2) {
            let ((_, published), (at, next)) = (w[0], w[1]);
            assert_eq!(at, published, "P {p}: settled exactly at the published boundary: {rows:?}");
            assert_eq!((next % p, next - at), (0, 60), "P {p}: on the grid, one interval on");
        }
    }
}

/// S11's vehicle, on the engine: `priceUpdateInterval` changed and RESTORED with no push in between
/// (15 → 10 → 15) changes nothing. The grid applies when a slot is FILLED, so an interval no push
/// saw never reaches the accumulator: the epoch holds 1515, 1530, 1545 and 1560 — 1515 once — and
/// settles them at 1575 exactly as without the two calls. (A mirror that re-anchored the last slot
/// at each change instead — 1515 down to 1510 on the 10 s grid, then to 1500 on the 15 s one — would
/// fill 1515 a second time at the next push.)
#[test]
fn a_price_interval_changed_and_restored_between_two_pushes_changes_nothing() {
    let run = |toggle: bool| {
        let mut ctx = epoch_at_1515();
        if toggle {
            assert_eq!(update_market(&mut ctx, 10, 60, 0), 1);
            assert_eq!(update_market(&mut ctx, 15, 60, 0), 1);
        }
        let mut seen = Vec::new();
        for (ts, index) in
            [(1_530u64, 10_010u64), (1_545, 9_990), (1_560, 10_020), (1_575, 10_000), (1_590, 10_005)]
        {
            let (e, f) = push(&mut ctx, ts, index);
            seen.push((e.markPrice, e.fundingRate, e.nextFundingTime, settled(&f), acc(&mut ctx)));
        }
        seen
    };
    let plain = run(false);
    assert_eq!(run(true), plain);
    let (_, _, _, _, after_1560) = plain[2];
    assert_eq!(after_1560.1, 4, "1515, 1530, 1545, 1560");
    assert_eq!(plain[3].3.map(|s| (s.2, s.3)), Some((4, 1_575)));
}

/// T-E2: a RAISE, 15 → 30, with the epoch's first slot at 1515: the push at 1530 — the first 30 s
/// slot after it — lands as the epoch's second sample. Before, `1515 + 30 = 1545 > 1530` filled
/// nothing: the push's PI was dropped outright and the accumulator stayed `(3_000, 1)`.
#[test]
fn side1_a_price_interval_raise_lands_the_next_push() {
    let mut ctx = epoch_at_1515();
    assert_eq!(update_market(&mut ctx, 30, 60, 0), 1);
    let (e, f) = push(&mut ctx, 1_530, 10_010);
    assert_eq!((pi_of(&e), settled(&f)), (1_998, None));
    assert_eq!(acc(&mut ctx), (3_000 + 2 * 1_998, 2, 1_515, 1_998, 1_530));
    // The boundary (1575, off the 30 s grid) settles at the first 30 s window after it, 1590, over
    // slots 1515, 1530 and 1560 (no 30 s slot lies in (1560, 1575)).
    push(&mut ctx, 1_560, 10_010);
    let (_, f) = push(&mut ctx, 1_590, 10_000);
    let (_, _, count, ts) = settled(&f).unwrap();
    assert_eq!((count, ts), (3, 1_590));
}

/// T-E3: a change whose last slot is on BOTH grids (1530 for 15 → 10) fills exactly as the
/// unchanged path would: the next push adds one slot at its own weight, no double count.
#[test]
fn side1_a_change_on_a_shared_slot_adds_no_slot_twice() {
    let mut ctx = premium_world();
    update_market(&mut ctx, 15, 60, 0);
    push(&mut ctx, 1_500, 10_000);
    push(&mut ctx, 1_515, 10_000);
    push(&mut ctx, 1_530, 10_000);
    let before = acc(&mut ctx);
    assert_eq!((before.1, before.4), (3, 1_530));
    update_market(&mut ctx, 10, 60, 0);
    let (e, _) = push(&mut ctx, 1_540, 9_990);
    let pi = pi_of(&e);
    assert_eq!(acc(&mut ctx), (before.0 + 4 * pi, 4, 1_500, pi, 1_540));
}

/// T-E4: a boundary OFF the new grid. With `nextFundingTime` 1575 and P 10 the epoch's last slot is
/// 1570: without a push there it is forward-filled at the boundary (T-E1's 7th slot); with one it
/// carries that push's own PI and the boundary adds nothing. Before the fix the boundary filled to
/// `next − P` = 1565 and 1570 was dropped either way unless pushed (one slot short).
#[test]
fn side1_a_boundary_off_the_new_grid_counts_its_last_slot_once() {
    let mut ctx = epoch_at_1515();
    update_market(&mut ctx, 10, 60, 0);
    for (ts, index) in [(1_530u64, 10_010u64), (1_540, 9_990), (1_550, 10_020), (1_560, 9_980)] {
        push(&mut ctx, ts, index);
    }
    // A push AT 1570: its own PI is the 7th sample.
    let (e, _) = push(&mut ctx, 1_570, 10_005);
    let pi = pi_of(&e);
    assert_ne!(pi, 3_006, "the vehicle needs a PI that differs from the forward-filled one");
    assert_eq!(acc(&mut ctx), (50_032 + 7 * pi, 7, 1_515, pi, 1_570));
    let (_, f) = push(&mut ctx, 1_580, 10_000);
    let avg = (50_032 + 7 * pi) / 28;
    assert_eq!(settled(&f), Some((crate::math::calc_funding_rate(avg, 0), avg, 7, 1_580)));
}

/// T-E5(a): a P change right AFTER a boundary push whose window is on the new grid too puts the
/// whole next epoch on the new grid — the way to change P without mixing grids inside an epoch. The
/// epoch that settles at 1560 holds 1500..1545 at 15 s; the next starts at the boundary push (1560,
/// on both grids) and holds 1560..1610 at 10 s: six slots, `F / P_new`, settled at 1620 (on the new
/// grid). T-E5(a′) is the same change after a boundary push OFF the new grid.
#[test]
fn side1_a_price_interval_change_right_after_a_boundary_starts_the_next_epoch_on_it() {
    let mut ctx = premium_world();
    update_market(&mut ctx, 15, 60, 0);
    for ts in [1_500u64, 1_515, 1_530, 1_545] {
        push(&mut ctx, ts, 10_000);
    }
    let (e, f) = push(&mut ctx, 1_560, 10_000);
    assert_eq!(settled(&f).map(|s| s.2), Some(4));
    assert_eq!(e.nextFundingTime, 1_620);
    update_market(&mut ctx, 10, 60, 0);
    for ts in [1_570u64, 1_580, 1_590, 1_600, 1_610] {
        let (e, f) = push(&mut ctx, ts, 10_000);
        assert_eq!((settled(&f), e.nextFundingTime), (None, 1_620));
    }
    assert_eq!(acc(&mut ctx).1, 6);
    let (e, f) = push(&mut ctx, 1_620, 10_000);
    assert_eq!(settled(&f).map(|s| (s.2, s.3)), Some((6, 1_620)));
    assert_eq!(e.nextFundingTime, 1_680);
}

/// T-E5(a′): the same advice when the boundary push's window is OFF the new grid. The epoch from
/// 1515 (P 15, F 60) settles at its boundary push, 1575; P is then cut 15 → 10. The epoch that push
/// started is the TRANSITIONAL one: its first slot is 1575 (on the old grid only), the 10 s pushes
/// add 1580..1630, and its boundary 1635 — off the 10 s grid, a window no push can hit — settles
/// at 1640, the first 10 s window after it, 5 s behind the `nextFundingTime` it published. The
/// rollover snap puts the next boundary at 1700 (1695 rounded up), so the epoch after it runs on the
/// new grid whole: 1640..1690, settled at 1700. (Every boundary of the 1515 schedule is ≡ 5 mod 10,
/// so on this market no on-time boundary push could have avoided the transitional epoch.)
#[test]
fn a_price_interval_change_right_after_an_off_grid_boundary_leaves_one_transitional_epoch() {
    let mut ctx = epoch_at_1515();
    for ts in [1_530u64, 1_545, 1_560] {
        push(&mut ctx, ts, 10_000);
    }
    let (e, f) = push(&mut ctx, 1_575, 10_000);
    assert_eq!(settled(&f).map(|s| (s.2, s.3)), Some((4, 1_575)));
    assert_eq!(e.nextFundingTime, 1_635);
    let pi = pi_of(&e);
    assert_eq!(acc(&mut ctx), (pi, 1, 1_575, pi, 1_575), "its first slot, 1575, is off the 10 s grid");
    assert_eq!(update_market(&mut ctx, 10, 60, 0), 1);
    for ts in (1_580..=1_630u64).step_by(10) {
        let (e, f) = push(&mut ctx, ts, 10_000);
        assert_eq!((settled(&f), e.nextFundingTime), (None, 1_635));
    }
    let a = acc(&mut ctx);
    assert_eq!((a.1, a.2, a.4), (7, 1_575, 1_630), "1575, then 1580..1630");
    let (e, f) = push(&mut ctx, 1_640, 10_000);
    assert_eq!(settled(&f).map(|s| (s.2, s.3)), Some((7, 1_640)), "5 s behind the published 1635");
    assert_eq!(e.nextFundingTime, 1_700, "1695 rounded up onto the 10 s grid");
    assert_eq!(acc(&mut ctx).2, 1_640);
    for ts in (1_650..=1_690u64).step_by(10) {
        let (e, f) = push(&mut ctx, ts, 10_000);
        assert_eq!((settled(&f), e.nextFundingTime), (None, 1_700));
    }
    let (e, f) = push(&mut ctx, 1_700, 10_000);
    assert_eq!(settled(&f).map(|s| (s.2, s.3)), Some((6, 1_700)), "on the new grid whole");
    assert_eq!(e.nextFundingTime, 1_760);
}

// ── D3: a fundingInterval change resizes the running epoch ──────────────────────────────────

/// `updateMarket` refused with exactly `reason`: no perp write (so the strict backstop check stays
/// quiet), no log, and the Market, the funding state and the accumulator exactly as before.
fn refused(ctx: &mut TestCtx, input: &[u8], reason: &str) {
    let _ = JournalTr::take_logs(ctx.journal_mut());
    let before = (
        storage::load_market(ctx, MARKET_ID).unwrap(),
        storage::load_funding_state(ctx, MARKET_ID).unwrap(),
        storage::load_premium_accumulator(ctx, MARKET_ID).unwrap(),
    );
    let writes = ctx.perp_write_count();
    let out = run_perp_dex_call(input, GAS, ADMIN, U256::ZERO, false, ctx).unwrap();
    assert!(out.reverted, "expected {reason:?}");
    assert_eq!(alloy_sol_types::Revert::abi_decode(&out.bytes).map(|r| r.reason).unwrap(), reason);
    assert_eq!(ctx.perp_write_count(), writes, "a refused updateMarket wrote");
    assert!(JournalTr::take_logs(ctx.journal_mut()).is_empty());
    let after = (
        storage::load_market(ctx, MARKET_ID).unwrap(),
        storage::load_funding_state(ctx, MARKET_ID).unwrap(),
        storage::load_premium_accumulator(ctx, MARKET_ID).unwrap(),
    );
    assert_eq!(after, before);
}

/// `getFundingState`'s `(fundingRate, fundingInterval, nextFundingTime)` through the selector.
fn funding_view(ctx: &mut TestCtx) -> (i64, u64, u64) {
    let out = run_get_funding_state(
        &crate::interface::IPerpDex::getFundingStateCall { marketId: MARKET_ID }.abi_encode(),
        ctx,
    )
    .unwrap();
    let r = crate::interface::IPerpDex::getFundingStateCall::abi_decode_returns(&out).unwrap();
    (r.fundingRate, r.fundingInterval, r.nextFundingTime)
}

/// T-E6, D3: a `fundingInterval` change with funding staying on RESIZES the running epoch at once —
/// `nextFundingTime := epoch_start + F_new` (two writes: the Market and the funding state).
///
/// * An increase, 60 → 120: the epoch started at 1500 now ends at 1620, with its eight 15 s slots.
///   Before: it kept its 1560 boundary (and price1 divided the old remaining time by the new F).
/// * A decrease, still ahead: an epoch of 3_600 s started at 5100 (rate 100 settled there, next
///   8700) cut to 60 s at 5115 — the boundary becomes 5160. Price1 at 5130 is `10_000 · (1 + 100 ·
///   30 / 60 / 10^6) = 10_000` (before: `10_000 · (1 + 100 · 3_570 / 60 / 10^6) = 10_059`, the
///   time to the OLD boundary over the NEW interval), `getFundingState` reads (100, 60, 5160)
///   (before (100, 60, 8700)), and the push at 5175 settles the epoch once over 5100, 5115, 5130
///   and 5145 (forward-filled), the next boundary 5220.
#[test]
fn a_funding_interval_change_resizes_the_running_epoch() {
    // An increase.
    let mut ctx = premium_world();
    update_market(&mut ctx, 15, 60, 0);
    push(&mut ctx, 1_500, 10_000);
    push(&mut ctx, 1_515, 10_000);
    assert_eq!(update_market(&mut ctx, 15, 120, 0), 2, "the Market and the funding state");
    assert_eq!(funding_view(&mut ctx), (0, 120, 1_620));
    for ts in (1_530..=1_605u64).step_by(15) {
        let (e, f) = push(&mut ctx, ts, 10_000);
        assert_eq!((settled(&f), e.nextFundingTime), (None, 1_620), "push {ts}");
    }
    let (e, f) = push(&mut ctx, 1_620, 10_000);
    assert_eq!(settled(&f).map(|s| (s.2, s.3)), Some((8, 1_620)));
    assert_eq!(e.nextFundingTime, 1_740);

    // A decrease whose new boundary is still ahead.
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    update_market(&mut ctx, 15, 3_600, 100);
    push(&mut ctx, 1_500, 10_000);
    let (e, f) = push(&mut ctx, 5_100, 10_000);
    assert_eq!((settled(&f).map(|s| s.0), e.nextFundingTime), (Some(100), 8_700));
    push(&mut ctx, 5_115, 10_000);
    assert_eq!(update_market(&mut ctx, 15, 60, 100), 2);
    assert_eq!(funding_view(&mut ctx), (100, 60, 5_160));
    let (e, f) = push(&mut ctx, 5_130, 10_000);
    assert_eq!((e.price1, e.nextFundingTime, settled(&f)), (10_000, 5_160, None));
    push(&mut ctx, 5_160 - 15, 10_000);
    let (e, f) = push(&mut ctx, 5_175, 10_000);
    assert_eq!(settled(&f).map(|s| (s.0, s.2, s.3)), Some((100, 4, 5_175)), "settled once");
    assert_eq!(e.nextFundingTime, 5_220);
}

/// S2, the OVERDUE resize: a cut whose new boundary is not after the last accepted window. An
/// epoch of 3_600 s started at 1500, pushes every 15 s through 1650, then cut to 60 s: the boundary
/// becomes 1560 — already behind the block (1650), and `getFundingState` says so (0, 60, 1560).
/// The next accepted push (1665) settles the epoch ONCE, at its own mark, over EVERY slot it holds
/// — 1500..1650, eleven, the seven at or after 1560 included — and moves the boundary to the first
/// 60 s boundary after the push: `nextFundingTime` 1680. The epoch ending there is nominally
/// `[1620, 1680)` (epoch start 1620) but opens with that push's own sample at 1665: a 15 s epoch
/// that settles one full 60 s rate at 1680 (`sampleCount` 1), as the first epoch after an oracle
/// silence does. `[1560, 1620)` belongs to no epoch: the whole elapsed time was charged as one
/// epoch (the documented rule; a cut such as 8 h → 1 h at a random point of an epoch is usually
/// overdue).
#[test]
fn an_overdue_resize_settles_the_epoch_once_at_the_next_push() {
    let mut ctx = premium_world();
    update_market(&mut ctx, 15, 3_600, 0);
    let mut pis = Vec::new();
    for ts in (1_500..=1_650u64).step_by(15) {
        let (e, f) = push(&mut ctx, ts, 10_000 + ts % 7);
        assert_eq!((settled(&f), e.nextFundingTime), (None, 5_100));
        pis.push(pi_of(&e));
    }
    assert_eq!(acc(&mut ctx).1, 11);
    assert_eq!(update_market(&mut ctx, 15, 60, 0), 2);
    assert_eq!(funding_view(&mut ctx), (0, 60, 1_560), "the new boundary is already past");
    let (e, f) = push(&mut ctx, 1_665, 10_000);
    // Σ k · PI_k over the eleven slots, each the push's own PI.
    let weighted: i128 = pis.iter().zip(1i128..).map(|(pi, k)| k * pi).sum();
    let avg = weighted / 66;
    assert_eq!(settled(&f), Some((crate::math::calc_funding_rate(avg, 0), avg, 11, 1_665)));
    assert_eq!((avg, crate::math::calc_funding_rate(avg, 0)), (2_634, 2_134));
    assert_eq!(e.nextFundingTime, 1_680);
    let pi = pi_of(&e);
    assert_eq!(acc(&mut ctx), (pi, 1, 1_620, pi, 1_665));
    // The epoch [1620, 1680) holds the one sample it saw (1665) and settles a full rate on it; the
    // boundaries are 60 s apart from here on.
    let (e, f) = push(&mut ctx, 1_680, 10_000);
    assert_eq!(settled(&f).map(|s| (s.2, s.3)), Some((1, 1_680)));
    assert_eq!(e.nextFundingTime, 1_740);
}

/// T-E5(b): an F change right AFTER a boundary push is the way to change F "from the next epoch":
/// the epoch that just started (at the boundary push, 1560) runs the new interval whole — 1680,
/// `boundary + F_new`.
#[test]
fn a_funding_interval_change_right_after_a_boundary_applies_to_the_whole_next_epoch() {
    let mut ctx = premium_world();
    update_market(&mut ctx, 15, 60, 0);
    for ts in [1_500u64, 1_515, 1_530, 1_545] {
        push(&mut ctx, ts, 10_000);
    }
    let (e, f) = push(&mut ctx, 1_560, 10_000);
    assert_eq!((settled(&f).map(|s| s.2), e.nextFundingTime), (Some(4), 1_620));
    assert_eq!(update_market(&mut ctx, 15, 120, 0), 2);
    assert_eq!(funding_view(&mut ctx), (2_500, 120, 1_680));
    for ts in (1_575..=1_665u64).step_by(15) {
        let (e, f) = push(&mut ctx, ts, 10_000);
        assert_eq!((settled(&f), e.nextFundingTime), (None, 1_680), "push {ts}");
    }
    let (_, f) = push(&mut ctx, 1_680, 10_000);
    assert_eq!(settled(&f).map(|s| (s.2, s.3)), Some((8, 1_680)));
}

/// T-E13: an `updateMarket` that KEEPS `fundingInterval` — the same parameters, or a new P or
/// interest rate — writes exactly the Market while an epoch runs, and the funding state and the
/// accumulator are untouched (no clock read or write: rule D3 runs only on an F change).
#[test]
fn an_update_keeping_the_funding_interval_writes_the_market_alone() {
    let mut ctx = premium_world();
    update_market(&mut ctx, 15, 60, 0);
    push(&mut ctx, 1_500, 10_000);
    push(&mut ctx, 1_515, 10_000);
    let clock = |ctx: &mut TestCtx| {
        (
            storage::load_funding_state(ctx, MARKET_ID).unwrap(),
            storage::load_premium_accumulator(ctx, MARKET_ID).unwrap(),
        )
    };
    let before = clock(&mut ctx);
    for (p, interest) in [(15u64, 0i64), (15, 100), (30, 100), (15, 0)] {
        assert_eq!(update_market(&mut ctx, p, 60, interest), 1, "({p}, 60, {interest})");
        assert_eq!(clock(&mut ctx), before);
    }
}

/// T-E14: refusals stay write-clean with an F change in the call. A business refusal comes first
/// (tick size 0); and the clock decision itself — the only new refusal, `epoch_start + F_new` past
/// `u64::MAX`, reachable only on a seeded accumulator — is taken before the Market is written.
#[test]
fn an_update_changing_the_funding_interval_is_refused_write_clean() {
    let mut ctx = premium_world();
    update_market(&mut ctx, 15, 60, 0);
    push(&mut ctx, 1_500, 10_000);
    let mut zero_tick = update_input(15, 120, 0);
    {
        let mut call = updateMarketCall::abi_decode(&zero_tick).unwrap();
        call.tickSize = 0;
        zero_tick = call.abi_encode();
    }
    refused(&mut ctx, &zero_tick, "updateMarket: tick/step/min must be > 0");
    let mut a = storage::load_premium_accumulator(&mut ctx, MARKET_ID).unwrap();
    a.epoch_start_ts = u64::MAX - 10;
    storage::save_premium_accumulator(&mut ctx, MARKET_ID, &a).unwrap();
    refused(
        &mut ctx,
        &update_input(15, 120, 0),
        "arithmetic overflow (updateMarket: next funding timestamp)",
    );
    assert_eq!(storage::load_market(&mut ctx, MARKET_ID).unwrap().unwrap().funding_interval, 60);
}

// ── D4 / D5: funding switched off forfeits the epoch, switched on starts it fresh ────────────

/// `getAveragePremiumIndex`'s `(avgPremiumIndex, sampleCount)` through the selector.
fn average_view(ctx: &mut TestCtx) -> (i128, u64) {
    let out = run_get_average_premium_index(
        &getAveragePremiumIndexCall { marketId: MARKET_ID }.abi_encode(),
        ctx,
    )
    .unwrap();
    let r = getAveragePremiumIndexCall::abi_decode_returns(&out).unwrap();
    (r.avgPremiumIndex, r.sampleCount)
}

/// The stored `FundingState` as `(last_funding_rate, next_funding_ts, cumulative_funding_index)`.
fn funding_state(ctx: &mut TestCtx) -> (i64, u64, i128) {
    let f = storage::load_funding_state(ctx, MARKET_ID).unwrap();
    (f.last_funding_rate, f.next_funding_ts, f.cumulative_funding_index)
}

/// T-E7, D4 + D5. An epoch running from 1500 (PIs 3_000 / 1_998 / 3_003, boundary 1560), then
/// funding OFF: the epoch is FORFEITED and the clock cleared — three writes (the Market, the funding
/// state, the accumulator deleted). While off: the funding state is (0, 0, 0), the accumulator
/// gone, `getFundingState` (0, 0, 0), `getAveragePremiumIndex` (0, 0), every push publishes
/// `nextFundingTime` 0 and settles nothing. Then ON at 60 s on a clean clock (one write, the
/// Market): the first push (1815) STARTS the first epoch as on a new market — nothing settles, the
/// cumulative index stays 0, the boundary is 1875.
///
/// Before: OFF wrote the Market alone and left the clock frozen (`nextFundingTime` 1560, in the
/// past, published on every push while off, and the stale accumulator in the views); the first push
/// after ON settled a PHANTOM epoch at the pre-OFF forward-filled average —
/// `FundingRateComputed(2_301, 2_801, 4)`, moving the cumulative index 0 → 23_079_030
/// (= 10_030 · 2_301) — and set the boundary 1860.
#[test]
fn funding_off_forfeits_the_epoch_and_on_starts_it_fresh() {
    let mut ctx = premium_world();
    update_market(&mut ctx, 15, 60, 0);
    for (ts, index, pi) in [(1_500u64, 10_000u64, 3_000i128), (1_515, 10_010, 1_998), (1_530, 9_990, 3_003)]
    {
        let (e, _) = push(&mut ctx, ts, index);
        assert_eq!((pi_of(&e), e.nextFundingTime), (pi, 1_560));
    }
    assert_eq!(update_market(&mut ctx, 15, 0, 0), 3, "the Market, the funding state, the accumulator");
    assert_eq!(funding_state(&mut ctx), (0, 0, 0));
    assert_eq!(storage::load_premium_accumulator(&mut ctx, MARKET_ID).unwrap(), Default::default());
    assert_eq!(funding_view(&mut ctx), (0, 0, 0));
    assert_eq!(average_view(&mut ctx), (0, 0));
    for ts in (1_545..=1_800u64).step_by(15) {
        let (e, f) = push(&mut ctx, ts, 10_000);
        assert_eq!((e.nextFundingTime, e.fundingRate, settled(&f)), (0, 0, None), "push {ts}");
    }
    assert_eq!(storage::load_premium_accumulator(&mut ctx, MARKET_ID).unwrap(), Default::default());

    assert_eq!(update_market(&mut ctx, 15, 60, 0), 1, "ON on a clean clock writes the Market alone");
    let (e, f) = push(&mut ctx, 1_815, 10_000);
    assert_eq!(settled(&f), None, "no phantom epoch");
    assert_eq!(e.price1, 10_000, "price1 is the index, as on a new market");
    assert_eq!(e.nextFundingTime, 1_875);
    let pi = pi_of(&e);
    assert_eq!(acc(&mut ctx), (pi, 1, 1_815, pi, 1_815));
    assert_eq!(funding_state(&mut ctx), (0, 1_875, 0));
}

/// T-E7's variant with a SETTLED rate, and the two event effects of D4/D5 (S6). A long of 10 on a
/// market funded at interest 100 with mark = index: the epoch settles rate 100 over four slots at
/// 1560, the cumulative index 10_000 · 100 = 1_000_000. OFF (three writes) keeps the rate, so every
/// push while off publishes `MarkPriceUpdated.fundingRate` 100 — and an `estimatedSettlePrice` off
/// it — on a market that charges nothing. ON zeroes it (two writes: the Market and the funding
/// state). The cumulative index is kept throughout, so the position's pending funding is unchanged:
/// it settles `−⌊1_000_000 · 10 / 100⌋ = −100_000`, but `FundingSettled.fundingRate` — the market's
/// settled rate at the touch — reads 0.
#[test]
fn a_settled_rate_survives_funding_off_and_on_zeroes_it() {
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    update_market(&mut ctx, 15, 60, 100);
    save_position(&mut ctx, QTY, -ENTRY_VALUE);
    push(&mut ctx, 1_500, ENTRY_PRICE);
    let (_, f) = push(&mut ctx, 1_560, ENTRY_PRICE);
    assert_eq!(settled(&f).map(|s| (s.0, s.2)), Some((100, 4)));
    assert_eq!(funding_state(&mut ctx), (100, 1_620, 1_000_000));

    assert_eq!(update_market(&mut ctx, 15, 0, 100), 3);
    assert_eq!(funding_state(&mut ctx), (100, 0, 1_000_000), "the rate and the index are kept");
    assert_eq!(funding_view(&mut ctx), (100, 0, 0));
    let (e, f) = push(&mut ctx, 1_575, ENTRY_PRICE);
    assert_eq!((e.fundingRate, e.nextFundingTime, settled(&f)), (100, 0, None));
    assert_eq!(
        e.estimatedSettlePrice,
        crate::math::calc_estimated_settle_price(e.markPrice, 100),
        "the stale settled rate, while funding is off"
    );

    assert_eq!(update_market(&mut ctx, 15, 60, 100), 2, "ON zeroes the settled rate");
    assert_eq!(funding_state(&mut ctx), (0, 0, 1_000_000));
    let _ = JournalTr::take_logs(ctx.journal_mut());
    let market = storage::load_market(&mut ctx, MARKET_ID).unwrap().unwrap();
    let mut pos = storage::load_position(&mut ctx, ALICE, MARKET_ID).unwrap();
    settle_position_funding(&mut ctx, ALICE, &market, &mut pos).unwrap();
    let logs = JournalTr::take_logs(ctx.journal_mut());
    let settled_events =
        decode_events::<crate::interface::IPerpDex::FundingSettled>(&logs);
    assert_eq!(
        settled_events.iter().map(|f| (f.fundingRate, f.amount)).collect::<Vec<_>>(),
        vec![(0, -100_000)]
    );
}

/// T-E8, D4 + D5 inside ONE epoch: OFF after the pushes at 1500 and 1515, a push while off (1530),
/// ON again before the old boundary (1560). The next push (1545) starts a fresh epoch — one sample, its own PI, boundary
/// 1605. Before: the clock survived, the OFF period was forward-filled with the pre-OFF premium
/// (four slots, 1530 included) and the boundary stayed 1560.
#[test]
fn funding_off_and_on_inside_an_epoch_starts_a_fresh_one() {
    let mut ctx = premium_world();
    update_market(&mut ctx, 15, 60, 0);
    push(&mut ctx, 1_500, 10_000);
    push(&mut ctx, 1_515, 10_010);
    assert_eq!(update_market(&mut ctx, 15, 0, 0), 3);
    push(&mut ctx, 1_530, 9_990);
    assert_eq!(update_market(&mut ctx, 15, 60, 0), 1);
    let (e, f) = push(&mut ctx, 1_545, 10_020);
    assert_eq!(pi_of(&e), 998);
    assert_eq!((settled(&f), e.nextFundingTime), (None, 1_605));
    assert_eq!(acc(&mut ctx), (998, 1, 1_545, 998, 1_545));
}

/// T-E9, D5 on a NEVER-funded market, mid-life (pushes already published with funding off): one
/// write, the Market — the clock is already clear and the rate 0, so nothing else moves — and the
/// first push after it starts the first epoch at its window, the boundary one interval on. An OFF
/// on a clock no push has started writes the Market alone too.
#[test]
fn funding_switched_on_mid_life_writes_the_market_alone() {
    let mut ctx = premium_world();
    for ts in [1_500u64, 1_515, 1_530] {
        let (e, f) = push(&mut ctx, ts, 10_000);
        assert_eq!((e.nextFundingTime, settled(&f)), (0, None));
    }
    let clean = storage::load_funding_state(&mut ctx, MARKET_ID).unwrap();
    assert_eq!(update_market(&mut ctx, 15, 60, 0), 1, "the Market alone");
    assert_eq!(storage::load_funding_state(&mut ctx, MARKET_ID).unwrap(), clean);
    assert_eq!(update_market(&mut ctx, 15, 0, 0), 1, "OFF on a clock no push started: the Market");
    assert_eq!(update_market(&mut ctx, 15, 60, 0), 1);
    let (e, _) = push(&mut ctx, 1_545, 10_000);
    assert_eq!(e.nextFundingTime, 1_605);
    let pi = pi_of(&e);
    assert_eq!(acc(&mut ctx), (pi, 1, 1_545, pi, 1_545));
}

// ── C5: a priceUpdateInterval raise keeps the index checkpoints the basis window reads ───────

/// C5 (SIDE-1 sibling F), on the legacy WINDOW basis: pushes every 5 s (960..=1005) file index
/// checkpoints at that cadence; the interval is then RAISED to 30 s, which sizes the history to
/// `⌈30 / 30⌉ + 2 = 3` checkpoints. The push at 1020 averages `mid − index` over [990, 1020) with the
/// mid at 10_010 since one best-quote change at 950: it needs the 990 checkpoint (the index in force
/// when the window opens) — kept, so the basis covers all 30 s, `price2 = 10_000 + 10`. Before, the
/// count truncation dropped 990 for this one push: the basis covered 25 s of the 30 it divides by,
/// `price2 = 10_000 + 8`.
#[test]
fn a_price_interval_raise_keeps_the_checkpoints_the_basis_window_reads() {
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    assert_eq!(storage::load_market(&mut ctx, MARKET_ID).unwrap().unwrap().basis_mode, 0);
    update_market(&mut ctx, 5, 0, 0);
    advance_block_to(&mut ctx, 950);
    record_mid_price_sample_for_best_quote_change(&mut ctx, MARKET_ID, 10_009, 10_011).unwrap();
    for ts in (960..=1_005u64).step_by(5) {
        push(&mut ctx, ts, 10_000);
    }
    assert_eq!(update_market(&mut ctx, 30, 0, 0), 1);
    let (e, _) = push(&mut ctx, 1_020, 10_000);
    assert_eq!((e.indexPrice, e.price2), (10_000, 10_010), "the whole window is covered");
    let history = storage::load_index_price_history(&mut ctx, MARKET_ID).unwrap();
    assert_eq!(
        history.checkpoints.iter().map(|c| c.timestamp).collect::<Vec<_>>(),
        [990, 995, 1_000, 1_005, 1_020]
    );
}

// ── The slot model (T-E12): the SIDE-1 rules, slot by slot ──────────────────────────────────

/// The reference model of the funding clock under interval changes — the normative definition,
/// written without the engine's closed form or accumulator: the running epoch's premium slots as an
/// explicit list.
///
/// * D1 — a push at window `e` fills every multiple of the P in force in `(last slot, e]`, the slot
///   `e` itself with its own PI and the rest forward-filled with the last one; the boundary push
///   fills every multiple of P in `(last slot, next)` forward-filled, settles, and starts the next
///   epoch with its own PI.
/// * D2 — the rate is `calc_funding_rate(Σ k · PI_k / Σ k, interest)` over the slots in time order
///   (`k = 1, 2, …`), folded into the cumulative index at the boundary push's mark.
/// * S1 — the next boundary is the first `next + k · F` after the push, rounded UP onto the P grid.
/// * D3 / D4 / D5 — `update_market`.
#[derive(Default, Debug, Clone)]
struct SlotModel {
    p: u64,
    f: u64,
    interest: i64,
    /// The last accepted window.
    window_ts: u64,
    next: u64,
    start: u64,
    /// The running epoch's slots `(ts, PI)`, in time order.
    slots: Vec<(u64, i128)>,
    last_rate: i64,
    cum: i128,
}

impl SlotModel {
    fn new(p: u64) -> Self {
        SlotModel { p, ..Default::default() }
    }

    fn update_market(&mut self, p: u64, f: u64, interest: i64) {
        if f != self.f {
            if self.f == 0 || f == 0 {
                // D4 / D5: the clock starts over; ON also zeroes the settled rate.
                self.next = 0;
                self.start = 0;
                self.slots.clear();
                if f != 0 {
                    self.last_rate = 0;
                }
            } else if self.start != 0 {
                // D3: the running epoch is resized.
                self.next = self.start + f;
            }
        }
        (self.p, self.f, self.interest) = (p, f, interest);
    }

    fn average(&self) -> i128 {
        let (sum, weight) = self
            .slots
            .iter()
            .zip(1i128..)
            .fold((0i128, 0i128), |(s, w), (&(_, pi), k)| (s + k * pi, w + k));
        if weight == 0 {
            0
        } else {
            sum / weight
        }
    }

    /// Price1 on the state BEFORE a push at window `e`: `index · (1 + rate · (next − e) / F)`.
    fn price1(&self, index: u64, e: u64) -> u64 {
        if self.f == 0 || self.next == 0 || self.next <= e {
            return index;
        }
        let adjustment =
            i128::from(self.last_rate) * i128::from(self.next - e) / i128::from(self.f);
        (i128::from(index) * (1_000_000 + adjustment) / 1_000_000).max(1) as u64
    }

    /// Fills the multiples of P after the last slot while `keep(g)`, forward-filled except a slot
    /// at `endpoint`, which takes `pi`.
    fn fill(&mut self, keep: impl Fn(u64) -> bool, endpoint: Option<(u64, i128)>) {
        let (last, last_pi) = *self.slots.last().expect("an epoch is running");
        let mut g = (last / self.p + 1) * self.p;
        while keep(g) {
            let pi = endpoint.filter(|&(at, _)| at == g).map_or(last_pi, |(_, pi)| pi);
            self.slots.push((g, pi));
            g += self.p;
        }
    }

    /// An accepted push at window `e` with the engine's `mark` and `index`: the settlement it makes,
    /// `(fundingRate, avgPremiumIndex, sampleCount)`.
    fn push(&mut self, e: u64, mark: u64, index: u64) -> Option<(i64, i128, u64)> {
        self.window_ts = e;
        if self.f == 0 {
            return None;
        }
        let pi = ((i128::from(mark) - i128::from(index)) * 1_000_000 / i128::from(index))
            .min(crate::math::PI_CAP);
        if self.start == 0 {
            self.start = e;
            self.slots = vec![(e, pi)];
            if self.next == 0 {
                self.next = e + self.f;
            }
        }
        if e >= self.next {
            let next = self.next;
            self.fill(|g| g < next, None);
            let (avg, count) = (self.average(), self.slots.len() as u64);
            let rate = crate::math::calc_funding_rate(avg, self.interest);
            self.last_rate = rate;
            self.cum += i128::from(mark) * i128::from(rate);
            self.next = crate::math::next_funding_boundary_after(self.next, e, self.f).unwrap();
            if !self.next.is_multiple_of(self.p) {
                self.next += self.p - self.next % self.p;
            }
            self.start = self.next - self.f;
            self.slots = vec![(e, pi)];
            return Some((rate, avg, count));
        }
        self.fill(|g| g <= e, Some((e, pi)));
        None
    }

    /// `MarkPriceUpdated.fundingRate` after a push.
    fn predicted(&self) -> i64 {
        if self.f == 0 {
            self.last_rate
        } else {
            crate::math::calc_funding_rate(self.average(), self.interest)
        }
    }

    /// The engine's accumulator for this state.
    fn acc(&self) -> PremiumIndexAccumulator {
        let Some(&(last, last_pi)) = self.slots.last() else {
            return PremiumIndexAccumulator::default();
        };
        PremiumIndexAccumulator {
            weighted_sum: self.slots.iter().zip(1i128..).map(|(&(_, pi), k)| k * pi).sum(),
            sample_count: self.slots.len() as u64,
            epoch_start_ts: self.start,
            last_pi,
            last_sample_ts: last,
        }
    }
}

/// What a [`Twin`] run reached.
#[derive(Default, Debug)]
struct Reached {
    pushes: u64,
    stale: u64,
    settles: u64,
    changes: u64,
    /// F changes that resized a running epoch to a boundary not after the last window (S2).
    overdue: u64,
    toggles: u64,
    price2_checked: u64,
}

/// The engine and the [`SlotModel`] side by side on [`premium_world`]'s book, on either basis;
/// every operation is checked against the model.
struct Twin {
    ctx: TestCtx,
    m: SlotModel,
    window_basis: bool,
    /// Every accepted window's index, never truncated: price2's oracle on the window basis.
    history: Vec<crate::types::IndexPriceState>,
    reached: Reached,
}

impl Twin {
    fn new(basis_mode: u8) -> Self {
        let mut ctx = premium_world();
        let mut market = storage::load_market(&mut ctx, MARKET_ID).unwrap().unwrap();
        market.basis_mode = basis_mode;
        storage::save_market(&mut ctx, &market).unwrap();
        Twin {
            ctx,
            m: SlotModel::new(15),
            window_basis: basis_mode == crate::types::BASIS_MODE_WINDOW,
            history: Vec::new(),
            reached: Reached::default(),
        }
    }

    fn update(&mut self, p: u64, f: u64, interest: i64, what: &str) {
        let pre = self.m.clone();
        update_market(&mut self.ctx, p, f, interest);
        self.m.update_market(p, f, interest);
        self.reached.changes += 1;
        if (pre.f == 0) != (f == 0) {
            self.reached.toggles += 1;
        }
        if pre.f != 0 && f != 0 && f != pre.f && pre.start != 0 && self.m.next <= pre.window_ts {
            self.reached.overdue += 1;
        }
        self.check(what);
    }

    /// A best-quote change at block time `now` (the window basis samples it), then a push stamped
    /// `now`; checked against the model.
    fn push(&mut self, now: u64, index: u64, quote: (u64, u64), what: &str) {
        let ctx = &mut self.ctx;
        advance_block_to(ctx, now);
        record_mid_price_sample_for_best_quote_change(ctx, MARKET_ID, quote.0, quote.1).unwrap();
        storage::save_best_bid(ctx, MARKET_ID, quote.0).unwrap();
        storage::save_best_ask(ctx, MARKET_ID, quote.1).unwrap();
        let window = storage::load_price_basis_window(ctx, MARKET_ID).unwrap();
        let e = now - now % self.m.p;
        let (event, computed) = push_opt(ctx, now, index);
        if e <= self.m.window_ts {
            assert!(event.is_none() && computed.is_empty(), "{what}: a stale window published");
            self.reached.stale += 1;
            return self.check(what);
        }
        self.reached.pushes += 1;
        let event = event.unwrap_or_else(|| panic!("{what}: an accepted push published nothing"));
        assert_eq!((event.priceWindowTs, event.indexPrice), (e, index), "{what}");
        assert_eq!(event.price1, self.m.price1(index, e), "{what}: price1 ({:?})", self.m);
        if self.window_basis {
            let full = crate::types::IndexPriceHistory { checkpoints: self.history.clone() };
            let basis = window.moving_average_basis(&full, e).unwrap();
            assert_eq!(
                event.price2,
                (index as i64).saturating_add(basis).max(1) as u64,
                "{what}: price2 against the never-truncated history (P {})",
                self.m.p
            );
            self.reached.price2_checked += 1;
            self.history.push(crate::types::IndexPriceState {
                index_price: index,
                timestamp: e,
                ..Default::default()
            });
        }
        let want = self.m.push(e, event.markPrice, index);
        assert_eq!(settled(&computed).map(|s| (s.0, s.1, s.2)), want, "{what}: settlement");
        if let Some(s) = settled(&computed) {
            assert_eq!(s.3, e);
            self.reached.settles += 1;
        }
        assert_eq!(event.nextFundingTime, self.m.next, "{what}: nextFundingTime");
        assert_eq!(event.fundingRate, self.m.predicted(), "{what}: the predicted rate");
        self.check(what);
    }

    /// The stored clock against the model's, and `getFundingState`.
    fn check(&mut self, what: &str) {
        let ctx = &mut self.ctx;
        let acc = storage::load_premium_accumulator(ctx, MARKET_ID).unwrap();
        assert_eq!(acc, self.m.acc(), "{what}: the accumulator ({:?})", self.m);
        assert_eq!(funding_state(ctx), (self.m.last_rate, self.m.next, self.m.cum), "{what}");
        assert_eq!(funding_view(ctx), (self.m.last_rate, self.m.f, self.m.next), "{what}");
    }
}

/// T-E10: both intervals change in ONE call — P 15 → 10 and F 60 → 120 on the epoch started at
/// 1515: D3 resizes the boundary to 1515 + 120 = 1635, OFF the new grid (the P change applies to the
/// slots from the last filled one, D1); the boundary push at 1640 settles thirteen slots (1515, 1520
/// forward-filled, 1530..1630), and the next boundary, 1640 + 120 = 1755 after the rollover, rounds
/// up to 1760. Checked against the model after every operation, on both bases.
#[test]
fn both_intervals_changed_in_one_call() {
    for mode in [crate::types::BASIS_MODE_EWMA, crate::types::BASIS_MODE_WINDOW] {
        let mut t = Twin::new(mode);
        let q = (10_029, 10_031);
        t.update(15, 60, 0, "funding on");
        t.push(1_515, 10_000, q, "1515");
        t.update(10, 120, 0, "P 15 -> 10, F 60 -> 120");
        assert_eq!(t.m.next, 1_635);
        for ts in (1_530..=1_630u64).step_by(10) {
            t.push(ts, 10_000 + ts % 13, q, &format!("mode {mode} push {ts}"));
        }
        assert_eq!(t.m.slots.len(), 13, "1515, 1520 forward-filled, 1530..=1630");
        t.push(1_640, 10_000, q, "the boundary push");
        assert_eq!((t.reached.settles, t.m.next, t.m.start), (1, 1_760, 1_640));
    }
}

/// T-E11: many changes in one epoch — P 15 → 10 → 6 → 30 → 15, F 60 → 120 → 30 → 90, an OFF and an
/// ON — with pushes between them, on and off each new grid; checked against the model after every
/// operation, on both bases.
#[test]
fn many_interval_changes_in_one_epoch_follow_the_model() {
    for mode in [crate::types::BASIS_MODE_EWMA, crate::types::BASIS_MODE_WINDOW] {
        let mut t = Twin::new(mode);
        let mut quote = 10_020u64;
        let mut push = |t: &mut Twin, ts: u64| {
            quote = 10_015 + (quote + 7) % 25;
            t.push(ts, 9_990 + ts % 23, (quote, quote + 2), &format!("mode {mode} push {ts}"));
        };
        t.update(15, 60, 0, "on");
        push(&mut t, 1_515);
        push(&mut t, 1_530);
        t.update(10, 120, 100, "P 10, F 120");
        push(&mut t, 1_541);
        push(&mut t, 1_557);
        t.update(6, 30, 100, "P 6, F 30: overdue");
        push(&mut t, 1_563);
        push(&mut t, 1_571);
        t.update(30, 90, -100, "P 30, F 90");
        push(&mut t, 1_600);
        push(&mut t, 1_633);
        t.update(15, 90, -100, "P 15");
        push(&mut t, 1_650);
        t.update(15, 0, 0, "off");
        push(&mut t, 1_665);
        t.update(15, 90, 500, "on again");
        for ts in (1_680..=1_900u64).step_by(7) {
            push(&mut t, ts);
        }
        let r = &t.reached;
        assert!(r.settles >= 3 && r.overdue >= 1 && r.toggles == 3 && r.stale > 0, "{r:?}");
    }
}

/// T-E12, the property test: random interval changes, funding toggles, interest changes and pushes
/// (on and off each grid, stale windows included, a best-quote change before each), the engine
/// checked against the [`SlotModel`] after EVERY operation — the accumulator, the funding state,
/// `getFundingState`, and per push `FundingRateComputed`, `nextFundingTime`, the predicted rate,
/// price1 (from the pre-push state) and, on the window basis, price2 against a never-truncated index
/// history (C5). Both bases, 150 sequences × 60 operations each (`SIDE1_PROPERTY_SEQS` overrides
/// the count).
fn interval_changes_match_the_slot_model(basis_mode: u8, seed: u64) -> Reached {
    let seqs: u64 =
        std::env::var("SIDE1_PROPERTY_SEQS").ok().and_then(|v| v.parse().ok()).unwrap_or(150);
    let mut x = seed;
    let mut rnd = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    const PS: [u64; 11] = [1, 2, 3, 5, 6, 10, 12, 15, 20, 30, 60];
    let mut total = Reached::default();
    for seq in 0..seqs {
        let mut t = Twin::new(basis_mode);
        let mut now: u64 = 1_000 + rnd() % 100;
        for op in 0..60u64 {
            let what = format!("mode {basis_mode} seq {seq} op {op}");
            match rnd() % 10 {
                0 | 1 => {
                    let p = PS[(rnd() % PS.len() as u64) as usize];
                    let f = if rnd() % 4 == 0 { 0 } else { p * (1 + rnd() % 8) };
                    let interest = [0i64, 100, -100, 500, -500][(rnd() % 5) as usize];
                    t.update(p, f, interest, &what);
                }
                2 => {
                    // P alone, where the stored F allows it.
                    let p = PS[(rnd() % PS.len() as u64) as usize];
                    let (f, interest) = (t.m.f, t.m.interest);
                    if f == 0 || (f >= p && f % p == 0) {
                        t.update(p, f, interest, &what);
                    }
                }
                _ => {
                    now += rnd() % (2 * t.m.p + 3) + 1;
                    let bid = 10_015 + rnd() % 20;
                    let quote = (bid, bid + 1 + rnd() % 10);
                    t.push(now, 9_950 + rnd() % 100, quote, &what);
                }
            }
        }
        let r = &t.reached;
        total.pushes += r.pushes;
        total.stale += r.stale;
        total.settles += r.settles;
        total.changes += r.changes;
        total.overdue += r.overdue;
        total.toggles += r.toggles;
        total.price2_checked += r.price2_checked;
    }
    println!("interval_changes_match_the_slot_model(basis {basis_mode}): {total:?}");
    assert!(
        total.pushes > 0 && total.stale > 0 && total.settles > 0 && total.overdue > 0,
        "{total:?}"
    );
    assert!(total.toggles > 0 && total.changes > total.toggles, "{total:?}");
    total
}

#[test]
fn interval_changes_match_the_slot_model_ewma_basis() {
    let r = interval_changes_match_the_slot_model(crate::types::BASIS_MODE_EWMA, 0x0123_4567_89AB_CDEF);
    assert_eq!(r.price2_checked, 0);
}

#[test]
fn interval_changes_match_the_slot_model_window_basis() {
    let r =
        interval_changes_match_the_slot_model(crate::types::BASIS_MODE_WINDOW, 0xDEAD_BEEF_1234_5678);
    assert_eq!(r.price2_checked, r.pushes);
}
