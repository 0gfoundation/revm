//! The emergency stop meets a cross liquidation episode (`docs/perpdex-emergency-stop-spec.md`
//! §5.3): an episode started in ANOTHER market skips a HALTED market's leg — never closed, charged
//! or ADL'd from outside — with the stale-mark skip's semantics (Q10): while the leg is skipped no
//! deficit sets an ADL price, the rest goes at the mark, and the flag stays until the halted
//! market's own first tick after it resumes finishes the episode. Its orders are cancelled like
//! every other market's (a cancel is never refused).
//!
//! The halted market's oracle keeps publishing its INDEX, so its index timestamp is FRESH while its
//! mark is frozen. While halted the leg is skipped as halted, however fresh the mark; once the
//! market resumes, its frozen mark is judged by its OWN age — the window it was computed at
//! (`IndexPriceState::mark_ts`), which halted pushes do not advance — until its first push
//! recomputes it, so an episode run from another market (a keeper's `liquidate`, the first market
//! to tick after a global resume) skips a long-frozen leg as stale rather than closing it at that
//! mark. A global halt freezes every market at once — no episode starts anywhere.

use super::*;
use crate::interface::IPerpDex::setGlobalStatusCall;
use crate::interface::IPerpDex::setMarketStatusCall;
use crate::types::{TRADING_STATUS_HALTED, TRADING_STATUS_NORMAL};

fn set_market_status(ctx: &mut TestCtx, m: u64, status: u8) {
    ok(ctx, ADMIN, &setMarketStatusCall { marketId: m, status }.abi_encode());
}

fn set_global_status(ctx: &mut TestCtx, status: u8) {
    ok(ctx, ADMIN, &setGlobalStatusCall { status }.abi_encode());
}

/// An oracle push on a HALTED market at `ts`: accepted, the index recorded at the window `ts`
/// floors to (every market here has a 15 s `priceUpdateInterval`), the mark unchanged.
fn halted_push(ctx: &mut TestCtx, m: u64, index: u64, ts: u64) -> Vec<Log> {
    if U256::from(ts) > ctx.block.timestamp {
        ctx.block.timestamp = U256::from(ts);
    }
    let frozen = storage::load_mark_price(ctx, m).unwrap();
    let logs = ok(
        ctx,
        ADMIN,
        &updateIndexPriceCall { marketId: m, indexPrice: index, timestamp: ts }.abi_encode(),
    );
    let s = storage::load_index_price_state(ctx, m).unwrap();
    assert_eq!((s.index_price, s.timestamp), (index, ts - ts % 15), "the index was not recorded");
    assert_eq!(storage::load_mark_price(ctx, m).unwrap(), frozen, "the halted mark moved");
    logs
}

fn liquidated_markets(logs: &[Log]) -> Vec<u64> {
    evs::<Liquidation>(logs).iter().map(|l| l.marketId).collect()
}

/// **An episode started in M1 skips HALTED M2, and sets no ADL price while it does.**
///
/// ALICE: cross longs of 10 on M1 and M2 at $100, $450 in the wallet, and a resting SELL on M2.
/// M2 ticks $90 (she is healthy: `E = $350 ≥ $316.67`) and is HALTED; its feed then pushes $60 at
/// 1_015 — recorded, its mark frozen at $90, its index timestamp fresh. M1 ticks $30 at 1_015:
/// `E = $450 − $700 − $100 = −$350 < Σ MM = $200`. The episode cancels her M2 order (cancels
/// reach a halted market), closes M1 — no book, so ADL against BOB, at the MARK ($30): M2's leg is
/// not priced, so the deficit sets no price — and SKIPS M2 although its index is fresh: the
/// position stays, the flag stays, no `Ended`. While M2 is halted its pushes and its drain do
/// nothing, `liquidate(ALICE, M2)` is refused, and a keeper's `liquidate(ALICE, M1)` resumes the
/// episode to the same skip. Resumed, M2's first tick ($90) finds the flagged account in its
/// registry and finishes: M2 closed, the flag ended, the wallet at zero.
#[test]
fn an_episode_from_another_market_skips_a_halted_leg_until_it_resumes() {
    let mut ctx = make_ctx();
    longs_on_m1_and_m2(&mut ctx, usd(450));
    let order = rest(&mut ctx, ALICE, M2, SELL, px(200), 1);
    ctx.block.timestamp = U256::from(1_000);
    let ledger = Ledger::open(&mut ctx);

    let logs = tick_at(&mut ctx, M2, px(90), 1_000);
    assert!(evs::<Liquidation>(&logs).is_empty(), "healthy at M2's $90");
    set_market_status(&mut ctx, M2, TRADING_STATUS_HALTED);
    let logs = halted_push(&mut ctx, M2, px(60), 1_015);
    assert!(evs::<Liquidation>(&logs).is_empty());
    ledger.check(&mut ctx, "after M2's halted push");

    let logs = tick_at(&mut ctx, M1, px(30), 1_015);
    ledger.check(&mut ctx, "after M1's tick");
    assert_eq!(evs::<CrossLiquidationStarted>(&logs)[0].crossMarginBalance, i128::from(usd(-350)));
    let cancelled: Vec<_> = evs::<OrderCancelled>(&logs)
        .into_iter()
        .map(|c| (c.user, c.orderId.0, c.marketId, c.reason))
        .collect();
    assert_eq!(cancelled, vec![(ALICE, order, M2, CANCEL_LIQUIDATION)], "a halted market's cancel");
    assert_eq!(liquidated_markets(&logs), vec![M1], "M2 is halted: skipped");
    assert_eq!(adls(&logs), vec![(ALICE, BOB, M1, 10, px(30))], "at the mark: M2 is unpriced");
    assert_eq!(wallet(&mut ctx, ALICE), usd(-250), "the deficit waits on the account");
    assert_eq!(pos(&mut ctx, ALICE, M2).amount, 10, "the halted leg is not closed");
    assert!(evs::<CrossLiquidationEnded>(&logs).is_empty());
    assert!(flagged(&mut ctx, ALICE));

    // While M2 is halted: its pushes, its drain and a manual liquidate through it do nothing; one
    // through M1 resumes the episode to the same skip.
    let logs = halted_push(&mut ctx, M2, px(50), 1_030);
    assert!(evs::<Liquidation>(&logs).is_empty());
    assert!(ok(&mut ctx, KEEPER, &drainDeferredWorkCall { marketId: M2 }.abi_encode()).is_empty());
    rejects(&mut ctx, KEEPER, &liquidate(ALICE, M2), "liquidate: market halted");
    let logs = ok(&mut ctx, KEEPER, &liquidate(ALICE, M1));
    assert!(evs::<Liquidation>(&logs).is_empty() && evs::<Adl>(&logs).is_empty());
    assert_eq!(pos(&mut ctx, ALICE, M2).amount, 10);
    assert!(flagged(&mut ctx, ALICE));
    ledger.check(&mut ctx, "while M2 is halted");

    // Resumed: M2's own first tick finishes the episode.
    set_market_status(&mut ctx, M2, TRADING_STATUS_NORMAL);
    let logs = tick_at(&mut ctx, M2, px(90), 1_045);
    ledger.check(&mut ctx, "after M2's tick");
    assert_eq!(liquidated_markets(&logs), vec![M2]);
    assert!(evs::<CrossLiquidationStarted>(&logs).is_empty(), "the same episode, resumed");
    assert_eq!(evs::<CrossLiquidationEnded>(&logs).len(), 1);
    assert_eq!(pos(&mut ctx, ALICE, M2).amount, 0);
    assert!(!flagged(&mut ctx, ALICE));
    let w = wallet(&mut ctx, ALICE);
    assert!((0..usd(1)).contains(&w), "{w}");
}

/// **A global halt freezes every market: no episode starts anywhere.** The same account; with the
/// GLOBAL status halted, M1's feed pushes $30 — recorded, M1's mark frozen at $100, nothing
/// liquidated, ALICE not flagged — and `liquidate` is refused through either market. Resumed, M1's
/// tick at $30 runs the episode as on any day: M1 and then M2 closed (M2's mark, ticked 30 s
/// before, is fresh), the flag ended.
#[test]
fn a_global_halt_starts_no_episode_until_it_lifts() {
    let mut ctx = make_ctx();
    longs_on_m1_and_m2(&mut ctx, usd(450));
    ctx.block.timestamp = U256::from(1_000);
    let ledger = Ledger::open(&mut ctx);
    tick_at(&mut ctx, M2, px(90), 1_000);
    set_global_status(&mut ctx, TRADING_STATUS_HALTED);

    let logs = halted_push(&mut ctx, M1, px(30), 1_015);
    assert!(evs::<Liquidation>(&logs).is_empty());
    assert!(evs::<CrossLiquidationStarted>(&logs).is_empty());
    assert!(!flagged(&mut ctx, ALICE));
    assert_eq!((pos(&mut ctx, ALICE, M1).amount, pos(&mut ctx, ALICE, M2).amount), (10, 10));
    for m in [M1, M2] {
        rejects(&mut ctx, KEEPER, &liquidate(ALICE, m), "liquidate: market halted");
    }
    ledger.check(&mut ctx, "while halted");

    set_global_status(&mut ctx, TRADING_STATUS_NORMAL);
    let logs = tick_at(&mut ctx, M1, px(30), 1_030);
    ledger.check(&mut ctx, "after the resume");
    assert_eq!(liquidated_markets(&logs), vec![M1, M2]);
    assert_eq!((pos(&mut ctx, ALICE, M1).amount, pos(&mut ctx, ALICE, M2).amount), (0, 0));
    assert!(!flagged(&mut ctx, ALICE));
}

/// **A continuation is never recorded on a HALTED market** — its drain does nothing while it is
/// halted, so the episode's work would wait out the halt. ALICE, under cross maintenance at the
/// stored $100 marks (`E = $300 < Σ MM = $500`), holds longs of 10 on M1 and 20 on M2 and an order
/// in each of the three markets; M2 is then halted. An episode through M3 (where she holds no
/// position, so the close order is by `MM` descending: M2 first) with a budget of 2 cancels M1's
/// and M2's orders and runs out at M3's: the continuation skips halted M2 and lands on M1.
#[test]
fn an_out_of_budget_episode_records_its_continuation_past_a_halted_market() {
    let mut ctx = make_ctx();
    trade(&mut ctx, M1, ALICE, BOB, BUY, px(100), 10);
    trade(&mut ctx, M2, ALICE, CAROL, BUY, px(100), 20);
    for m in MARKETS {
        rest(&mut ctx, ALICE, m, BUY, px(50), 1);
    }
    set_wallet(&mut ctx, ALICE, usd(300));
    set_market_status(&mut ctx, M2, TRADING_STATUS_HALTED);
    let ledger = Ledger::open(&mut ctx);
    assert!(fold(&mut ctx, ALICE).below_cross_maintenance());

    let out = budgeted_episode(&mut ctx, ALICE, M3, 2);
    ledger.check(&mut ctx, "after the budgeted episode");
    assert_eq!(out, CrossLiquidationOutcome::Liquidated { ended: false });
    assert!(flagged(&mut ctx, ALICE));
    assert_eq!(storage::book_order_count(&mut ctx, ALICE, M2).unwrap(), 0, "a halted cancel");
    assert_eq!(storage::book_order_count(&mut ctx, ALICE, M3).unwrap(), 1, "out of budget");
    assert_eq!(
        (deferred_of(&mut ctx, M1), deferred_of(&mut ctx, M2), deferred_of(&mut ctx, M3)),
        (1, 0, 0),
        "the continuation skips halted M2"
    );
}

/// **A resumed market's frozen mark ages from the tick that computed it, not from the halted pushes
/// that kept its INDEX fresh** (owner rule Q10). The first test's scene: M2 ticks $90 at 1_000
/// (window 990) and is halted; M1's tick at $30 (1_015) starts the episode, closes M1 and skips
/// halted M2. M2's feed keeps pushing through the halt, to 1_090 (window 1_080): its index is
/// fresh, its mark 100 s old — past `STALE_MULT × 15 = 45` s. M2 resumes at 1_090, and before its
/// next push a keeper's `liquidate(ALICE, M1)` — and one through M2 itself — resumes the episode
/// and SKIPS M2's leg as stale: nothing is closed or ADL'd at the frozen mark, the flag stays. M2's
/// own first push ($90 at 1_105) recomputes the mark and finishes the episode.
#[test]
fn a_resumed_markets_frozen_mark_ages_from_its_last_tick_not_from_its_halted_pushes() {
    let mut ctx = make_ctx();
    longs_on_m1_and_m2(&mut ctx, usd(450));
    ctx.block.timestamp = U256::from(1_000);
    let ledger = Ledger::open(&mut ctx);

    tick_at(&mut ctx, M2, px(90), 1_000);
    set_market_status(&mut ctx, M2, TRADING_STATUS_HALTED);
    halted_push(&mut ctx, M2, px(60), 1_015);
    let logs = tick_at(&mut ctx, M1, px(30), 1_015);
    assert_eq!(liquidated_markets(&logs), vec![M1], "M2 is halted: skipped");
    assert!(flagged(&mut ctx, ALICE));
    for ts in [1_030, 1_045, 1_060, 1_075, 1_090] {
        halted_push(&mut ctx, M2, px(60), ts);
    }
    let s = storage::load_index_price_state(&mut ctx, M2).unwrap();
    assert_eq!((s.timestamp, s.mark_ts()), (1_080, 990), "the index fresh, the mark 100 s old");

    set_market_status(&mut ctx, M2, TRADING_STATUS_NORMAL);
    for through in [M1, M2] {
        let logs = ok(&mut ctx, KEEPER, &liquidate(ALICE, through));
        assert!(
            evs::<Liquidation>(&logs).is_empty() && evs::<Adl>(&logs).is_empty(),
            "through market {through}: M2's leg was closed at its 100 s old frozen mark"
        );
        assert_eq!(pos(&mut ctx, ALICE, M2).amount, 10, "through market {through}");
        assert!(flagged(&mut ctx, ALICE));
        assert!(evs::<CrossLiquidationEnded>(&logs).is_empty());
    }
    ledger.check(&mut ctx, "after the keeper's calls");

    // M2's own first push recomputes the mark and finishes the episode.
    let logs = tick_at(&mut ctx, M2, px(90), 1_105);
    ledger.check(&mut ctx, "after M2's tick");
    assert_eq!(liquidated_markets(&logs), vec![M2]);
    assert!(evs::<CrossLiquidationStarted>(&logs).is_empty(), "the same episode, resumed");
    assert_eq!(evs::<CrossLiquidationEnded>(&logs).len(), 1);
    assert_eq!(pos(&mut ctx, ALICE, M2).amount, 0);
    assert!(!flagged(&mut ctx, ALICE));
    let w = wallet(&mut ctx, ALICE);
    assert!((0..usd(1)).contains(&w), "{w}");
}

/// **After a GLOBAL resume the first market to tick does not close another market's long-frozen
/// leg.** M2 ticks $90 at 1_000 (window 990); everything is halted; M1's feed pushes $30 (1_015)
/// and M2's keeps pushing $90 through 1_075 (window 1_065) — its index fresh, its mark 100 s old by
/// 1_090. The global status returns to normal and M1 ticks first ($30 at 1_090): the episode
/// starts there, closes M1 — by ADL at the MARK, M2's leg being unpriced — and skips M2 as stale;
/// the flag stays. M2's own first push (1_105) closes it and ends the episode.
#[test]
fn after_a_global_resume_the_first_tick_skips_a_leg_whose_frozen_mark_is_stale() {
    let mut ctx = make_ctx();
    longs_on_m1_and_m2(&mut ctx, usd(450));
    ctx.block.timestamp = U256::from(1_000);
    let ledger = Ledger::open(&mut ctx);
    tick_at(&mut ctx, M2, px(90), 1_000);
    set_global_status(&mut ctx, TRADING_STATUS_HALTED);
    halted_push(&mut ctx, M1, px(30), 1_015);
    for ts in [1_015, 1_030, 1_045, 1_060, 1_075] {
        halted_push(&mut ctx, M2, px(90), ts);
    }
    assert!(!flagged(&mut ctx, ALICE));
    let s = storage::load_index_price_state(&mut ctx, M2).unwrap();
    assert_eq!((s.timestamp, s.mark_ts()), (1_065, 990));

    set_global_status(&mut ctx, TRADING_STATUS_NORMAL);
    let logs = tick_at(&mut ctx, M1, px(30), 1_090);
    ledger.check(&mut ctx, "after M1's tick");
    assert_eq!(evs::<CrossLiquidationStarted>(&logs).len(), 1);
    assert_eq!(liquidated_markets(&logs), vec![M1], "M2's frozen mark is stale: skipped");
    assert_eq!(adls(&logs), vec![(ALICE, BOB, M1, 10, px(30))], "at the mark: M2 is unpriced");
    assert_eq!(wallet(&mut ctx, ALICE), usd(-250), "the deficit waits on the account");
    assert_eq!(pos(&mut ctx, ALICE, M2).amount, 10, "the stale leg is not closed");
    assert!(evs::<CrossLiquidationEnded>(&logs).is_empty());
    assert!(flagged(&mut ctx, ALICE));

    let logs = tick_at(&mut ctx, M2, px(90), 1_105);
    ledger.check(&mut ctx, "after M2's tick");
    assert_eq!(liquidated_markets(&logs), vec![M2]);
    assert!(evs::<CrossLiquidationStarted>(&logs).is_empty(), "the same episode, resumed");
    assert_eq!(evs::<CrossLiquidationEnded>(&logs).len(), 1);
    assert_eq!(pos(&mut ctx, ALICE, M2).amount, 0);
    assert!(!flagged(&mut ctx, ALICE));
}
