//! v47 — **`updateIndexPrices`** (`docs/perpdex-v47-batch-price-spec.md`), on this suite's
//! three-market fixture: every price, then every market's stops, then every market's liquidations.
//!
//! Two scenes. The scripted ones hold ALICE's cross account over M1 and M2, where the order of the
//! stages decides who is liquidated. [`three_markets`] gives each market a pair of accounts of its own
//! and work in every leg of its sweep, so there the batch must equal the single pushes, and a step
//! that faults must leave the other markets exactly as they would have been.

use super::*;
use crate::interface::IPerpDex::{
    AlgoOrderTriggered, FundingRateComputed, IndexPriceStepSkipped, MarkPriceUpdated,
    setMarketStatusCall, SweepBacklog, updateIndexPricesCall,
};

/// The first pushes, on the 15 s grid and clear of the fixture's genesis-block marks.
const T0: u64 = 1_000_005;
const P: u64 = 15;
const TRAILING: u8 = 4;

// ── helpers ──────────────────────────────────────────────────────────────────────────────────

fn at(ctx: &mut TestCtx, t: u64) {
    ctx.block.timestamp = U256::from(t);
}

fn input(stamp: u64, items: &[(u64, u64)]) -> Vec<u8> {
    updateIndexPricesCall {
        marketIds: items.iter().map(|i| i.0).collect(),
        indexPrices: items.iter().map(|i| i.1).collect(),
        timestamp: stamp,
    }
    .abi_encode()
}

/// An accepted batch by the oracle; its logs.
fn push(ctx: &mut TestCtx, stamp: u64, items: &[(u64, u64)]) -> Vec<Log> {
    ok(ctx, ADMIN, &input(stamp, items))
}

/// The same prices as single pushes, in the given order; their logs.
fn singles(ctx: &mut TestCtx, stamp: u64, items: &[(u64, u64)]) -> Vec<Log> {
    let mut logs = Vec::new();
    for &(m, price) in items {
        let one = updateIndexPriceCall { marketId: m, indexPrice: price, timestamp: stamp };
        logs.extend(ok(ctx, ADMIN, &one.abi_encode()));
    }
    logs
}

/// Clears the last traded prices, so that a mark is exactly the index pushed (books empty).
fn no_trades(ctx: &mut TestCtx) {
    for m in MARKETS {
        storage::save_last_traded_price(ctx, m, 0).unwrap();
    }
}

fn mark(ctx: &mut TestCtx, m: u64) -> u64 {
    storage::load_mark_price(ctx, m).unwrap()
}

fn deferred(ctx: &mut TestCtx, m: u64) -> bool {
    storage::load_market(ctx, m).unwrap().unwrap().deferred_work != 0
}

/// `(marketId, stage, reason)` of every skipped step.
fn skipped(logs: &[Log]) -> Vec<(u64, u8, String)> {
    evs::<IndexPriceStepSkipped>(logs)
        .into_iter()
        .map(|e| (e.marketId, e.stage, e.reason))
        .collect()
}

fn liquidated(logs: &[Log]) -> Vec<(Address, u64)> {
    evs::<Liquidation>(logs).into_iter().map(|l| (l.user, l.marketId)).collect()
}

/// A copy of `ctx` at a transaction boundary.
fn copy(ctx: &TestCtx) -> TestCtx {
    let mut c = ctx.clone();
    c.journal_mut().commit_tx();
    c
}

/// The block's net perp delta so far, by key.
fn delta(ctx: &TestCtx) -> Vec<(primitives::B256, Vec<u8>)> {
    let mut c = copy(ctx);
    let mut d: Vec<_> =
        c.journal_mut().take_perp_delta().into_iter().map(|(k, e)| (k, e.bytes)).collect();
    d.sort();
    d
}

/// `logs` as a multiset.
fn sorted(logs: &[Log]) -> Vec<String> {
    let mut v: Vec<String> = logs.iter().map(|l| format!("{l:?}")).collect();
    v.sort();
    v
}

/// `n` new accounts, each resting a one-contract bid on `m` at `price`.
fn one_lot_bids(ctx: &mut TestCtx, m: u64, price: u64, n: usize) {
    for i in 0..n {
        let mut b = [0xE1; 20];
        b[18..].copy_from_slice(&(i as u16).to_be_bytes());
        let u = Address::from(b);
        JournalTr::load_account(ctx.journal_mut(), u).unwrap();
        set_wallet(ctx, u, usd(1_000));
        rest(ctx, u, m, BUY, price, 1);
    }
}

// ── ALICE's cross account over two markets ───────────────────────────────────────────────────

/// ALICE CROSSED: `side` 10 of M1 and, against it (`hedge`) or with it, 10 of M2, both at $100, every
/// market pushed at `T0`; then the wallet `w`.
fn two_legs(side: u8, hedge: bool, w: i64) -> TestCtx {
    let mut ctx = make_ctx();
    at(&mut ctx, T0);
    for m in MARKETS {
        tick_at(&mut ctx, m, px(100), T0);
    }
    trade(&mut ctx, M1, ALICE, BOB, side, px(100), 10);
    let other = if hedge { 1 - side } else { side };
    trade(&mut ctx, M2, ALICE, CAROL, other, px(100), 10);
    set_wallet(&mut ctx, ALICE, w);
    no_trades(&mut ctx);
    ctx
}

/// **Spec §1 and §7.1.** Both markets move together, against the one leg and for the other. The
/// single push of M1 judges ALICE on one new price and one old one and liquidates her; the batch
/// does not, in either direction. And when only M1 moved, the batch liquidates her in that call.
#[test]
fn a_hedged_account_is_judged_on_both_new_prices() {
    // At $80 both legs: Σ MM = $266.67, E = w. After M1 alone: Σ MM = $300, E = w − $200.
    // At $120: $400 and w; after M1 alone $366.67 and w − $200.
    for (side, to, w) in [(BUY, px(80), usd(300)), (SELL, px(120), usd(450))] {
        let ctx = two_legs(side, true, w);
        let both = [(M1, to), (M2, to)];

        let mut one = copy(&ctx);
        at(&mut one, T0 + P);
        assert!(!liquidated(&singles(&mut one, T0 + P, &both)).is_empty(), "one by one");

        let mut all = copy(&ctx);
        let ledger = Ledger::open(&mut all);
        at(&mut all, T0 + P);
        let logs = push(&mut all, T0 + P, &both);
        assert!(liquidated(&logs).is_empty() && !flagged(&mut all, ALICE), "together");
        assert_eq!((mark(&mut all, M1), mark(&mut all, M2)), (to, to));
        assert_eq!(evs::<MarkPriceUpdated>(&logs).len(), logs.len(), "the prices and nothing else");
        ledger.check(&mut all, "the batch");

        let mut lost = copy(&ctx);
        let ledger = Ledger::open(&mut lost);
        at(&mut lost, T0 + P);
        let logs = push(&mut lost, T0 + P, &[(M1, to), (M2, px(100))]);
        assert_eq!(liquidated(&logs).first(), Some(&(ALICE, M1)), "a real loss");
        ledger.check(&mut lost, "a real loss");
    }
}

/// **Spec §3 and §7.6.** ALICE holds a stop on M2 only. At the new prices she is below maintenance
/// with both legs and above it without the M2 one: the stop fires before M1's liquidation sweep
/// could start, so nothing is liquidated.
#[test]
fn a_stop_in_a_later_market_runs_before_the_first_liquidation() {
    // At $80 both: E = $200. Σ MM = $266.67 with M2, $133.33 without it.
    let mut ctx = two_legs(BUY, false, usd(600));
    ok(&mut ctx, ALICE, &stop_sell(M2, px(90), 10));
    rest(&mut ctx, MAKER, M2, BUY, px(80), 10);
    no_trades(&mut ctx);

    let mut bare = copy(&ctx);
    let id = storage::load_user_algo_orders(&mut bare, ALICE, M2).unwrap()[0];
    let cancel = crate::interface::IPerpDex::cancelAlgoOrderCall { algoId: id.into(), marketId: M2 };
    ok(&mut bare, ALICE, &cancel.abi_encode());

    for (ctx, saved) in [(&mut ctx, true), (&mut bare, false)] {
        let ledger = Ledger::open(ctx);
        at(ctx, T0 + P);
        let logs = push(ctx, T0 + P, &[(M1, px(80)), (M2, px(80))]);
        assert_eq!(evs::<AlgoOrderTriggered>(&logs).len(), usize::from(saved));
        assert_eq!(liquidated(&logs).is_empty(), saved, "with the stop: {saved}");
        assert_eq!(pos(ctx, ALICE, M1).amount, if saved { 10 } else { 0 });
        assert_eq!(pos(ctx, ALICE, M2).amount, if saved { 0 } else { 10 });
        ledger.check(ctx, "the batch");
    }
}

/// **Spec §4 and §7.2.** M2 is missing from the call. ALICE is judged on its old price, and its leg is
/// closed at it while the mark is at most 3 intervals old; past that the leg stays open, reported by
/// `SweepBacklog` bit 5. M1 is not held up either way.
#[test]
fn a_missing_market_is_judged_and_closed_at_its_old_price_up_to_three_intervals() {
    // At M1 $60: E = $20 against Σ MM = $266.67, and against $166.67 once M1 is closed.
    for age in [15, 45, 60, 75, 90] {
        let mut ctx = two_legs(BUY, false, usd(420));
        let ledger = Ledger::open(&mut ctx);
        at(&mut ctx, T0 + age);
        let logs = push(&mut ctx, T0 + age, &[(M1, px(60)), (M3, px(100))]);
        let closed = age <= 45;
        let want = if closed { vec![(ALICE, M1), (ALICE, M2)] } else { vec![(ALICE, M1)] };
        assert_eq!(liquidated(&logs), want, "M2 {age} s old");
        assert_eq!(pos(&mut ctx, ALICE, M2).amount, if closed { 0 } else { 10 });
        if closed {
            assert!(adls(&logs).contains(&(ALICE, CAROL, M2, 10, px(100))), "at the old price");
        }
        let stale: Vec<_> = evs::<SweepBacklog>(&logs).iter().map(|b| b.deferredLegs).collect();
        let bit = vec![crate::interface::SWEEP_LEG_STALE_MARK];
        assert_eq!(stale, if closed { vec![] } else { bit });
        assert_eq!((mark(&mut ctx, M2), mark(&mut ctx, M3)), (px(100), px(100)));
        ledger.check(&mut ctx, "the batch");
    }
}

/// **Spec §4, the exemption.** An old stamp accepted late: every mark the call computes is 200 s old
/// at once. M1's sweep closes both legs all the same, M2's included, whose own sweep has not run
/// yet, and passes nothing over (`SweepBacklog` bit 5). With M2 not in the call, its leg is as old
/// and stays open.
#[test]
fn every_mark_of_the_call_is_exempt_from_the_three_interval_rule() {
    for listed in [true, false] {
        let mut ctx = two_legs(BUY, false, usd(420));
        at(&mut ctx, T0 + P + 200);
        let mut items = vec![(M1, px(60)), (M2, px(100))];
        items.truncate(1 + usize::from(listed));
        let logs = push(&mut ctx, T0 + P, &items);
        let want = if listed { vec![(ALICE, M1), (ALICE, M2)] } else { vec![(ALICE, M1)] };
        assert_eq!(liquidated(&logs), want);
        assert_eq!(flagged(&mut ctx, ALICE), !listed);
        let rows: Vec<_> =
            evs::<SweepBacklog>(&logs).iter().map(|b| (b.marketId, b.deferredLegs)).collect();
        let passed = vec![(M1, crate::interface::SWEEP_LEG_STALE_MARK)];
        assert_eq!(rows, if listed { vec![] } else { passed });
    }
}

/// **Spec §3, "each stage reads the market record again".** M1's sweep runs an episode that leaves
/// work in M2 (128 makers stop its IOC there), so it sets M2's `deferred_work` after M2's price step
/// and stops step. M2's own liquidation step then finds the bit, goes on with the episode and settles
/// the bit itself.
#[test]
fn a_continuation_left_in_a_later_market_is_that_markets_own_step() {
    let mut ctx = two_legs(BUY, false, WALLET);
    let cap = crate::trading::MAX_LIQUIDATION_MAKER_ACCOUNTS;
    // Ten more makers than one IOC walks, one contract each, and ALICE's M2 leg as large.
    trade(&mut ctx, M2, ALICE, CAROL, BUY, px(100), cap as u64);
    one_lot_bids(&mut ctx, M2, px(100), cap + 10);
    set_wallet(&mut ctx, ALICE, usd(420));
    no_trades(&mut ctx);
    assert_eq!(pos(&mut ctx, ALICE, M2).amount, cap as i64 + 10);

    at(&mut ctx, T0 + P);
    let logs = push(&mut ctx, T0 + P, &[(M1, px(60)), (M2, px(100))]);
    // M1's episode closed M1 and all but ten contracts of M2, whose own step closed those.
    let closes: Vec<_> =
        evs::<Liquidation>(&logs).iter().map(|l| (l.user, l.marketId, l.amount)).collect();
    assert_eq!(closes, [(ALICE, M1, 10), (ALICE, M2, cap as i64 + 10), (ALICE, M2, 10)]);
    assert_eq!((pos(&mut ctx, ALICE, M2).amount, flagged(&mut ctx, ALICE)), (0, false));
    let rows: Vec<_> =
        evs::<SweepBacklog>(&logs).iter().map(|b| (b.marketId, b.moreRemaining)).collect();
    assert_eq!(rows, [(M2, false)], "M2's step found the bit and cleared it");
    assert!(!deferred(&mut ctx, M1) && !deferred(&mut ctx, M2));
}

// ── Three markets, no shared account ─────────────────────────────────────────────────────────

/// `(long, short)` of each market of [`three_markets`]. ALICE is CROSSED, the others ISOLATED.
const PAIRS: [(u64, Address, Address); 3] =
    [(M1, CAROL, MAKER), (M2, KEEPER, BOB), (M3, ALICE, ADMIN)];

/// The crash of [`three_markets`]: each market's new index.
const CRASH: [(u64, u64); 3] = [(M1, px(68)), (M2, px(67)), (M3, px(66))];

/// The crash's window: M1's funding epoch ends in it.
const CRASH_AT: u64 = T0 + 60;

/// Three markets that share no account, each with work for every leg of its sweep at [`CRASH`]: a
/// long of 10 @ $100 below maintenance, a stop of its (trailing on M2) that sells 2, a bid stranded
/// above the band, and bids for 4 in it, so that the liquidation also reaches ADL. M1's funding epoch
/// ends with the crash, and every `deferred_work` bit is set, as an earlier sweep would leave it.
fn three_markets() -> TestCtx {
    let mut ctx = make_ctx();
    at(&mut ctx, T0);
    set_wallet(&mut ctx, ADMIN, WALLET);
    set_type(&mut ctx, ADMIN, M3, ISOLATED);
    for (m, long, short) in PAIRS {
        let mut mk = storage::load_market(&mut ctx, m).unwrap().unwrap();
        mk.price_band_bps = 2_000;
        mk.liquidation_fee_rate_bps = 5_000;
        mk.funding_interval = if m == M1 { 60 } else { 0 };
        storage::save_market(&mut ctx, &mk).unwrap();
        tick_at(&mut ctx, m, px(100), T0);
        set_leverage(&mut ctx, long, m, 3);
        trade(&mut ctx, m, long, short, BUY, px(100), 10);
        rest(&mut ctx, short, m, BUY, px(95), 1);
        rest(&mut ctx, short, m, BUY, px(66), 4);
        let stop = placeAlgoOrderCall {
            algoType: 0,
            marketId: m,
            side: SELL,
            orderType: if m == M2 { TRAILING } else { 1 },
            triggerPrice: if m == M2 { 0 } else { px(90) },
            price: if m == M2 { 1_000 } else { 0 },
            quantity: 2,
            tif: 0,
            workingType: 0,
            clientAlgoId: FixedBytes::default(),
            flags: RO,
        };
        ok(&mut ctx, long, &stop.abi_encode());
        storage::save_deferred_work(&mut ctx, m, true).unwrap();
    }
    set_wallet(&mut ctx, ALICE, usd(350));
    at(&mut ctx, CRASH_AT);
    ctx.journal_mut().commit_tx();
    ctx
}

/// The scene does what it says: every leg of every sweep has work, in stage order.
#[test]
fn the_stages_run_in_order_and_each_through_all_markets() {
    let mut ctx = three_markets();
    let ledger = Ledger::open(&mut ctx);
    let logs = push(&mut ctx, CRASH_AT, &CRASH);
    ledger.check(&mut ctx, "the batch");
    assert!(skipped(&logs).is_empty());

    let first = |t: primitives::B256| logs.iter().position(|l| l.data.topics()[0] == t).unwrap();
    let last = |t: primitives::B256| logs.iter().rposition(|l| l.data.topics()[0] == t).unwrap();
    let marks: Vec<u64> = evs::<MarkPriceUpdated>(&logs).iter().map(|e| e.marketId).collect();
    assert_eq!(marks, MARKETS, "ascending");
    assert_eq!(evs::<FundingRateComputed>(&logs).len(), 1, "M1's epoch ended");
    assert_eq!(first(FundingRateComputed::SIGNATURE_HASH), 1, "right after M1's mark");
    assert_eq!(last(MarkPriceUpdated::SIGNATURE_HASH), 3, "the four price rows come first");
    let expired: Vec<_> =
        evs::<OrderCancelled>(&logs).iter().filter(|c| c.reason == 4).map(|c| c.marketId).collect();
    let fired: Vec<_> = evs::<AlgoOrderTriggered>(&logs).iter().map(|e| e.marketId).collect();
    assert_eq!((expired, fired), (MARKETS.to_vec(), MARKETS.to_vec()));
    assert!(last(AlgoOrderTriggered::SIGNATURE_HASH) < first(CrossLiquidationStarted::SIGNATURE_HASH));
    assert!(last(AlgoOrderTriggered::SIGNATURE_HASH) < first(Liquidation::SIGNATURE_HASH));
    assert_eq!(liquidated(&logs), [(CAROL, M1), (KEEPER, M2), (ALICE, M3)]);
    let adl: Vec<u64> = evs::<Adl>(&logs).iter().map(|a| a.marketId).collect();
    assert_eq!(adl, MARKETS, "every close left a rest to ADL");
    let rows: Vec<_> =
        evs::<SweepBacklog>(&logs).iter().map(|b| (b.marketId, b.moreRemaining)).collect();
    assert_eq!(rows, [(M1, false), (M2, false), (M3, false)], "each clears the bit it found");
}

/// **Spec §7.3.** A batch of one market is the single push: the same state, the same logs, the price
/// events moved before the sweep's.
#[test]
fn a_batch_of_one_market_is_the_single_push() {
    for item in CRASH {
        let ctx = three_markets();
        let (mut one, mut batch) = (copy(&ctx), copy(&ctx));
        let a = singles(&mut one, CRASH_AT, &[item]);
        let b = push(&mut batch, CRASH_AT, &[item]);
        assert_eq!(delta(&one), delta(&batch), "{item:?}");
        // The single push: sweep, prices, `SweepBacklog`. The batch: prices, sweep, `SweepBacklog`.
        let prices = [MarkPriceUpdated::SIGNATURE_HASH, FundingRateComputed::SIGNATURE_HASH];
        let (mut want, rest): (Vec<Log>, Vec<Log>) =
            a.into_iter().partition(|l| prices.contains(&l.data.topics()[0]));
        want.extend(rest);
        assert_eq!(b, want, "{item:?}");
    }
}

/// **Spec §7.4.** With no account in two markets, the batch is the single pushes in the same order.
#[test]
fn a_batch_over_disjoint_accounts_is_the_single_pushes() {
    let ctx = three_markets();
    let (mut one, mut batch) = (copy(&ctx), copy(&ctx));
    let a = singles(&mut one, CRASH_AT, &CRASH);
    let b = push(&mut batch, CRASH_AT, &CRASH);
    assert_eq!(delta(&one), delta(&batch));
    // `InsuranceFundChanged.newBalance` follows the order of the liquidations, which is the same.
    assert_eq!(sorted(&a), sorted(&b));
}

/// **Spec §7.7.** One stamp, three `priceUpdateInterval`s: each market floors it to its own grid, so
/// the windows differ, the funding epochs of M1 and M2 both end, and M3 (120 s) is not newer and
/// stays silent. The state is that of the single pushes.
#[test]
fn each_market_keeps_its_own_interval_and_funding_epoch() {
    let mut ctx = make_ctx();
    at(&mut ctx, T0);
    for (m, interval, funding) in [(M1, 15, 60), (M2, 20, 60), (M3, 120, 0)] {
        let mut mk = storage::load_market(&mut ctx, m).unwrap().unwrap();
        (mk.price_update_interval, mk.funding_interval) = (interval, funding);
        storage::save_market(&mut ctx, &mk).unwrap();
        tick_at(&mut ctx, m, px(100), T0);
    }
    let windows = |ctx: &mut TestCtx| {
        MARKETS.map(|m| storage::load_index_price_state(ctx, m).unwrap().timestamp)
    };
    assert_eq!(windows(&mut ctx), [T0, 1_000_000, 999_960]);
    at(&mut ctx, T0 + 62);
    ctx.journal_mut().commit_tx();

    let items = MARKETS.map(|m| (m, px(101)));
    let mut one = copy(&ctx);
    singles(&mut one, T0 + 61, &items);
    let logs = push(&mut ctx, T0 + 61, &items);
    assert_eq!(windows(&mut ctx), [T0 + 60, 1_000_060, 999_960]);
    let marks: Vec<_> =
        evs::<MarkPriceUpdated>(&logs).iter().map(|e| (e.marketId, e.priceWindowTs)).collect();
    assert_eq!(marks, [(M1, T0 + 60), (M2, 1_000_060)]);
    let epochs: Vec<_> =
        evs::<FundingRateComputed>(&logs).iter().map(|e| (e.marketId, e.timestamp)).collect();
    assert_eq!(epochs, marks, "both epochs ended, each at its own window");
    assert_eq!(delta(&ctx), delta(&one));
}

/// **Spec §2.** The refusals of the whole call, each write-free, and their order: every input below
/// also has the mistakes that are judged after its own.
#[test]
fn a_mistake_of_the_sender_refuses_the_whole_call() {
    let mut ctx = make_ctx();
    at(&mut ctx, T0);
    let far = T0 + 61;
    let raw = |ids: Vec<u64>, prices: Vec<u64>, timestamp: u64| {
        updateIndexPricesCall { marketIds: ids, indexPrices: prices, timestamp }.abi_encode()
    };
    let good = raw(vec![M1, M2], vec![px(100); 2], T0);
    let mut bad_offset = good.clone();
    bad_offset[4 + 31] += 0x20;
    let mut long_word = good.clone();
    // The price array claims 2^32 − 1 elements.
    long_word[4 + 0x60 + 0x60 + 28..4 + 0x60 + 0x60 + 32].copy_from_slice(&[0xff; 4]);
    for bytes in [&good[..4], &good[..good.len() - 1], &bad_offset[..], &long_word[..]] {
        for caller in [ADMIN, ALICE] {
            rejects(&mut ctx, caller, bytes, "updateIndexPrices: invalid calldata");
        }
    }
    let not_oracle = "not authorised: caller is not oracle";
    rejects(&mut ctx, ALICE, &raw(vec![], vec![1], far), not_oracle);
    let count = "updateIndexPrices: expected 1 to 16 markets";
    rejects(&mut ctx, ADMIN, &raw(vec![], vec![1], far), count);
    rejects(&mut ctx, ADMIN, &raw(vec![M1; 17], vec![1], far), count);
    let differ = "updateIndexPrices: marketIds and indexPrices differ in length";
    rejects(&mut ctx, ADMIN, &raw(vec![M2, M1], vec![1], far), differ);
    rejects(&mut ctx, ADMIN, &raw(vec![M2, M1], vec![1; 3], far), differ);
    let order = "updateIndexPrices: marketIds must be strictly ascending";
    rejects(&mut ctx, ADMIN, &raw(vec![M2, M1], vec![1; 2], far), order);
    rejects(&mut ctx, ADMIN, &raw(vec![M1, M1], vec![1; 2], far), order);
    let future = "updateIndexPrices: timestamp is more than 60 s ahead of the block";
    rejects(&mut ctx, ADMIN, &raw(vec![M1, 99], vec![0; 2], far), future);
    assert!(future.contains(&crate::risk::MAX_ORACLE_FUTURE_SKEW_SECS.to_string()));
    // 60 s ahead passes, and 16 ids do, unknown ones included.
    let ids: Vec<u64> = (1..=16).collect();
    let logs = ok(&mut ctx, ADMIN, &raw(ids, vec![px(100); 16], T0 + 60));
    assert_eq!((evs::<MarkPriceUpdated>(&logs).len(), skipped(&logs).len()), (3, 13));
}

/// **Spec §2, the gas**: 20_000 and 50_000 per market, from the pre-decode length; the floor alone for
/// a call its lengths refuse. A gas limit below the charge is `OutOfGas` before anything runs.
#[test]
fn the_gas_is_one_push_per_market_on_the_batch_envelope() {
    let mut ctx = make_ctx();
    at(&mut ctx, T0);
    let items = |n: u64| (1..=n).map(|m| (m, px(100))).collect::<Vec<_>>();
    for (bytes, want) in [
        (input(T0, &items(1)), 70_000),
        (input(T0, &items(6)), 320_000),
        (input(T0, &items(16)), 820_000),
        (input(T0, &items(17)), 20_000),
        (input(T0, &[]), 20_000),
        (updateIndexPricesCall { marketIds: vec![1, 2], indexPrices: vec![1], timestamp: T0 }
            .abi_encode(), 20_000),
        (updateIndexPricesCall::SELECTOR.to_vec(), 20_000),
    ] {
        assert_eq!(call(&mut ctx, ADMIN, &bytes).gas_used, want);
        let _ = JournalTr::take_logs(ctx.journal_mut());
        let writes = ctx.perp_write_count();
        let short =
            run_perp_dex_call(&bytes, want - 1, ADMIN, U256::ZERO, false, &mut ctx).unwrap_err();
        assert!(matches!(short, crate::PerpError::OutOfGas), "{short:?}");
        assert_eq!(ctx.perp_write_count(), writes);
    }
}

/// **Spec §5 and §7.5.** Refused, unknown and halted beside a good market: each concerns itself
/// alone. A refusal is no engine fault: the strict skip check of these tests stays silent.
#[test]
fn a_refused_price_skips_only_its_own_market() {
    let base = three_markets();
    for bad in [0, 100_000_001] {
        let mut ctx = copy(&base);
        ok(&mut ctx, ADMIN, &setMarketStatusCall { marketId: M3, status: 2 }.abi_encode());
        let (m1, m3) = (mark(&mut ctx, M1), mark(&mut ctx, M3));
        let logs = push(&mut ctx, CRASH_AT, &[(M1, bad), CRASH[1], CRASH[2], (77, px(1))]);
        let refused = if bad == 0 {
            "updateIndexPrice: indexPrice must be > 0"
        } else {
            "updateIndexPrice: indexPrice exceeds market maximum"
        };
        let want = [(M1, 0, refused.to_string()), (77, 0, "updateIndexPrice: unknown market".into())];
        assert_eq!(skipped(&logs), want);
        // The refused market is untouched, the halted one records its index at the frozen mark.
        assert_eq!((mark(&mut ctx, M1), mark(&mut ctx, M3)), (m1, m3));
        let state = |ctx: &mut TestCtx, m| {
            let s = storage::load_index_price_state(ctx, m).unwrap();
            (s.index_price, s.timestamp, s.mark_ts())
        };
        assert_eq!(state(&mut ctx, M1), (px(100), T0, T0));
        assert_eq!(state(&mut ctx, M3), (CRASH[2].1, CRASH_AT, T0));
        // Only M2 has stops and liquidations.
        let marks: Vec<u64> = evs::<MarkPriceUpdated>(&logs).iter().map(|e| e.marketId).collect();
        assert_eq!(marks, [M2, M3]);
        assert_eq!(evs::<AlgoOrderTriggered>(&logs).iter().map(|e| e.marketId).collect::<Vec<_>>(), [M2]);
        assert_eq!(liquidated(&logs), [(KEEPER, M2)]);
        // A step that was skipped or had nothing to run leaves the bit alone.
        assert_eq!(MARKETS.map(|m| deferred(&mut ctx, m)), [true, false, true]);
    }
}

/// **Spec §4 and §7.9.** The round is sent again after a call that priced M1 and M3 only: they are
/// not newer, so nothing of theirs runs again, and M2 catches up. The state is that of one round.
#[test]
fn a_repeated_round_only_works_on_the_markets_that_were_missing() {
    let base = three_markets();
    let mut whole = copy(&base);
    push(&mut whole, CRASH_AT, &CRASH);

    let mut ctx = copy(&base);
    push(&mut ctx, CRASH_AT, &[CRASH[0], CRASH[2]]);
    let logs = push(&mut ctx, CRASH_AT, &CRASH);
    assert_eq!(evs::<MarkPriceUpdated>(&logs).iter().map(|e| e.marketId).collect::<Vec<_>>(), [M2]);
    assert_eq!(liquidated(&logs), [(KEEPER, M2)]);
    assert_eq!(delta(&ctx), delta(&whole));
    // And once more: nothing at all.
    let writes = ctx.perp_write_count();
    assert!(push(&mut ctx, CRASH_AT + 14, &CRASH).is_empty());
    assert_eq!(ctx.perp_write_count(), writes);
}

/// `SweepBacklog` tells the bit after the market's own sweep. M1's finds nothing to do and clears
/// its bit; then M2's sweep ADLs KEEPER against ALICE, which takes her below maintenance, and her
/// episode there stops in M1 on the maker cap and sets the bit again.
#[test]
fn a_later_sweep_can_set_the_bit_of_a_market_already_reported() {
    let cap = crate::trading::MAX_LIQUIDATION_MAKER_ACCOUNTS;
    let mut ctx = make_ctx();
    at(&mut ctx, T0);
    for m in MARKETS {
        tick_at(&mut ctx, m, px(100), T0);
    }
    // M2: KEEPER ISOLATED long 100 at 3x, first in the registry, so the sweep judges her first;
    // ALICE CROSSED short 109. M1: ALICE long `cap` + 10.
    set_leverage(&mut ctx, KEEPER, M2, 3);
    trade(&mut ctx, M2, KEEPER, BOB, BUY, px(100), 1);
    trade(&mut ctx, M2, ALICE, KEEPER, SELL, px(100), 99);
    trade(&mut ctx, M2, ALICE, CAROL, SELL, px(100), 10);
    trade(&mut ctx, M1, ALICE, BOB, BUY, px(100), cap as u64 + 10);
    one_lot_bids(&mut ctx, M1, px(97), cap + 10);
    // At M2 $40: E = $3,100 against Σ MM = $3,026.67. Once 100 of her short is closed at KEEPER's
    // bankruptcy price of $66.67 instead: $433 against $2,360.
    set_wallet(&mut ctx, ALICE, usd(-3_440));
    no_trades(&mut ctx);
    storage::save_deferred_work(&mut ctx, M1, true).unwrap();
    at(&mut ctx, T0 + P);
    let logs = push(&mut ctx, T0 + P, &[(M1, px(100)), (M2, px(40))]);
    assert_eq!(liquidated(&logs), [(KEEPER, M2), (ALICE, M2), (ALICE, M1)]);
    assert_eq!(pos(&mut ctx, ALICE, M1).amount, 10);
    let rows: Vec<_> =
        evs::<SweepBacklog>(&logs).iter().map(|b| (b.marketId, b.moreRemaining)).collect();
    assert_eq!(rows, [(M1, false)]);
    assert!(deferred(&mut ctx, M1), "set after the row");
    // The work is not lost: a drain finds it.
    let logs = ok(&mut ctx, MAKER, &drainDeferredWorkCall { marketId: M1 }.abi_encode());
    assert_eq!(liquidated(&logs), [(ALICE, M1)]);
    assert_eq!(pos(&mut ctx, ALICE, M1).amount, 0);
}

// ── Faults ───────────────────────────────────────────────────────────────────────────────────

/// Runs `f` with engine faults allowed, and puts the process-wide skip counters back.
fn with_faults(f: impl FnOnce()) {
    let _lock = crate::trading::tests::lock_tripwire_counter();
    let _skip = crate::sweep_skip::allow_sweep_skip();
    let _backstop = crate::call::allow_backstop();
    let saved = crate::sweep_skip::snapshot();
    f();
    crate::sweep_skip::restore(&saved);
}

/// Makes `m`'s fixed-trigger price list undecodable: its stops step faults at every push.
fn corrupt_triggers(ctx: &mut TestCtx, m: u64) {
    storage::store_blob(ctx, perp_core::keys::algo_down_prices_key(m), &[1; 7]).unwrap();
}

/// A market whose stops step faults keeps a fresh price: it takes a new position while none of its
/// sweeps runs, and the same round sent again does not retry it. Under a single push its price goes
/// stale instead, and it is reduce-only.
#[test]
fn a_market_whose_stops_fault_stays_open_and_a_resend_does_not_retry_it() {
    with_faults(|| {
        let mut ctx = two_legs(BUY, true, WALLET);
        set_leverage(&mut ctx, KEEPER, M1, 3);
        trade(&mut ctx, M1, KEEPER, BOB, BUY, px(100), 10);
        no_trades(&mut ctx);
        corrupt_triggers(&mut ctx, M1);
        let now = T0 + 6 * P;
        at(&mut ctx, now);
        let open = order(M1, BUY, px(60), 1, GTC);

        let mut single = copy(&ctx);
        let one = updateIndexPriceCall { marketId: M1, indexPrice: px(60), timestamp: now };
        assert!(call(&mut single, ADMIN, &one.abi_encode()).reverted);
        let stale = "placeOrder: market price is stale; only reduce-only orders are accepted";
        rejects(&mut single, MAKER, &open, stale);

        let round = [(M1, px(60)), (M2, px(100))];
        let logs = push(&mut ctx, now, &round);
        assert_eq!(skipped(&logs).iter().map(|s| (s.0, s.1)).collect::<Vec<_>>(), [(M1, 1)]);
        assert_eq!(mark(&mut ctx, M1), px(60));
        assert!(push(&mut ctx, now, &round).is_empty(), "sent again");
        assert_eq!(pos(&mut ctx, KEEPER, M1).amount, 10, "below maintenance, not liquidated");
        ok(&mut ctx, MAKER, &open);
    });
}

/// The faulted market gets no liquidation sweep, but another market's sweep can still meet the
/// fault: ALICE's episode, started by M2's, cancels her orders in M1 and faults there. She is
/// quarantined.
#[test]
fn another_markets_sweep_can_still_meet_the_fault() {
    with_faults(|| {
        let mut ctx = two_legs(BUY, false, WALLET);
        ok(&mut ctx, ALICE, &stop_sell(M1, px(50), 10));
        set_wallet(&mut ctx, ALICE, usd(420));
        corrupt_triggers(&mut ctx, M1);
        at(&mut ctx, T0 + P);
        let logs = push(&mut ctx, T0 + P, &[(M1, px(60)), (M2, px(100))]);
        assert_eq!(skipped(&logs).iter().map(|s| (s.0, s.1)).collect::<Vec<_>>(), [(M1, 1)]);
        let items: Vec<_> = evs::<crate::interface::IPerpDex::SweepItemSkipped>(&logs)
            .iter()
            .map(|e| (e.user, e.marketId, e.kind, e.quarantined))
            .collect();
        assert_eq!(items, [(ALICE, M2, 1, true)]);
        assert!(liquidated(&logs).is_empty());
    });
}

/// 40 stops of M1 are due and its registry does not decode. The stops step fires its 30; the
/// liquidation step is rolled back, and with it the note that 10 are left. No drain does them (with
/// the bit set it would meet the same fault): the market's next push does.
#[test]
fn stops_left_on_a_cap_wait_for_the_next_push_when_the_liquidation_step_faults() {
    with_faults(|| {
        let mut ctx = make_ctx();
        at(&mut ctx, T0);
        for m in MARKETS {
            tick_at(&mut ctx, m, px(100), T0);
        }
        for u in [CAROL, KEEPER] {
            trade(&mut ctx, M1, u, BOB, BUY, px(100), 100);
            for _ in 0..20 {
                ok(&mut ctx, u, &stop_sell(M1, px(95), 1));
            }
        }
        rest(&mut ctx, MAKER, M1, BUY, px(94), 200);
        no_trades(&mut ctx);
        let registry = perp_core::keys::position_registry_key(M1);
        storage::store_blob(&mut ctx, registry, &[7; 19]).unwrap();
        ctx.journal_mut().commit_tx();
        let fired = |logs: &[Log]| evs::<AlgoOrderTriggered>(logs).len();
        let drain = drainDeferredWorkCall { marketId: M1 }.abi_encode();

        at(&mut ctx, T0 + P);
        let logs = push(&mut ctx, T0 + P, &[(M1, px(94)), (M2, px(100))]);
        assert_eq!(skipped(&logs).iter().map(|s| (s.0, s.1)).collect::<Vec<_>>(), [(M1, 2)]);
        assert_eq!(fired(&logs), 30);
        assert!(!deferred(&mut ctx, M1) && evs::<SweepBacklog>(&logs).is_empty());
        assert!(ok(&mut ctx, MAKER, &drain).is_empty());
        let mut set = copy(&ctx);
        storage::save_deferred_work(&mut set, M1, true).unwrap();
        assert!(call(&mut set, MAKER, &drain).reverted);

        at(&mut ctx, T0 + 2 * P);
        let logs = push(&mut ctx, T0 + 2 * P, &[(M1, px(94)), (M2, px(100))]);
        assert_eq!(fired(&logs), 10);
    });
}

/// The settlement at the end of the call is no market's step. M1's stop leaves ALICE flat with a
/// negative wallet, and the insurance fund that must clear it does not decode: the call reverts and
/// no market gets its price. Of the single pushes only M1's reverts.
#[test]
fn a_fault_in_the_settlement_reverts_the_whole_call() {
    with_faults(|| {
        let mut ctx = make_ctx();
        at(&mut ctx, T0);
        for m in MARKETS {
            tick_at(&mut ctx, m, px(100), T0);
        }
        trade(&mut ctx, M1, ALICE, BOB, BUY, px(100), 10);
        ok(&mut ctx, ALICE, &stop_sell(M1, px(90), 10));
        rest(&mut ctx, MAKER, M1, BUY, px(80), 10);
        no_trades(&mut ctx);
        set_wallet(&mut ctx, ALICE, usd(150));
        PerpHost::perp_store(&mut ctx, perp_core::keys::insurance_fund_key(), vec![0xc1]);
        at(&mut ctx, T0 + P);
        ctx.journal_mut().commit_tx();

        let before = delta(&ctx);
        let mut all = copy(&ctx);
        let out = call(&mut all, ADMIN, &input(T0 + P, &MARKETS.map(|m| (m, px(80)))));
        assert!(out.reverted);
        assert_eq!(delta(&all), before);
        let reverted = MARKETS.map(|m| {
            let one = updateIndexPriceCall { marketId: m, indexPrice: px(80), timestamp: T0 + P };
            call(&mut ctx, ADMIN, &one.abi_encode()).reverted
        });
        assert_eq!(reverted, [true, false, false]);
    });
}

#[cfg(feature = "fault-inject")]
mod faults {
    use super::*;
    use crate::fault::{force_skip, forced_skip_consumed, SkipRecord, FAULT_REASON};
    use crate::sweep_skip::{allow_sweep_skip, restore, snapshot, SkipKind};
    use crate::tests::fault_sweep::{maybe_sweep, Sweeping};

    const GAS: u64 = 30_000_000;
    const STEPS: [SkipKind; 3] =
        [SkipKind::PriceStep, SkipKind::StopsStep, SkipKind::LiquidationsStep];

    /// Everything the two accounts of `m` hold there.
    fn holdings(ctx: &mut TestCtx, m: u64) -> Vec<String> {
        let (_, long, short) = PAIRS[m as usize - 1];
        let mut out = Vec::new();
        for u in [long, short] {
            out.push(format!("{:?}", storage::load_account(ctx, u).unwrap()));
            out.push(format!("{:?}", pos(ctx, u, m)));
            out.push(format!("{:?}", storage::load_buy_orders(ctx, u, m).unwrap()));
            out.push(format!("{:?}", storage::load_user_algo_orders(ctx, u, m).unwrap()));
        }
        out
    }

    /// **Spec §5 and §7.8**, one whole step at a time: each of the nine steps of the scene faults.
    /// It is rolled back and reported; value is conserved; the other two markets end exactly as in
    /// the batch without the fault, their budgets included; and the faulted market keeps what its
    /// earlier stages did.
    #[test]
    fn a_faulted_step_costs_its_own_market_that_stage_and_the_later_ones() {
        let _lock = crate::trading::tests::lock_tripwire_counter();
        let _allow = allow_sweep_skip();
        let saved = snapshot();
        let base = three_markets();
        let mut whole = copy(&base);
        push(&mut whole, CRASH_AT, &CRASH);

        for m in MARKETS {
            let before = holdings(&mut copy(&base), m);
            for kind in STEPS {
                let what = format!("market {m} {kind:?}");
                let mut ctx = copy(&base);
                let ledger = Ledger::open(&mut ctx);
                let logs = {
                    let _forced = force_skip(&SkipRecord {
                        kind,
                        user: Address::ZERO,
                        market_id: m,
                        item_id: [0; 32],
                        spent: 0,
                        quarantined: false,
                        reason: FAULT_REASON.into(),
                        adl_before: 0,
                        adl_at_fault: 0,
                        deferred_before: false,
                        deferred_at_fault: false,
                    });
                    let logs = push(&mut ctx, CRASH_AT, &CRASH);
                    assert!(forced_skip_consumed(), "{what}");
                    logs
                };
                assert_eq!(skipped(&logs), [(m, kind.stage(), FAULT_REASON.to_string())], "{what}");
                ledger.check(&mut ctx, &what);

                for o in MARKETS.into_iter().filter(|&o| o != m) {
                    assert_eq!(holdings(&mut ctx, o), holdings(&mut whole, o), "{what}: market {o}");
                    assert_eq!(mark(&mut ctx, o), mark(&mut whole, o), "{what}: market {o}");
                    assert!(!deferred(&mut ctx, o), "{what}: market {o}'s bit");
                }
                assert!(deferred(&mut ctx, m), "{what}: its bit is as it was");
                assert!(liquidated(&logs).iter().all(|l| l.1 != m), "{what}");
                let fired = evs::<AlgoOrderTriggered>(&logs).iter().any(|e| e.marketId == m);
                assert_eq!(fired, kind == SkipKind::LiquidationsStep, "{what}: the stop");
                assert_eq!(mark(&mut ctx, m) == px(100), kind == SkipKind::PriceStep, "{what}");
                match kind {
                    // Nothing of the market: the batch that does not list it.
                    SkipKind::PriceStep => {
                        let mut without = copy(&base);
                        let items: Vec<_> = CRASH.into_iter().filter(|i| i.0 != m).collect();
                        push(&mut without, CRASH_AT, &items);
                        assert_eq!(delta(&ctx), delta(&without), "{what}");
                    }
                    SkipKind::StopsStep => {
                        assert_eq!(holdings(&mut ctx, m), before, "{what}: no order, no position");
                    }
                    // The stop stands: 2 of 10 sold.
                    _ => assert_eq!(pos(&mut ctx, PAIRS[m as usize - 1].1, m).amount, 8, "{what}"),
                }
            }
        }
        restore(&saved);
    }

    /// **Spec §7.8 at every failpoint.** A fault after each write of the call in turn: inside an item
    /// it is that item's skip, outside one the step's, each equal to the call with that item or step
    /// skipped at its start; a `Fatal` anywhere discards the transaction exactly; so does a storage
    /// error at any read (`tests::fault_sweep`). On the disjoint scene, and on ALICE's cross account
    /// over two markets of the batch.
    #[test]
    fn a_fault_after_any_write_or_at_any_read_is_exact() {
        let _lock = crate::trading::tests::lock_tripwire_counter();
        let disjoint = three_markets();
        let mut cross = two_legs(BUY, false, WALLET);
        rest(&mut cross, ALICE, M3, BUY, px(50), 1);
        set_wallet(&mut cross, ALICE, usd(420));
        at(&mut cross, T0 + P);
        let scenes = [
            (disjoint, input(CRASH_AT, &CRASH)),
            (cross, input(T0 + P, &[(M1, px(60)), (M2, px(100)), (M3, px(100))])),
        ];
        for (i, (ctx, bytes)) in scenes.iter().enumerate() {
            let sweeping = Sweeping::start(1);
            maybe_sweep(ctx, ADMIN, bytes, GAS);
            let s = sweeping.finish();
            println!("price batch, scene {i}: {s:?}");
            assert_eq!(s.absorbed.step_skip, s.fatal_in_item.step, "{s:?}");
            assert_eq!(s.absorbed.liquidation_skip, s.fatal_in_item.liquidation, "{s:?}");
            assert_eq!(s.trips, 2 * s.max_writes, "one trial of each kind per write");
            assert!(s.absorbed.step_skip[0] > 0 && s.absorbed.liquidation_skip > 0, "{s:?}");
            if i == 0 {
                assert_eq!(s.absorbed.fire_skip, s.fatal_in_item.fire);
                assert_eq!(s.absorbed.expiry_skip, s.fatal_in_item.expiry);
                assert!(s.absorbed.step_skip.iter().all(|&n| n > 0), "every stage faulted: {s:?}");
                assert!(s.absorbed.fire_skip > 0 && s.absorbed.expiry_skip > 0, "{s:?}");
                assert_eq!(s.rejects, 0, "no write of the call is outside its steps: {s:?}");
            }

            let reading = Sweeping::start_reads(1);
            maybe_sweep(ctx, ADMIN, bytes, GAS);
            let s = reading.finish();
            assert!(s.read_trips > 0 && s.read_trips == s.max_reads, "{s:?}");
        }
    }
}
