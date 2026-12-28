//! **`updateIndexPrices`, written from the specification** (`docs/perpdex-v47-batch-price-spec.md`
//! v0.1 and the ABI texts), not from the handler. A child of [`super`], whose `World` and model it
//! uses: every call goes through the full shell and is held to `World::attempt`.
//!
//! The selector and the event are declared here again from the spec, so a change of either name or
//! type fails this file.
//!
//! What each batch is held to besides ([`World::go`], [`told`]):
//!
//! * the last `PositionChanged` / `AccountBalanceChanged` of an account is its stored state, and what
//!   moved has one: no row of a rolled-back step survives, no row of a finished one is missing;
//! * price rows first, in ascending market order; stops of every market before any liquidation;
//! * the position registry is exactly the set of holders.
//!
//! Map: `hedge_*` spec §7.1, `missing_*` / `late_*` §7.2 and §4, `one_*` §7.3, `own_*` §7.4 and
//! §7.7, `refuse_*` / `skip_*` §7.5, `stops_*` §7.6, `fault_*` §7.8, `resend_*` §7.9, `random_*` the
//! seeded differential runs, `digest_*` a print to compare two builds with (§7.10).
//!
//! `PB_SEEDS`, `PB_STEPS`, `PB_BASE` scale the random runs; `PB_FAULT_STRIDE` thins the failpoints.
//!
//! It is `risk/tests/cross_liquidation_spec/price_batch_spec.rs`, declared by `mod price_batch_spec;`
//! at the end of `risk/tests/cross_liquidation_spec.rs`.

use std::collections::{BTreeMap, BTreeSet};

use primitives::B256;

use super::*;
use crate::interface::IPerpDex::{
    asSubAccountCall, getAlgoOrderCall, getIndexPriceCall, getPriceStalenessCall,
    placeOrderWithTpslCall, setBasisModeCall, setGlobalStatusCall, setMarketStatusCall,
    updateIndexPriceFromBookCall, AlgoOrderActivated, AlgoOrderTriggered, FundingRateComputed,
    MarkPriceUpdated, PositionChanged, SweepBacklog, SweepItemSkipped,
};
use crate::types::AccountUpdateReason;

mod abi {
    alloy_sol_types::sol! {
        function updateIndexPrices(uint64[] marketIds, uint64[] indexPrices, uint64 timestamp) external;
        event IndexPriceStepSkipped(uint64 indexed marketId, uint8 stage, string reason);
    }
}
use abi::{updateIndexPricesCall, IndexPriceStepSkipped};

const A: u64 = 1;
const B: u64 = 2;
const C: u64 = 3;
/// `World::new`'s clock and, at an interval of 15 s, the window of every first price.
const T0: u64 = 1_000_005;

const E_PRICE_0: &str = "updateIndexPrice: indexPrice must be > 0";
const E_UNKNOWN: &str = "updateIndexPrice: unknown market";
const E_MAX: &str = "updateIndexPrice: indexPrice exceeds market maximum";

// ── Calls ────────────────────────────────────────────────────────────────────────────────────

fn batch(items: &[(u64, u64)], ts: u64) -> Vec<u8> {
    raw_batch(
        &items.iter().map(|i| i.0).collect::<Vec<_>>(),
        &items.iter().map(|i| i.1).collect::<Vec<_>>(),
        ts,
    )
}

fn raw_batch(ids: &[u64], prices: &[u64], ts: u64) -> Vec<u8> {
    updateIndexPricesCall { marketIds: ids.to_vec(), indexPrices: prices.to_vec(), timestamp: ts }
        .abi_encode()
}

fn single(m: u64, p: u64, ts: u64) -> Vec<u8> {
    updateIndexPriceCall { marketId: m, indexPrice: p, timestamp: ts }.abi_encode()
}

fn from_book(m: u64) -> Vec<u8> {
    updateIndexPriceFromBookCall { marketId: m }.abi_encode()
}

fn with_tpsl(m: u64, side: u8, price: u64, qty: u64, tp: u64, sl: u64) -> Vec<u8> {
    placeOrderWithTpslCall {
        marketId: m,
        side,
        price,
        quantity: qty,
        orderType: LIMIT,
        tif: GTC,
        clientOrderId: FixedBytes::default(),
        flags: 0,
        tpTriggerPrice: tp,
        slTriggerPrice: sl,
    }
    .abi_encode()
}

fn trailing_from(m: u64, side: u8, activation: u64, qty: u64, bps: u64) -> Vec<u8> {
    let mut c = placeAlgoOrderCall::abi_decode(&trailing(m, side, qty, bps)).unwrap();
    c.triggerPrice = activation;
    c.abi_encode()
}

fn status(m: u64, s: u8) -> Vec<u8> {
    setMarketStatusCall { marketId: m, status: s }.abi_encode()
}

// ── State and events ─────────────────────────────────────────────────────────────────────────

/// Every stored byte, both tiers (the world lives in one block, so its net delta is its state).
fn whole(w: &World) -> BTreeMap<B256, Vec<u8>> {
    let mut ctx = w.ctx.clone();
    ctx.journal_mut()
        .take_perp_delta()
        .into_iter()
        .map(|(k, e)| (k, e.bytes))
        .filter(|(_, v)| !v.is_empty())
        .collect()
}

fn diff(a: &BTreeMap<B256, Vec<u8>>, b: &BTreeMap<B256, Vec<u8>>) -> BTreeSet<B256> {
    a.keys().chain(b.keys()).filter(|k| a.get(*k) != b.get(*k)).copied().collect()
}

fn copy(w: &World) -> World {
    let mut ctx = w.ctx.clone();
    ctx.journal_mut().commit_tx();
    World {
        ctx,
        users: w.users.clone(),
        specs: w.specs.clone(),
        now: w.now,
        last_out: Vec::new(),
    }
}

type Row = (Vec<B256>, Vec<u8>);

fn row(l: &Log) -> Row {
    (l.data.topics().to_vec(), l.data.data.to_vec())
}

fn rows_of(logs: &[Log]) -> Vec<Row> {
    logs.iter().map(row).collect()
}

fn skips(logs: &[Log]) -> Vec<(u64, u8, String)> {
    evs::<IndexPriceStepSkipped>(logs).into_iter().map(|s| (s.marketId, s.stage, s.reason)).collect()
}

fn one<E: SolEvent>(l: &Log) -> Option<E> {
    evs::<E>(std::slice::from_ref(l)).pop()
}

/// `MarkPriceUpdated`, `FundingRateComputed`, a stage 0 skip: the rows of stage 0.
fn is_price_row(l: &Log) -> bool {
    is::<MarkPriceUpdated>(l)
        || is::<FundingRateComputed>(l)
        || one::<IndexPriceStepSkipped>(l).is_some_and(|s| s.stage == 0)
}

fn split(logs: &[Log]) -> (Vec<Row>, Vec<Row>) {
    let (p, r): (Vec<&Log>, Vec<&Log>) = logs.iter().partition(|l| is_price_row(l));
    (p.into_iter().map(row).collect(), r.into_iter().map(row).collect())
}

/// A row only stage 1 writes, with its market.
fn stop_row(l: &Log) -> Option<u64> {
    one::<AlgoOrderTriggered>(l)
        .map(|e| e.marketId)
        .or_else(|| one::<AlgoOrderActivated>(l).map(|e| e.marketId))
        .or_else(|| one::<OrderCancelled>(l).filter(|e| e.reason == 4).map(|e| e.marketId))
        .or_else(|| one::<SweepItemSkipped>(l).filter(|e| e.kind >= 2).map(|e| e.marketId))
        .or_else(|| one::<IndexPriceStepSkipped>(l).filter(|e| e.stage == 1).map(|e| e.marketId))
}

/// A row that names the market whose liquidation sweep wrote it.
fn liq_row(l: &Log) -> Option<u64> {
    one::<CrossLiquidationStarted>(l)
        .map(|e| e.triggerMarketId)
        .or_else(|| one::<Liquidation>(l).filter(|e| e.marginType == ISOLATED).map(|e| e.marketId))
        .or_else(|| one::<SweepBacklog>(l).map(|e| e.marketId))
        .or_else(|| one::<SweepItemSkipped>(l).filter(|e| e.kind < 2).map(|e| e.marketId))
        .or_else(|| one::<IndexPriceStepSkipped>(l).filter(|e| e.stage == 2).map(|e| e.marketId))
}

fn ascending(v: &[u64], what: &str) {
    assert!(v.windows(2).all(|p| p[0] <= p[1]), "{what} out of market order: {v:?}");
}

/// The stage order of one batch as its log tells it, and the markets stage 0 wrote.
fn told(logs: &[Log]) -> Vec<u64> {
    let n = logs.iter().take_while(|l| is_price_row(l)).count();
    assert!(!logs[n..].iter().any(is_price_row), "a price row after the sweeps began");
    let mut order = Vec::new();
    let mut written = Vec::new();
    for l in &logs[..n] {
        if let Some(e) = one::<MarkPriceUpdated>(l) {
            written.push(e.marketId);
            order.push(e.marketId);
        } else if let Some(e) = one::<FundingRateComputed>(l) {
            assert_eq!(order.last(), Some(&e.marketId), "the epoch follows its own mark");
        } else {
            order.push(one::<IndexPriceStepSkipped>(l).unwrap().marketId);
        }
    }
    assert!(order.windows(2).all(|p| p[0] < p[1]), "stage 0 order: {order:?}");
    let stops: Vec<u64> = logs.iter().filter_map(stop_row).collect();
    let liqs: Vec<u64> = logs.iter().filter_map(liq_row).collect();
    ascending(&stops, "stops");
    ascending(&liqs, "liquidations");
    let first_liq = logs
        .iter()
        .position(|l| liq_row(l).is_some() || is::<Liquidation>(l) || is::<Adl>(l))
        .unwrap_or(logs.len());
    assert!(
        !logs[first_liq..].iter().any(|l| stop_row(l).is_some()),
        "a stop after the first liquidation"
    );
    written
}

/// `(wallet, wallet + isolated margins)` of every account, `(amount, vQuote, margin)` of every
/// position.
type Balances = (BTreeMap<Address, (i128, i128)>, BTreeMap<(Address, u64), (i64, i64, i64)>);

impl World {
    /// A set-up call: no per-call checks.
    fn quick(&mut self, u: Address, input: &[u8]) -> Vec<Log> {
        let out = self.run(u, input);
        assert!(!out.reverted, "set-up refused: {}", revert_reason(&out));
        self.last_out = out.bytes.to_vec();
        let logs = take_logs(&mut self.ctx);
        self.ctx.journal_mut().commit_tx();
        logs
    }

    fn balances(&mut self) -> Balances {
        let (mut w, mut p) = (BTreeMap::new(), BTreeMap::new());
        for u in self.users.clone() {
            let cash = self.wallet(u);
            let mut total = cash;
            for m in self.markets() {
                let x = self.pos(u, m);
                total += i128::from(x.margin);
                p.insert((u, m), (x.amount, x.v_quote_balance, x.margin));
            }
            w.insert(u, (cash, total));
        }
        (w, p)
    }

    /// The event stream tells the stored state, and the registry is the set of holders.
    fn mirror(&mut self, before: &Balances, logs: &[Log]) {
        let mut wallets = BTreeMap::new();
        for e in evs::<AccountBalanceChanged>(logs) {
            wallets.insert(e.user, (e.totalCrossWalletBalance, e.totalWalletBalance));
        }
        let mut positions = BTreeMap::new();
        for e in evs::<PositionChanged>(logs) {
            positions.insert((e.user, e.marketId), (e.amount, e.vQuoteBalance, e.margin));
        }
        let after = self.balances();
        for (u, now) in &after.0 {
            match wallets.get(u) {
                Some(told) => assert_eq!(told, now, "{u}: the last balance row is not the wallet"),
                None => assert_eq!(now, &before.0[u], "{u}: the wallet moved without a row"),
            }
        }
        for (k, now) in &after.1 {
            match positions.get(k) {
                Some(told) => assert_eq!(told, now, "{k:?}: the last position row is not stored"),
                None => assert_eq!(now, &before.1[k], "{k:?}: the position moved without a row"),
            }
        }
        self.registry();
    }

    fn registry(&mut self) {
        for m in self.markets() {
            let reg = storage::load_position_registry(&mut self.ctx, m).unwrap();
            let set: BTreeSet<Address> = reg.iter().copied().collect();
            assert_eq!(set.len(), reg.len(), "a registry of {m} lists an account twice");
            let holders: BTreeSet<Address> =
                self.users.clone().into_iter().filter(|&u| self.pos(u, m).amount != 0).collect();
            assert_eq!(set, holders, "registry of {m}");
        }
        for u in self.users.clone() {
            let active: Vec<u64> = self
                .markets()
                .into_iter()
                .filter(|&m| {
                    self.pos(u, m).amount != 0
                        || self.open_orders(u, m) != 0
                        || self.open_algos(u, m) != 0
                })
                .collect();
            let stored = storage::load_user_markets(&mut self.ctx, u).unwrap();
            assert_eq!(stored, active, "the markets {u} is active in");
        }
    }

    /// `attempt`, then the mirror, then a transaction boundary.
    fn go(&mut self, caller: Address, input: &[u8]) -> Result<Vec<Log>, String> {
        let before = self.balances();
        let depth = self.ctx.journal_ref().depth;
        let r = self.attempt(caller, input);
        assert_eq!(self.ctx.journal_ref().depth, depth, "a checkpoint was left open");
        if let Ok(logs) = &r {
            self.mirror(&before, logs);
        }
        self.ctx.journal_mut().commit_tx();
        r
    }

    /// The mark of the next push of these markets is its index: no trade is remembered.
    fn forget_trades(&mut self, ms: impl IntoIterator<Item = u64>) {
        for m in ms {
            if storage::load_market_ref(&mut self.ctx, m).unwrap().is_some() {
                storage::save_last_traded_price(&mut self.ctx, m, 0).unwrap();
            }
        }
    }

    /// A batch whose marks are its prices. Checks the stage order; returns the log.
    fn push(&mut self, items: &[(u64, u64)], ts: u64) -> Vec<Log> {
        self.forget_trades(items.iter().map(|i| i.0));
        let logs = self.go(ADMIN, &batch(items, ts)).unwrap_or_else(|e| panic!("reverted: {e}"));
        told(&logs);
        logs
    }

    fn push_one(&mut self, m: u64, p: u64, ts: u64) -> Vec<Log> {
        self.forget_trades([m]);
        self.go(ADMIN, &single(m, p, ts)).unwrap_or_else(|e| panic!("reverted: {e}"))
    }

    /// `(index, window of the index, window of the mark)`.
    fn windows(&mut self, m: u64) -> (u64, u64, u64) {
        let out = self.view(&getIndexPriceCall { marketId: m }.abi_encode());
        let i = getIndexPriceCall::abi_decode_returns(&out.bytes).unwrap();
        let out = self.view(&getPriceStalenessCall { marketId: m }.abi_encode());
        let s = getPriceStalenessCall::abi_decode_returns(&out.bytes).unwrap();
        let age = self.now.saturating_sub(s.markTimestamp);
        assert_eq!(s.stale, s.markTimestamp == 0 || age > s.maxAge);
        assert_eq!(s.maxAge, 5 * self.spec(m).interval);
        (i.indexPrice, i.lastTimestamp, s.markTimestamp)
    }

    /// Fixture: `u`'s isolated margin on `m` becomes `margin`; the fund takes the difference, so no
    /// value is made.
    fn thin(&mut self, u: Address, m: u64, margin: i64) {
        let mut p = self.pos(u, m);
        assert!(p.amount != 0 && p.margin_type == ISOLATED);
        let d = i128::from(p.margin) - i128::from(margin);
        p.margin = margin;
        storage::save_position(&mut self.ctx, u, m, &p, AccountUpdateReason::Adjustment).unwrap();
        storage::flush_account_snapshots(&mut self.ctx).unwrap();
        let fund = self.fund();
        self.set_fund(fund + d);
        let _ = take_logs(&mut self.ctx);
        self.ctx.journal_mut().commit_tx();
    }

    /// An account at leverage 10 on every market, CROSSED unless `iso`.
    fn join(&mut self, u: Address, wallet: i128, iso: bool) {
        self.enroll(u, wallet);
        for s in self.specs.clone() {
            if iso {
                self.quick(u, &setMarginTypeCall { marketId: s.id, marginType: ISOLATED }.abi_encode());
            }
            let lev = (s.tiers[0].lev as u64).min(10);
            self.quick(u, &setLeverageCall { marketId: s.id, leverage: lev }.abi_encode());
        }
    }

    /// `u` trades `qty` (+ buys) with `lp` at `price`.
    fn deal(&mut self, lp: Address, u: Address, m: u64, qty: i64, price: u64) {
        let (maker, taker) = if qty > 0 { (SELL, BUY) } else { (BUY, SELL) };
        self.quick(lp, &gtc(m, maker, price, qty.unsigned_abs()));
        let before = self.pos(u, m).amount;
        self.quick(u, &mkt(m, taker, qty.unsigned_abs()));
        assert_eq!(self.pos(u, m).amount, before + qty, "set-up deal");
    }

    /// An isolated long of one lot on `m` that any sweep of `m` liquidates: a sweep detector.
    fn canary(&mut self, u: Address, m: u64) {
        self.join(u, BIG, true);
        let mark = self.mark(m);
        self.deal(DAVE, u, m, 1, mark);
        self.rearm(u, m);
    }

    fn rearm(&mut self, u: Address, m: u64) {
        let mark = self.mark(m) as i64;
        self.thin(u, m, -(10 * USD as i64) * mark);
    }

    fn swept(&mut self, u: Address, m: u64) -> bool {
        self.pos(u, m).amount == 0
    }
}

fn whole_specs(marks: &[u64]) -> Vec<Spec> {
    marks.iter().zip(1..).map(|(&p, id)| Spec::whole(id, p, &T10)).collect()
}

fn canary_of(m: u64) -> Address {
    user(0xca0 + m as u32)
}

/// On copies of `w`: a batch of one market against the single push.
fn one_equals_single(w: &World, m: u64, p: u64, ts: u64, what: &str) {
    let (mut s, mut b) = (copy(w), copy(w));
    let ls = s.go(ADMIN, &single(m, p, ts));
    let lb = b.go(ADMIN, &batch(&[(m, p)], ts)).unwrap_or_else(|e| panic!("{what}: {e}"));
    told(&lb);
    match ls {
        Ok(ls) => {
            assert_eq!(diff(&whole(&s), &whole(&b)), BTreeSet::new(), "{what}: the state differs");
            assert_eq!(split(&ls), split(&lb), "{what}: the logs differ");
        }
        Err(text) => {
            assert_eq!(skips(&lb), [(m, 0, text)], "{what}");
            assert_eq!(lb.len(), 1, "{what}");
            assert!(whole(w) == whole(&b), "{what}: a skipped item wrote");
        }
    }
}

/// On copies of `w`, where no account holds two of the markets: the batch against the single pushes
/// in the same order. Returns the world and the log of the batch.
fn own_equals_singles(w: &World, items: &[(u64, u64)], ts: u64, what: &str) -> (World, Vec<Log>) {
    let (mut s, mut b) = (copy(w), copy(w));
    let mut ls = Vec::new();
    for &(m, p) in items {
        ls.extend(s.go(ADMIN, &single(m, p, ts)).unwrap_or_else(|e| panic!("{what}: {e}")));
    }
    let lb = b.go(ADMIN, &batch(items, ts)).unwrap_or_else(|e| panic!("{what}: {e}"));
    told(&lb);
    assert_eq!(diff(&whole(&s), &whole(&b)), BTreeSet::new(), "{what}: the state differs");
    // The same rows, but for the places of the stages: the fund's running balance and the one
    // end-of-call row of the shared fee account depend on them.
    let keep = |logs: &[Log]| -> Vec<Row> {
        let mut v: Vec<Row> = logs
            .iter()
            .filter(|l| !is::<InsuranceFundChanged>(l))
            .filter(|l| one::<AccountBalanceChanged>(l).is_none_or(|e| e.user != ADMIN))
            .map(row)
            .collect();
        v.sort();
        v
    };
    assert_eq!(keep(&ls), keep(&lb), "{what}: the rows differ");
    let paid = |l: &[Log]| -> i128 {
        evs::<InsuranceFundChanged>(l).iter().map(|e| i128::from(e.delta)).sum()
    };
    assert_eq!(paid(&ls), paid(&lb), "{what}: the fund's rows");
    (b, lb)
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// §7.1 The hedged account
// ═════════════════════════════════════════════════════════════════════════════════════════════

const BTC0: u64 = 5_000_000; // $50,000.00
const ETH0: u64 = 160_000; // $1,600.00

fn hspec(id: u64, mark0: u64) -> Spec {
    Spec {
        id,
        bd: 3,
        pd: 2,
        mark0,
        tiers: vec![Band { lb: 0, lev: 100, ppm: 0 }],
        interval: 15,
        band_bps: 1_000,
        fee_bps: 5_000,
        funding: None,
    }
}

fn mv(p: u64, bps: i64) -> u64 {
    (p as i64 + p as i64 * bps / 10_000) as u64
}

/// ALICE CROSSED at 20x with $10,000: `side` = +1 is long 2 BTC / short 62.5 ETH, −1 the mirror.
fn hedged(side: i64) -> World {
    let mut w = World::new(vec![hspec(ETH, ETH0), hspec(BTC, BTC0)]);
    w.enroll(ALICE, d(10_000) + 1);
    w.set_lev(ALICE, ETH, 20);
    w.set_lev(ALICE, BTC, 20);
    w.fill(ALICE, BTC, side * 2_000, BTC0);
    w.fill(ALICE, ETH, -side * 62_500, ETH0);
    w
}

/// ALICE's balance at both new marks if nothing of hers is closed.
fn true_e(w: &mut World, bps: i64) -> i128 {
    let a = w.acct(ALICE);
    let v = |m: u64, p: u64| value(p, a.leg(m).amount as i128, 3, 2) + a.leg(m).vq as i128;
    a.w + v(BTC, mv(BTC0, bps)) + v(ETH, mv(ETH0, bps))
}

#[test]
fn hedge_single_pushes_liquidate_it_and_the_batch_does_not() {
    let mut cases = 0;
    for side in [1i64, -1] {
        for bps in [-950i64, 950, -1_200, 1_200] {
            for (age, deep) in [(15u64, true), (15, false), (45, false)] {
                let what = format!("side {side}, {bps} bps, age {age}, deep {deep}");
                let mut w = hedged(side);
                let want = true_e(&mut w, bps);
                assert!((want - d(10_000)).abs() < d(1), "{what}: a common move costs nothing");
                if deep {
                    // Quotes 10 bps off the new prices, held inside the band around the old mark.
                    let (nb, ne) = (mv(BTC0, bps), mv(ETH0, bps));
                    let (b_side, e_side) = if side > 0 { (BUY, SELL) } else { (SELL, BUY) };
                    let at = |p: u64, s: u8| mv(p, if s == BUY { -10 } else { 10 });
                    let _ = w.go(DAVE, &gtc(BTC, b_side, at(nb, b_side), 2_000));
                    let _ = w.go(DAVE, &gtc(ETH, e_side, at(ne, e_side), 62_500));
                }
                w.set_now(T0 + age);
                let ts = w.now;
                let items = [(ETH, mv(ETH0, bps)), (BTC, mv(BTC0, bps))];
                // The losing leg first: BTC when a long BTC falls or a short BTC rises.
                let btc_loses = (side > 0) == (bps < 0);
                let mut s = copy(&w);
                let order = if btc_loses { [items[1], items[0]] } else { items };
                let first = s.push_one(order[0].0, order[0].1, ts);
                assert_eq!(evs::<CrossLiquidationStarted>(&first).len(), 1, "{what}");
                s.push_one(order[1].0, order[1].1, ts);
                let end = s.acct(ALICE);
                assert_eq!(end.leg(order[0].0).amount, 0, "{what}: her losing leg is gone");
                // At 9.5 % on an empty book the winning leg just survives.
                if deep || bps.abs() == 1_200 {
                    assert!(end.e < want - d(4_000), "{what}: {} of {want}", end.e);
                }

                let before: Vec<_> = [ETH, BTC].map(|m| w.pos(ALICE, m)).into();
                let wallet = w.wallet(ALICE);
                let logs = w.push(&items, ts);
                assert!(evs::<CrossLiquidationStarted>(&logs).is_empty(), "{what}");
                assert!(evs::<Liquidation>(&logs).is_empty(), "{what}");
                assert_eq!(w.acct(ALICE).e, want, "{what}");
                assert_eq!(w.wallet(ALICE), wallet);
                for (m, b) in [ETH, BTC].into_iter().zip(before) {
                    let p = w.pos(ALICE, m);
                    assert_eq!((p.amount, p.v_quote_balance), (b.amount, b.v_quote_balance));
                }
                cases += 1;
            }
        }
    }
    assert_eq!(cases, 24);
}

#[test]
fn hedge_a_real_loser_is_liquidated_in_the_same_batch() {
    for side in [1i64, -1] {
        for bps in [-1_200i64, 1_200] {
            for iso in [false, true] {
                let mut w = hedged(side);
                // BOB holds only ALICE's losing leg.
                let btc_loses = (side > 0) == (bps < 0);
                let m = if btc_loses { BTC } else { ETH };
                w.enroll(BOB, d(6_000));
                if iso {
                    w.set_type(BOB, m, ISOLATED);
                }
                w.set_lev(BOB, m, 20);
                let q = if btc_loses { side * 2_000 } else { -side * 62_500 };
                w.fill(BOB, m, q, if m == BTC { BTC0 } else { ETH0 });
                w.set_now(T0 + 15);
                let logs = w.push(&[(ETH, mv(ETH0, bps)), (BTC, mv(BTC0, bps))], T0 + 15);
                let liq = evs::<Liquidation>(&logs);
                assert_eq!(liq.len(), 1, "side {side} bps {bps} iso {iso}");
                assert_eq!((liq[0].user, liq[0].marketId), (BOB, m));
                assert_eq!(w.pos(BOB, m).amount, 0);
                assert!(w.pos(ALICE, BTC).amount != 0 && w.pos(ALICE, ETH).amount != 0);
                assert!(!w.flagged(ALICE));
            }
        }
    }
}

/// The same hole through funding: both epochs end in one round, one leg pays what the other
/// receives. $40 above maintenance, the payment is $50.
#[test]
fn hedge_two_epochs_that_cancel_out_do_not_liquidate() {
    let mk = |id| Spec { funding: Some(500), ..Spec::whole(id, 1_000, &T10) };
    for (first, second) in [(1i64, -1i64), (-1, 1)] {
        let mut w = World::new(vec![mk(A), mk(B)]);
        w.enroll(ALICE, BIG);
        w.set_lev(ALICE, A, 10);
        w.set_lev(ALICE, B, 10);
        w.fill(ALICE, A, first * 100, 1_000);
        w.fill(ALICE, B, second * 100, 1_000);
        w.set_now(T0 + 15);
        w.set_wallet(ALICE, d(10_040));
        let payer = if first > 0 { A } else { B };
        let mut s = copy(&w);
        let logs = s.push_one(payer, 1_000, T0 + 15);
        assert_eq!(evs::<FundingRateComputed>(&logs)[0].fundingRate, 500);
        assert_eq!(evs::<CrossLiquidationStarted>(&logs).len(), 1, "the payer's epoch alone");
        let logs = w.push(&[(A, 1_000), (B, 1_000)], T0 + 15);
        assert_eq!(evs::<FundingRateComputed>(&logs).len(), 2);
        assert!(evs::<Liquidation>(&logs).is_empty());
        assert_eq!(w.acct(ALICE).e, d(10_040));
    }
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// §7.2, §4 A market without a new price
// ═════════════════════════════════════════════════════════════════════════════════════════════

const STOPPER: Address = address!("7171717171717171717171717171717171717171");
const FRESH: Address = address!("7272727272727272727272727272727272727272");

/// ALICE cross: long 100 on A and on B, entered at $1,000, B's mark $1,010, wallet $11,000. BOB
/// isolated: long 10 on B, below maintenance, so any sweep of B takes him. CAROL isolated: long 10
/// on C at 10x. STOPPER cross: long 5 on C, a stop at 950. A deep bid at 930 on C.
fn missing_world() -> World {
    let mut w = World::new(whole_specs(&[1_000, 1_010, 1_000]));
    w.join(ALICE, BIG, false);
    w.join(BOB, BIG, true);
    w.join(CAROL, BIG, true);
    w.join(STOPPER, BIG, false);
    w.join(FRESH, BIG, false);
    w.deal(DAVE, ALICE, A, 100, 1_000);
    w.deal(DAVE, ALICE, B, 100, 1_000);
    w.deal(DAVE, BOB, B, 10, 1_000);
    w.deal(DAVE, CAROL, C, 10, 1_000);
    w.deal(DAVE, STOPPER, C, 5, 1_000);
    w.quick(STOPPER, &stop_market(C, SELL, 950, 0, CLOSE_POSITION));
    w.quick(DAVE, &gtc(C, BUY, 930, 50));
    w.set_wallet(ALICE, d(11_000));
    w.thin(BOB, B, 300 * USD as i64);
    w
}

/// How B is missing from a round.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Missing {
    NotListed,
    PriceZero,
    AboveMax,
}

#[test]
fn missing_for_one_to_six_rounds() {
    for how in [Missing::NotListed, Missing::PriceZero, Missing::AboveMax] {
        for k in 1..=6u64 {
            let what = format!("{how:?} for {k} rounds");
            let mut w = missing_world();
            let add_b = |a: u64, c: u64| match how {
                Missing::NotListed => vec![(A, a), (C, c)],
                Missing::PriceZero => vec![(A, a), (B, 0), (C, c)],
                Missing::AboveMax => vec![(A, a), (B, 1_000_001), (C, c)],
            };
            for i in 1..k {
                w.set_now(T0 + 15 * i);
                let logs = w.push(&add_b(1_000, 1_000), T0 + 15 * i);
                assert!(evs::<Liquidation>(&logs).is_empty() && evs::<Trade>(&logs).is_empty());
            }
            let now = T0 + 15 * k;
            w.set_now(now);
            let logs = w.push(&add_b(900, 930), now);

            // Nothing else is held up: the marks, CAROL's isolated position, STOPPER's stop.
            assert_eq!(w.windows(A), (900, now, now), "{what}");
            assert_eq!(w.windows(C), (930, now, now), "{what}");
            assert_eq!(w.windows(B), (1_010, T0, T0), "{what}: B keeps its window");
            assert_eq!(w.mark(B), 1_010);
            assert_eq!(w.pos(CAROL, C).amount, 0, "{what}: CAROL is liquidated");
            assert_eq!(w.pos(STOPPER, C).amount, 0, "{what}: the stop on C fired");
            assert_eq!(w.pos(BOB, B).amount, 10, "{what}: B is not swept");
            let want = match how {
                Missing::NotListed => vec![],
                Missing::PriceZero => vec![(B, 0, E_PRICE_0.to_string())],
                Missing::AboveMax => vec![(B, 0, E_MAX.to_string())],
            };
            assert_eq!(skips(&logs), want, "{what}");

            // ALICE: judged with B at its last price ($1,000 of profit on it) …
            let s = evs::<CrossLiquidationStarted>(&logs);
            assert_eq!(s.len(), 1, "{what}");
            assert_eq!((s[0].user, s[0].triggerMarketId), (ALICE, A));
            assert_eq!(
                (s[0].crossMarginBalance, s[0].totalCrossMaintMargin as i128),
                (d(11_000 - 10_000 + 1_000), d(4_500 + 5_050)),
                "{what}"
            );
            // … and B's leg is closed at that price while it is at most 3 intervals old.
            let liq: Vec<_> = evs::<Liquidation>(&logs)
                .into_iter()
                .filter(|l| l.user == ALICE)
                .map(|l| (l.marketId, l.amount, l.markPrice))
                .collect();
            let row = evs::<SweepBacklog>(&logs);
            if k <= 3 {
                assert_eq!(liq, [(A, 100, 900), (B, 100, 1_010)], "{what}");
                assert_eq!(evs::<Adl>(&logs).iter().find(|a| a.marketId == B).unwrap().price, 1_010);
                assert_eq!(w.wallet(ALICE), d(2_000), "{what}");
                assert!(!w.flagged(ALICE) && row.is_empty(), "{what}");
            } else {
                assert_eq!(liq, [(A, 100, 900)], "{what}");
                assert_eq!((w.wallet(ALICE), w.pos(ALICE, B).amount), (d(1_000), 100), "{what}");
                assert!(w.flagged(ALICE), "{what}: the episode waits for B");
                assert_eq!(row.len(), 1, "{what}");
                assert_eq!((row[0].marketId, row[0].moreRemaining, row[0].deferredLegs), (A, false, 32));
            }
            // An isolated position on B: a keeper may take it, under today's age rule.
            let mut c = copy(&w);
            if k <= 3 {
                c.go(ERIN, &liquidate(BOB, B)).unwrap();
                assert_eq!(c.pos(BOB, B).amount, 0);
            } else {
                c.rejected(ERIN, &liquidate(BOB, B), "liquidate: mark price is stale");
            }
            // Past 5 intervals B takes reduce-only orders alone.
            let mut c = copy(&w);
            if k <= 5 {
                c.go(FRESH, &gtc(B, BUY, 900, 1)).unwrap();
            } else {
                c.rejected(
                    FRESH,
                    &gtc(B, BUY, 900, 1),
                    "placeOrder: market price is stale; only reduce-only orders are accepted",
                );
            }
            c.go(FRESH, &gtc(A, BUY, 850, 1)).expect("A is open");
            c.go(FRESH, &gtc(C, BUY, 850, 1)).expect("C is open");

            // B comes back: everything that waited is settled at its new price.
            w.set_now(now + 15);
            w.push(&[(A, 900), (B, 1_000), (C, 930)], now + 15);
            assert_eq!(w.windows(B), (1_000, now + 15, now + 15));
            assert_eq!((w.pos(BOB, B).amount, w.pos(ALICE, B).amount), (0, 0), "{what}");
            assert!(!w.flagged(ALICE));
        }
    }
}

/// A listed market whose window is not newer is a missing one: not swept, and exempt from no age
/// rule however recent the call.
#[test]
fn missing_a_listed_market_that_is_not_newer() {
    for old in [false, true] {
        let mut w = missing_world();
        w.set_now(T0 + 30);
        w.push_one(B, 1_010, T0 + 30);
        // Swept by that push: BOB is gone; a new detector.
        assert_eq!(w.pos(BOB, B).amount, 0);
        w.canary(canary_of(B), B);
        w.set_now(if old { T0 + 30 + 46 } else { T0 + 30 + 45 });
        for stamp in [T0 + 15, T0 + 30] {
            let mut c = copy(&w);
            // B's item carries another price: ignored.
            let logs = c.push(&[(A, 900), (B, 500), (C, 930)], stamp);
            assert!(skips(&logs).is_empty(), "a window that is not newer is silent");
            assert_eq!(told(&logs), [A, C]);
            assert_eq!(c.windows(B), (1_010, T0 + 30, T0 + 30));
            assert!(!c.swept(canary_of(B), B), "B is not swept");
            let want: &[u64] = if old { &[A] } else { &[A, B] };
            assert_eq!(liq_markets(&logs, ALICE), want, "old {old} stamp {stamp}");
            assert_eq!(c.flagged(ALICE), old);
            assert_eq!(c.pos(CAROL, C).amount, 0);
        }
    }
}

// ── An old stamp accepted late ───────────────────────────────────────────────────────────────

/// The marks a batch computed are exempt from the 3-interval rule in every sweep of it, here in A's,
/// which runs before B's; a market outside the batch is not.
#[test]
fn late_every_market_of_the_batch_is_closed_at() {
    for with_c in [false, true] {
        let mut w = World::new(whole_specs(&[1_000; 3]));
        w.join(ALICE, BIG, false);
        w.deal(DAVE, ALICE, A, 100, 1_000);
        w.deal(DAVE, ALICE, B, 100, 1_000);
        if with_c {
            w.deal(DAVE, ALICE, C, 100, 1_000);
        }
        w.set_wallet(ALICE, d(16_000));
        for (m, iso) in [(A, canary_of(A)), (B, canary_of(B)), (C, canary_of(C))] {
            w.canary(iso, m);
        }
        // Solvent, for the keeper below.
        w.join(BOB, BIG, true);
        w.deal(DAVE, BOB, A, 1, 1_000);
        w.thin(BOB, A, 146 * USD as i64);
        w.set_now(T0 + 5_000);
        let logs = w.push(&[(A, 900), (B, 920)], T0 + 15);
        assert_eq!(liq_markets(&logs, ALICE), [A, B], "with C {with_c}");
        assert_eq!(evs::<CrossLiquidationStarted>(&logs)[0].triggerMarketId, A);
        assert_eq!((w.pos(ALICE, A).amount, w.pos(ALICE, B).amount), (0, 0));
        assert_eq!(w.pos(ALICE, C).amount, if with_c { 100 } else { 0 }, "C's mark is too old");
        assert_eq!(w.flagged(ALICE), with_c);
        // A's own sweep closed both: B's would have, but as a leg A's had to pass over (bit 32).
        let rows: Vec<_> =
            evs::<SweepBacklog>(&logs).iter().map(|r| (r.marketId, r.deferredLegs)).collect();
        assert_eq!(rows, if with_c { vec![(A, 32)] } else { vec![] }, "with C {with_c}");
        assert!(w.swept(canary_of(A), A) && w.swept(canary_of(B), B), "isolated ones too");
        assert!(!w.swept(canary_of(C), C));
        assert_eq!((w.windows(A).2, w.windows(B).2), (T0 + 15, T0 + 15));
        // Outside a push the marks are as old as their stamp says.
        assert_eq!(w.pos(BOB, A).amount, 1, "146 − 100 ≥ 45");
        w.thin(BOB, A, 100 * USD as i64);
        w.rejected(ERIN, &liquidate(BOB, A), "liquidate: mark price is stale");
    }
}

/// The exemption comes with the mark, not with the sweeps: B's stops fault, its new price stands, and
/// A's sweep closes ALICE's leg there at it, however old the stamp.
#[test]
fn late_a_market_whose_stops_faulted_is_still_closed_at() {
    let _lock = crate::trading::tests::lock_tripwire_counter();
    let saved = crate::sweep_skip::snapshot();
    let _allow = crate::sweep_skip::allow_sweep_skip();
    let mut w = World::new(whole_specs(&[1_000; 2]));
    w.join(ALICE, BIG, false);
    w.deal(DAVE, ALICE, A, 100, 1_000);
    w.deal(DAVE, ALICE, B, 100, 1_000);
    w.set_wallet(ALICE, d(12_000));
    w.canary(canary_of(B), B);
    let (key, junk) = stage_blob(B, 1);
    storage::store_blob(&mut w.ctx, key, &junk).unwrap();
    w.set_now(T0 + 5_000);
    let logs = w.push(&[(A, 900), (B, 950)], T0 + 15);
    assert_eq!(skips(&logs).iter().map(|s| (s.0, s.1)).collect::<Vec<_>>(), [(B, 1)]);
    let closed: Vec<_> =
        evs::<Liquidation>(&logs).iter().map(|l| (l.user, l.marketId, l.markPrice)).collect();
    assert_eq!(closed, [(ALICE, A, 900), (ALICE, B, 950)]);
    assert!(!w.flagged(ALICE) && !w.swept(canary_of(B), B), "B itself is not swept");
    assert!(evs::<SweepBacklog>(&logs).is_empty(), "nothing was passed over");
    crate::sweep_skip::restore(&saved);
}

/// The other direction: B's sweep runs the episode and closes A's leg. 50 victims ahead of ALICE
/// spend the whole budget of A's sweep; B's has its own.
#[test]
fn late_a_later_sweep_closes_the_earlier_markets_leg() {
    let mut w = World::new(whole_specs(&[1_000; 2]));
    w.join(ALICE, BIG, false);
    victims(&mut w, A, SWEEP_STEPS as u32);
    w.deal(DAVE, ALICE, A, 100, 1_000);
    w.deal(DAVE, ALICE, B, 100, 1_000);
    w.set_wallet(ALICE, d(12_000));
    w.set_now(T0 + 5_000);
    let logs = w.push(&[(A, 900), (B, 950)], T0 + 15);
    let started = evs::<CrossLiquidationStarted>(&logs);
    let mine = started.iter().find(|s| s.user == ALICE).unwrap();
    assert_eq!(mine.triggerMarketId, B);
    assert_eq!(liq_markets(&logs, ALICE), [B, A]);
    assert!(!w.flagged(ALICE) && w.acct(ALICE).flat());
    let rows = evs::<SweepBacklog>(&logs);
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0].marketId, rows[0].liquidationSteps, rows[0].deferredLegs), (A, 50, 16));
    assert_eq!(rows[0].uncheckedPositions, 1, "ALICE");
    assert!(w.deferred(A) && !w.deferred(B));
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// §7.6 The stops of every market before the first liquidation
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// ALICE long 100 on A and B at $1,000, $14,000: at 970 / 950 she is $6,000 against $9,600, and
/// $6,000 against $4,850 once B is closed. `arm` places what closes B.
fn stops_world(arm: impl Fn(&mut World)) -> World {
    let mut w = World::new(whole_specs(&[1_000; 3]));
    w.join(ALICE, BIG, false);
    w.join(CAROL, BIG, true);
    w.deal(DAVE, ALICE, A, 100, 1_000);
    arm(&mut w);
    if w.pos(ALICE, B).amount == 0 {
        w.deal(DAVE, ALICE, B, 100, 1_000);
    }
    w.quick(DAVE, &gtc(B, BUY, 950, 200));
    w.set_wallet(ALICE, d(14_000));
    w
}

#[test]
fn stops_of_a_later_market_save_the_account() {
    type Arm = (&'static str, fn(&mut World));
    let arms: [Arm; 6] = [
        ("closePosition stop", |w| {
            w.deal(DAVE, ALICE, B, 100, 1_000);
            w.quick(ALICE, &stop_market(B, SELL, 960, 0, CLOSE_POSITION));
        }),
        ("reduce-only stop", |w| {
            w.deal(DAVE, ALICE, B, 100, 1_000);
            w.quick(ALICE, &stop_market(B, SELL, 950, 100, RO));
        }),
        ("trailing stop", |w| {
            w.deal(DAVE, ALICE, B, 100, 1_000);
            w.quick(ALICE, &trailing(B, SELL, 100, 300));
        }),
        ("the stop of an entry", |w| {
            w.quick(DAVE, &gtc(B, SELL, 1_000, 100));
            w.quick(ALICE, &with_tpsl(B, BUY, 1_000, 100, 0, 960));
            assert_eq!(w.pos(ALICE, B).amount, 100);
        }),
        ("a partial stop", |w| {
            // 80 of the 100: $6,000 against 4,850 + 950.
            w.deal(DAVE, ALICE, B, 100, 1_000);
            w.quick(ALICE, &stop_market(B, SELL, 960, 80, RO));
        }),
        ("an attached take-profit does not fire", |w| {
            w.quick(DAVE, &gtc(B, SELL, 1_000, 100));
            w.quick(ALICE, &with_tpsl(B, BUY, 1_000, 100, 1_100, 0));
        }),
    ];
    for (what, arm) in arms {
        let mut w = stops_world(arm);
        w.set_now(T0 + 15);
        // B on its own first would be saved too; A on its own first is not yet below.
        let logs = w.push(&[(A, 970), (B, 950), (C, 1_000)], T0 + 15);
        let fired = evs::<AlgoOrderTriggered>(&logs);
        if what.ends_with("does not fire") {
            assert!(fired.is_empty() && !evs::<Liquidation>(&logs).is_empty(), "the control");
            continue;
        }
        assert_eq!(fired.len(), 1, "{what}");
        assert_eq!((fired[0].marketId, fired[0].markPrice), (B, 950));
        assert!(evs::<CrossLiquidationStarted>(&logs).is_empty(), "{what}: she was saved");
        assert_eq!(w.pos(ALICE, A).amount, 100, "{what}");
        assert_eq!(w.pos(ALICE, B).amount, if what == "a partial stop" { 20 } else { 0 }, "{what}");
        assert_eq!(w.acct(ALICE).e, d(6_000), "{what}: closed at the mark");
    }
    // The control: no stop, liquidated by A's sweep.
    let mut w = stops_world(|_| {});
    w.set_now(T0 + 15);
    let logs = w.push(&[(A, 970), (B, 950), (C, 1_000)], T0 + 15);
    assert_eq!(evs::<CrossLiquidationStarted>(&logs)[0].triggerMarketId, A);
}

/// A trailing stop's peak follows the new mark before anything fires, in every market of the call,
/// and an activation price is reached in a later market too.
#[test]
fn stops_peaks_and_activations_of_every_market() {
    let mut w = World::new(whole_specs(&[1_000; 3]));
    w.join(ALICE, BIG, false);
    let mut ids = Vec::new();
    for m in [A, B, C] {
        w.deal(DAVE, ALICE, m, 10, 1_000);
        for input in [trailing(m, SELL, 5, 500), trailing_from(m, SELL, 1_040, 5, 500)] {
            w.quick(ALICE, &input);
            ids.push((m, FixedBytes::<32>::from_slice(&w.last_out[..32])));
        }
    }
    w.set_now(T0 + 15);
    let logs = w.push(&[(A, 1_050), (B, 1_060), (C, 1_030)], T0 + 15);
    let act: Vec<u64> = evs::<AlgoOrderActivated>(&logs).iter().map(|e| e.marketId).collect();
    assert_eq!(act, [A, B], "C did not reach its price");
    let peak = |w: &mut World, id: FixedBytes<32>| {
        let out = w.view(&getAlgoOrderCall { algoId: id }.abi_encode());
        let r = getAlgoOrderCall::abi_decode_returns(&out.bytes).unwrap();
        (r.activated, r.peakPrice)
    };
    let got: Vec<_> = ids.iter().map(|&(_, id)| peak(&mut w, id)).collect();
    let want = [(1_050, true), (1_050, true), (1_060, true), (1_060, true), (1_030, true), (0, false)];
    assert_eq!(got, want.map(|(p, a)| (a, p)));
    // 5 % below each peak fires, one tick above does not.
    w.set_now(T0 + 30);
    let logs = w.push(&[(A, 998), (B, 1_007), (C, 978)], T0 + 30);
    let fired: Vec<u64> = evs::<AlgoOrderTriggered>(&logs).iter().map(|e| e.marketId).collect();
    assert_eq!(fired, [B, B, C], "A: 997.5; B: 1,007; C: 978.5");
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// §3 Each stage reads the market again
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// A's sweep leaves ALICE's episode with B still to close and records it on B; B's own sweep, later
/// in the call, finishes it and must clear that record.
#[test]
fn stages_read_the_market_again() {
    let mut w = World::new(whole_specs(&[1_000; 3]));
    w.join(ALICE, BIG, false);
    // 48 one-step victims; ALICE's cancel and A's close take the last two steps.
    victims(&mut w, A, SWEEP_STEPS as u32 - 2);
    w.deal(DAVE, ALICE, B, 5, 1_000);
    w.deal(DAVE, ALICE, A, 1, 1_000);
    w.quick(ALICE, &gtc(C, BUY, 900, 1));
    w.set_wallet(ALICE, d(50));
    w.set_now(T0 + 15);
    // What A's push alone leaves.
    let mut s = copy(&w);
    s.push_one(A, 900, T0 + 15);
    assert!(s.deferred(B) && s.flagged(ALICE), "the continuation is recorded on B");

    let logs = w.push(&[(A, 900), (B, 1_000)], T0 + 15);
    assert_eq!(liq_markets(&logs, ALICE), [A, B]);
    assert_eq!(evs::<CrossLiquidationStarted>(&logs).iter().filter(|s| s.user == ALICE).count(), 1);
    assert!(!w.flagged(ALICE) && w.acct(ALICE).flat());
    assert!(!w.deferred(B), "B's sweep cleared the bit A's sweep had set");
    let rows: Vec<_> = evs::<SweepBacklog>(&logs)
        .iter()
        .map(|r| (r.marketId, r.moreRemaining, r.deferredLegs))
        .collect();
    assert!(rows.contains(&(B, false, 0)), "the closing row of B: {rows:?}");
}

/// The bit a market had before the call is cleared by its own sweep, and only by it.
#[test]
fn stages_clear_the_deferred_bit_of_the_swept_markets_only() {
    let mut w = World::new(whole_specs(&[1_000; 4]));
    for m in [A, B, C] {
        storage::save_deferred_work(&mut w.ctx, m, true).unwrap();
    }
    w.set_now(T0 + 15);
    let logs = w.push(&[(A, 1_000), (C, 1_000), (4, 1_000)], T0 + 15);
    assert_eq!([A, B, C, 4].map(|m| w.deferred(m)), [false, true, false, false]);
    let rows: Vec<_> =
        evs::<SweepBacklog>(&logs).iter().map(|r| (r.marketId, r.moreRemaining)).collect();
    assert_eq!(rows, [(A, false), (C, false)]);
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// §2 Refusals, their order, gas
// ═════════════════════════════════════════════════════════════════════════════════════════════

const E_DATA: &str = "updateIndexPrices: invalid calldata";
const E_NO_ORACLE: &str = "not authorised: oracle not set";
const E_NOT_ORACLE: &str = "not authorised: caller is not oracle";
const E_COUNT: &str = "updateIndexPrices: expected 1 to 16 markets";
const E_LEN: &str = "updateIndexPrices: marketIds and indexPrices differ in length";
const E_ORDER: &str = "updateIndexPrices: marketIds must be strictly ascending";
const E_FUTURE: &str = "updateIndexPrices: timestamp is more than 60 s ahead of the block";

#[test]
fn refuse_each_mistake_of_the_sender_in_the_order_of_the_spec() {
    let mut w = World::new(whole_specs(&[1_000; 3]));
    w.canary(canary_of(A), A);
    w.set_now(T0 + 15);
    let late = T0 + 15 + 61;
    let ids17: Vec<u64> = (1..=17).collect();
    let mut cut = raw_batch(&[A, B], &[1_000, 1_000], T0 + 15);
    cut.truncate(cut.len() - 1);
    let mut wild = raw_batch(&[A], &[1_000], T0 + 15);
    wild[4 + 24..4 + 32].copy_from_slice(&u64::MAX.to_be_bytes());
    let wide = {
        // A market id that is no uint64.
        let mut b = raw_batch(&[A], &[1_000], T0 + 15);
        let at = b.len() - 32 * 3; // the id's word
        b[at] = 1;
        b
    };
    // 1 before 2: the calldata before the caller.
    for (caller, bad) in [(ADMIN, &cut), (BOB, &cut), (ADMIN, &wild), (BOB, &wild), (BOB, &wide)] {
        w.rejected(caller, bad, E_DATA);
    }
    w.rejected(ADMIN, &batch(&[], 0)[..4], E_DATA);
    // 2 before everything about the arrays, and before any market is read.
    for bad in [
        batch(&[(A, 1_000)], T0 + 15),
        batch(&[], T0 + 15),
        raw_batch(&ids17, &ids17, late),
        raw_batch(&[A, B], &[1], late),
        batch(&[(B, 1), (A, 1)], late),
        batch(&[(99, 1)], T0 + 15),
    ] {
        w.rejected(BOB, &bad, E_NOT_ORACLE);
    }
    // 3 before 4, 5 and 6.
    w.rejected(ADMIN, &raw_batch(&[], &[], late), E_COUNT);
    w.rejected(ADMIN, &raw_batch(&[], &[1], late), E_COUNT);
    w.rejected(ADMIN, &raw_batch(&ids17, &[1; 17], T0 + 15), E_COUNT);
    w.rejected(ADMIN, &raw_batch(&[1; 17], &[1; 3], late), E_COUNT);
    // 4 before 5 and 6.
    w.rejected(ADMIN, &raw_batch(&[A], &[], late), E_LEN);
    w.rejected(ADMIN, &raw_batch(&[A], &[1, 2], T0 + 15), E_LEN);
    w.rejected(ADMIN, &raw_batch(&[B, A], &[1], late), E_LEN);
    w.rejected(ADMIN, &raw_batch(&[A], &[1; 17], T0 + 15), E_LEN);
    // 5 before 6.
    w.rejected(ADMIN, &batch(&[(B, 1_000), (A, 1_000)], late), E_ORDER);
    w.rejected(ADMIN, &batch(&[(A, 1_000), (A, 1_000)], T0 + 15), E_ORDER);
    w.rejected(ADMIN, &batch(&[(A, 1_000), (C, 1_000), (B, 1_000)], T0 + 15), E_ORDER);
    w.rejected(ADMIN, &batch(&[(A, 1_000), (C, 1_000), (C, 0)], T0 + 15), E_ORDER);
    w.rejected(ADMIN, &batch(&[(99, 0), (98, 0)], T0 + 15), E_ORDER);
    // 6, judged as sent (T0 + 76 floors into the allowed range), before any item is judged.
    w.rejected(ADMIN, &batch(&[(A, 1_000)], late), E_FUTURE);
    w.rejected(ADMIN, &batch(&[(A, 0), (99, 1)], late), E_FUTURE);
    w.rejected(ADMIN, &batch(&[(A, 1_000)], (T0 + 15) * 1_000), E_FUTURE);
    w.rejected(ADMIN, &batch(&[(A, 1_000)], u64::MAX), E_FUTURE);
    assert!(!w.swept(canary_of(A), A));
    // Exactly 60 s ahead is accepted.
    let mut c = copy(&w);
    c.push(&[(A, 1_000)], T0 + 15 + 60);
    assert_eq!(c.windows(A), (1_000, T0 + 75, T0 + 75));
    assert!(c.swept(canary_of(A), A));
    // No oracle: refused before the arrays are looked at, for the admin too.
    storage::save_oracle(&mut w.ctx, Address::ZERO).unwrap();
    for caller in [ADMIN, BOB, Address::ZERO] {
        w.rejected(caller, &batch(&[], late), E_NO_ORACLE);
        w.rejected(caller, &batch(&[(A, 1_000)], T0 + 15), E_NO_ORACLE);
        w.rejected(caller, &cut, E_DATA);
    }
    // The oracle is a role of its own: the admin alone may not push.
    storage::save_oracle(&mut w.ctx, BOB).unwrap();
    w.rejected(ADMIN, &batch(&[(A, 1_000)], T0 + 15), E_NOT_ORACLE);
    w.go(BOB, &batch(&[(A, 1_000)], T0 + 15)).unwrap();
}

#[test]
fn refuse_gas_static_calls_sub_accounts_and_delegatecall() {
    let mut w = World::new(whole_specs(&[1_000; 16]));
    w.set_now(T0 + 15);
    let items = |n: u64| (1..=n).map(|m| (m, 1_000)).collect::<Vec<_>>();
    for n in [1u64, 6, 16] {
        let input = batch(&items(n), T0 + 15);
        let cost = 20_000 + 50_000 * n;
        let mut c = copy(&w);
        let before = whole(&c);
        let r = run_perp_dex_call(&input, cost - 1, ADMIN, U256::ZERO, false, &mut c.ctx);
        assert!(matches!(r, Err(crate::PerpError::OutOfGas)), "{n}: {r:?}");
        assert!(whole(&c) == before && take_logs(&mut c.ctx).is_empty());
        let r = run_perp_dex_call(&input, cost, ADMIN, U256::ZERO, false, &mut c.ctx).unwrap();
        assert_eq!((r.gas_used, r.reverted, r.bytes.len()), (cost, false, 0), "{n} markets");
        assert_eq!(told(&take_logs(&mut c.ctx)).len(), n as usize);
        // A refusal for another reason pays for its markets too.
        let r = run_perp_dex_call(&input, GAS, BOB, U256::ZERO, false, &mut c.ctx).unwrap();
        assert_eq!((r.gas_used, r.reverted), (cost, true));
        let r = run_perp_dex_call(&input, GAS, ADMIN, U256::ZERO, true, &mut c.ctx);
        assert!(matches!(r, Err(crate::PerpError::StaticRestrictionViolation)), "static: {r:?}");
        assert!(take_logs(&mut c.ctx).is_empty());
    }
    // Refused for its lengths: the base alone, whatever the length word claims.
    let ids17: Vec<u64> = (1..=17).collect();
    let mut huge = batch(&items(1), T0 + 15);
    let at = 4 + 32 * 3 + 24;
    assert_eq!(huge[at..at + 8], 1u64.to_be_bytes(), "the first array's length word");
    huge[at..at + 8].copy_from_slice(&u64::MAX.to_be_bytes());
    for (what, input) in [("0", batch(&[], T0 + 15)), ("17", raw_batch(&ids17, &ids17, T0 + 15)), ("huge", huge)] {
        let r = run_perp_dex_call(&input, 20_000, ADMIN, U256::ZERO, false, &mut w.ctx).unwrap();
        assert_eq!((r.gas_used, r.reverted), (20_000, true), "{what}");
    }
    // A contract may be the oracle; code run on another's behalf may not push.
    let input = batch(&items(2), T0 + 15);
    let mut c = copy(&w);
    c.ctx.journal_mut().inner.depth = 2;
    c.ctx.journal_mut().set_precompile_call_target(Some(BOB));
    let r = c.run(ADMIN, &input);
    assert!(r.reverted && revert_reason(&r).contains("DELEGATECALL"));
    c.ctx.journal_mut().set_precompile_call_target(Some(PERP_DEX_ADDRESS));
    let r = c.run(BOB, &input);
    assert_eq!((r.reverted, revert_reason(&r).as_str()), (true, E_NOT_ORACLE));
    assert!(!c.run(ADMIN, &input).reverted, "a contract oracle");
    // Not through a sub-account.
    let create = crate::interface::IPerpDex::createSubAccountCall { name: "o".into() };
    w.quick(ADMIN, &create.abi_encode());
    let sub = Address::from_slice(&w.last_out[12..32]);
    storage::save_oracle(&mut w.ctx, sub).unwrap();
    let wrapped = asSubAccountCall { subAccount: sub, data: input.into() }.abi_encode();
    let r = w.run(ADMIN, &wrapped);
    assert!(r.reverted, "asSubAccount must not wrap an oracle push");
    assert!(take_logs(&mut w.ctx).is_empty());
}

/// An encoding `abi.encode` never makes (the arrays in the other order, or one shared by both) is
/// `invalid calldata`, for the 20,000 it is charged: never run for less than its markets cost.
#[test]
fn refuse_encodings_no_encoder_makes() {
    let mut w = World::new(whole_specs(&[1_000; 3]));
    w.set_now(T0 + 15);
    let word = |v: u64| U256::from(v).to_be_bytes::<32>().to_vec();
    let build = |words: &[u64]| -> Vec<u8> {
        let mut b = updateIndexPricesCall::SELECTOR.to_vec();
        words.iter().for_each(|&v| b.extend(word(v)));
        b
    };
    let ts = T0 + 15;
    let plain = build(&[0x60, 0xc0, ts, 2, A, B, 2, 990, 980]);
    assert_eq!(plain, batch(&[(A, 990), (B, 980)], ts));
    for (what, bad) in [
        ("prices first", build(&[0xc0, 0x60, ts, 2, 990, 980, 2, A, B])),
        ("one array for both", build(&[0x60, 0x60, ts, 2, A, B])),
        ("a gap", build(&[0x80, 0xe0, ts, 0, 2, A, B, 2, 990, 980])),
    ] {
        w.rejected(ADMIN, &bad, E_DATA);
        let r = run_perp_dex_call(&bad, GAS, ADMIN, U256::ZERO, false, &mut w.ctx).unwrap();
        assert_eq!((r.gas_used, r.reverted), (20_000, true), "{what}");
    }
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// §5 Skips of ordinary input
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// Good, price 0, halted, above the maximum, not newer, good, unknown: the good ones are done whole,
/// each other one touches nothing but what the spec gives it.
#[test]
fn skip_a_mixed_batch() {
    let mut w = World::new(whole_specs(&[1_000; 6]));
    for m in 1..=6 {
        w.canary(canary_of(m), m);
    }
    w.set_now(T0 + 30);
    w.push_one(5, 1_000, T0 + 30);
    w.canary(BOB, 5);
    w.quick(ADMIN, &status(C, 2));
    assert!(w.swept(canary_of(5), 5));
    // ids 1 good, 2 price 0, 3 halted, 4 above max, 5 not newer, 6 good, 77 unknown.
    let items = [(1, 990), (2, 0), (3, 700), (4, 1_000_001), (5, 900), (6, 1_000_000), (77, 5)];
    let mut alone = copy(&w);
    let logs = w.push(&items, T0 + 15);
    assert_eq!(told(&logs), [1, 3, 6]);
    assert_eq!(
        skips(&logs),
        [(2, 0, E_PRICE_0.into()), (4, 0, E_MAX.into()), (77, 0, E_UNKNOWN.into())]
    );
    for (m, want) in [(1, true), (2, false), (3, false), (4, false), (6, true)] {
        assert_eq!(w.swept(canary_of(m), m), want, "market {m}");
    }
    assert!(!w.swept(BOB, 5), "5 is not swept");
    let t = T0 + 15;
    assert_eq!(w.windows(1), (990, t, t));
    assert_eq!(w.windows(2), (1_000, T0, T0));
    assert_eq!(w.windows(3), (700, t, T0), "halted: the index moves, the mark does not");
    assert_eq!(w.mark(3), 1_000);
    assert_eq!(w.windows(4), (1_000, T0, T0));
    assert_eq!(w.windows(5), (1_000, T0 + 30, T0 + 30));
    assert_eq!(w.windows(6), (1_000_000, t, t));
    // Exactly the batch of the three items that count.
    alone.forget_trades([2, 4, 5]);
    let l2 = alone.push(&[(1, 990), (3, 700), (6, 1_000_000)], t);
    assert_eq!(diff(&whole(&w), &whole(&alone)), BTreeSet::new());
    let rest: Vec<Log> =
        logs.iter().filter(|l| !is::<IndexPriceStepSkipped>(l)).cloned().collect();
    assert_eq!(rows_of(&rest), rows_of(&l2));
}

/// Every combination of a bad price, an unknown market, a halt and an old window is what the single
/// push makes of it, with its text and its order of the checks.
#[test]
fn skip_reads_like_the_single_push() {
    let mut w = World::new(whole_specs(&[1_000; 3]));
    w.set_now(T0 + 15);
    for halted in [false, true] {
        if halted {
            w.quick(ADMIN, &status(A, 2));
        }
        for m in [A, 0, 77, u64::MAX] {
            for p in [0, 1, 1_000, 1_000_000, 1_000_001, u64::MAX] {
                for ts in [T0 + 15, T0 + 14, T0, 0] {
                    let what = format!("market {m} price {p} at {ts}, halted {halted}");
                    one_equals_single(&w, m, p, ts, &what);
                }
            }
        }
    }
}

/// A call of nothing but skips, and one of nothing but old windows, succeeds and writes nothing.
#[test]
fn skip_all_items() {
    let mut w = World::new(whole_specs(&[1_000; 3]));
    w.set_now(T0 + 15);
    let before = whole(&w);
    let logs = w.push(&[(A, 0), (B, u64::MAX), (99, 1)], T0 + 15);
    assert_eq!((logs.len(), skips(&logs).len()), (3, 3));
    assert_eq!(w.push(&[(A, 5), (B, 6), (C, 7)], T0 + 14).len(), 0);
    assert_eq!(diff(&before, &whole(&w)), BTreeSet::new());
}

/// A halted market has its index and nothing else: no stop, no liquidation, no close by another
/// market's episode. A global halt stops every sweep. Reduce-only is a normal market.
#[test]
fn skip_halted_markets_have_no_later_stage() {
    let build = || {
        let mut w = missing_world();
        w.canary(canary_of(A), A);
        w.canary(canary_of(B), B);
        w.canary(canary_of(C), C);
        w.set_now(T0 + 15);
        w
    };
    let items = [(A, 900), (B, 700), (C, 930)];
    let mut w = build();
    w.quick(ADMIN, &status(B, 2));
    let logs = w.push(&items, T0 + 15);
    assert_eq!(told(&logs), [A, B, C]);
    assert_eq!(evs::<MarkPriceUpdated>(&logs)[1].markPrice, 1_010, "the frozen mark");
    assert_eq!(w.windows(B), (700, T0 + 15, T0));
    assert_eq!((w.pos(BOB, B).amount, w.pos(ALICE, B).amount), (10, 100));
    assert_eq!(liq_markets(&logs, ALICE), [A]);
    assert!(w.flagged(ALICE) && !w.swept(canary_of(B), B));
    assert!(w.swept(canary_of(A), A) && w.swept(canary_of(C), C));
    // C's stop fires; one on a halted market does not.
    let mut w = build();
    w.quick(ADMIN, &status(C, 2));
    let logs = w.push(&items, T0 + 15);
    assert!(evs::<AlgoOrderTriggered>(&logs).is_empty() && !w.swept(canary_of(C), C));

    let mut w = build();
    w.quick(ADMIN, &setGlobalStatusCall { status: 2 }.abi_encode());
    let logs = w.push(&items, T0 + 15);
    assert_eq!(logs.len(), 3, "three price rows and nothing else");
    assert_eq!([A, B, C].map(|m| w.windows(m).2), [T0; 3]);
    assert_eq!([A, B, C].map(|m| w.windows(m).0), [900, 700, 930]);

    let (mut w, mut n) = (build(), build());
    w.quick(ADMIN, &setGlobalStatusCall { status: 1 }.abi_encode());
    let (l, ln) = (w.push(&items, T0 + 15), n.push(&items, T0 + 15));
    assert_eq!(rows_of(&l), rows_of(&ln), "reduce-only changes nothing here");
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// §7.9 Resend
// ═════════════════════════════════════════════════════════════════════════════════════════════

#[test]
fn resend_after_a_partial_round() {
    let mut w = missing_world();
    w.canary(canary_of(B), B);
    w.set_now(T0 + 15);
    let first = w.push(&[(A, 990), (B, 0), (C, 990)], T0 + 15);
    assert_eq!(told(&first), [A, C]);
    // Work that a second sweep of A or C would find.
    w.canary(canary_of(A), A);
    w.canary(canary_of(C), C);
    let logs = w.push(&[(A, 500), (B, 1_000), (C, 500)], T0 + 15);
    assert_eq!(told(&logs), [B]);
    assert!(skips(&logs).is_empty());
    assert_eq!((w.mark(A), w.mark(C)), (990, 990), "the price already written stands");
    assert!(w.swept(canary_of(B), B) && !w.swept(canary_of(A), A) && !w.swept(canary_of(C), C));
    // The two calls together are one complete round.
    let before = whole(&w);
    let writes = w.ctx.perp_write_count();
    let again = batch(&[(A, 990), (B, 1_000), (C, 990)], T0 + 15);
    assert!(w.go(ADMIN, &again).unwrap().is_empty());
    assert_eq!(w.ctx.perp_write_count(), writes, "nothing is written");
    assert_eq!(diff(&before, &whole(&w)), BTreeSet::new());
}

#[test]
fn resend_the_parts_make_the_whole() {
    let build = || {
        let mut w = missing_world();
        w.set_wallet(ALICE, d(30_000)); // no account is moved by two markets
        w.set_now(T0 + 15);
        w
    };
    let (mut a, mut b) = (build(), build());
    a.push(&[(A, 990), (B, 1_000), (C, 930)], T0 + 15);
    b.push(&[(A, 990), (B, u64::MAX), (C, 930)], T0 + 15);
    b.go(ADMIN, &batch(&[(A, 990), (B, 1_000), (C, 930)], T0 + 15)).unwrap();
    assert_eq!(diff(&whole(&a), &whole(&b)), BTreeSet::new());
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// §7.4 Markets with accounts of their own: a batch is the single pushes
// ═════════════════════════════════════════════════════════════════════════════════════════════

fn lp(m: u64) -> Address {
    user(9_000 + m as u32)
}

/// How big one market's crowd is.
#[derive(Clone, Copy)]
struct Crowd {
    losers: u32,
    stops: u32,
    leftovers: u32,
    stranded: u32,
    waiting: u32,
    entries: u32,
    /// Holders of 1 on the other side of one account of as many: what an ADL needs.
    winners: u32,
}

const CROWD: Crowd =
    Crowd { losers: 6, stops: 9, leftovers: 3, stranded: 5, waiting: 4, entries: 3, winners: 7 };

/// The accounts of market `m` (all at a mark of $1,000, meant for a push to $900). `lp(m)` is the
/// other side of all of them and leaves a bid of `bid` at $900.
fn crowd(w: &mut World, m: u64, c: Crowd, bid: u64) {
    let base = m as u32 * 1_000 + 100_000;
    let mut n = base;
    let mut fresh = |w: &mut World, iso: bool| {
        n += 1;
        let u = user(n);
        w.enroll(u, d(1_000));
        if iso {
            w.quick(u, &setMarginTypeCall { marketId: m, marginType: ISOLATED }.abi_encode());
        }
        w.quick(u, &setLeverageCall { marketId: m, leverage: 10 }.abi_encode());
        u
    };
    w.enroll(lp(m), BIG);
    w.quick(lp(m), &setMarginTypeCall { marketId: m, marginType: ISOLATED }.abi_encode());
    if c.winners > 0 {
        // Held by one isolated account that $900 bankrupts, against `winners` shorts of 1.
        let whale = fresh(w, true);
        w.set_wallet(whale, d(100 * i128::from(c.winners)));
        w.quick(whale, &gtc(m, BUY, 1_000, u64::from(c.winners)));
        for _ in 0..c.winners {
            let u = fresh(w, true);
            w.quick(u, &setLeverageCall { marketId: m, leverage: 2 }.abi_encode());
            w.quick(u, &mkt(m, SELL, 1));
        }
        assert_eq!(w.pos(whale, m).amount, i64::from(c.winners));
        w.set_wallet(whale, 0);
    }
    for i in 0..c.losers {
        let u = fresh(w, i % 2 == 0);
        w.deal(lp(m), u, m, 1, 1_000);
        w.set_wallet(u, if i % 2 == 0 { 0 } else { d(60) });
        if i % 3 == 1 {
            w.quick(u, &order(m, SELL, 1_200, 1, LIMIT, GTC, RO));
        }
    }
    for i in 0..c.stops {
        let u = fresh(w, i % 4 == 1);
        w.deal(lp(m), u, m, 1, 1_000);
        let input = match i % 3 {
            0 => stop_market(m, SELL, 950, 0, CLOSE_POSITION),
            1 => trailing(m, SELL, 1, 400),
            _ => stop_market(m, SELL, 940, 1, RO),
        };
        w.quick(u, &input);
    }
    for _ in 0..c.leftovers {
        // A fixed stop that outlived its position: it fires and places nothing.
        let u = fresh(w, false);
        w.deal(lp(m), u, m, 1, 1_000);
        w.quick(u, &stop_market(m, SELL, 930, 1, RO));
        w.deal(lp(m), u, m, -1, 1_000);
    }
    for _ in 0..c.waiting {
        let u = fresh(w, false);
        w.deal(lp(m), u, m, -1, 1_000);
        w.quick(u, &trailing_from(m, BUY, 905, 1, 500));
    }
    for _ in 0..c.entries {
        let u = fresh(w, false);
        w.quick(lp(m), &gtc(m, SELL, 1_000, 1));
        w.quick(u, &with_tpsl(m, BUY, 1_000, 1, 1_100, 945));
    }
    for i in 0..c.stranded {
        // Above the upper edge of a 10 % band around $900.
        let u = fresh(w, false);
        w.quick(u, &gtc(m, BUY, 991 + u64::from(i % 8), 1));
    }
    if bid > 0 {
        w.quick(lp(m), &gtc(m, BUY, 900, bid));
    }
}

/// Three crowded markets with intervals of 15, 5 and 60 s and funding epochs of 60, 30 and 60 s, a
/// 10 % band and a fee.
fn own_world(c: Crowd, bid: u64, funding: bool) -> World {
    let mk = |id, interval, i| Spec {
        interval,
        band_bps: 1_000,
        fee_bps: 2_000,
        funding: funding.then_some(i),
        ..Spec::whole(id, 1_000, &T10)
    };
    let mut w = World::new(vec![mk(A, 15, 100), mk(B, 5, -100), mk(C, 60, 200)]);
    if funding {
        for (m, f) in [(A, 60), (B, 30), (C, 60)] {
            w.update_market(m, |c| c.fundingInterval = f);
        }
    }
    for m in [A, B, C] {
        crowd(&mut w, m, c, bid);
    }
    w
}

#[test]
fn own_accounts_a_batch_is_the_single_pushes() {
    let w = own_world(CROWD, 12, true);
    let mut w = w;
    let (mut epochs, mut most) = (0, 0);
    // Quiet rounds through every kind of boundary, then the fall, a bounce, and calm.
    let prices = [1_000, 1_000, 1_003, 1_000, 1_000, 1_000, 900, 940, 890, 900, 900];
    for (i, p) in prices.into_iter().enumerate() {
        let now = T0 + 15 * (i as u64 + 1);
        w.set_now(now);
        let what = format!("round {i}");
        let (b, logs) = own_equals_singles(&w, &[(A, p), (B, p), (C, p)], now, &what);
        // C's window moves every fourth round only.
        let written = told(&logs);
        assert_eq!(written, if now % 60 == 0 { vec![A, B, C] } else { vec![A, B] }, "{what}");
        for m in [A, B, C] {
            let step = b.specs[(m - 1) as usize].interval;
            let mut b = copy(&b);
            assert_eq!(b.windows(m).2, now - now % step, "{what}: the window of {m}");
        }
        let f = evs::<FundingRateComputed>(&logs).len();
        epochs += f;
        most = most.max(f);
        w = b;
    }
    assert!(epochs >= 6 && most >= 2, "epochs {epochs}, at most {most} in one batch");
    for m in [A, B, C] {
        assert!(w.pos(user(m as u32 * 1_000 + 100_001), m).amount == 0, "the whale of {m}");
    }
}

/// Every budget is the market's own: in each of three markets one push's worth is spent in full.
#[test]
fn own_budgets_are_per_market() {
    // 35 placing fires (24 fixed, 11 trailing) against 30, 45 liquidations against 50 − 30.
    let c = Crowd { losers: 45, stops: 35, leftovers: 0, stranded: 0, waiting: 0, entries: 0, winners: 0 };
    let mut w = own_world(c, 40, false);
    w.set_now(T0 + 15);
    let items = [(A, 900), (B, 900), (C, 900)];
    let (b, logs) = own_equals_singles(&w, &items, T0 + 15, "fires and steps");
    let rows: Vec<_> = evs::<SweepBacklog>(&logs)
        .iter()
        .map(|r| (r.marketId, r.moreRemaining, r.deferredLegs, r.placingFires, r.liquidationSteps))
        .collect();
    assert_eq!(rows, [A, B, C].map(|m| (m, true, 4 | 16, 30, 20)));
    let mut b = b;
    assert!([A, B, C].iter().all(|&m| b.deferred(m)));

    // 70 fires that place nothing against 64; 70 activations against 64; 70 expiries against 64.
    let c = Crowd { losers: 1, stops: 0, leftovers: 70, stranded: 70, waiting: 70, entries: 0, winners: 0 };
    let w = {
        let mut w = own_world(c, 5, false);
        w.set_now(T0 + 15);
        w
    };
    let (_, logs) = own_equals_singles(&w, &items, T0 + 15, "no-op fires, activations, expiries");
    let rows: Vec<_> = evs::<SweepBacklog>(&logs)
        .iter()
        .map(|r| (r.marketId, r.deferredLegs, r.noopFires, r.placingFires))
        .collect();
    assert_eq!(rows, [A, B, C].map(|m| (m, 1 | 2 | 8, 64, 0)));
    for m in [A, B, C] {
        let act = evs::<AlgoOrderActivated>(&logs).iter().filter(|e| e.marketId == m).count();
        let exp = evs::<OrderCancelled>(&logs).iter().filter(|e| e.marketId == m && e.reason == 4).count();
        assert_eq!((act, exp), (64, 64), "market {m}");
    }

    // 100 ADL fills in each market against 128 for one.
    let c = Crowd { losers: 0, stops: 0, leftovers: 0, stranded: 0, waiting: 0, entries: 0, winners: 100 };
    let mut w = own_world(c, 0, false);
    w.set_now(T0 + 15);
    let (_, logs) = own_equals_singles(&w, &items, T0 + 15, "ADL fills");
    for m in [A, B, C] {
        assert_eq!(evs::<Adl>(&logs).iter().filter(|a| a.marketId == m).count(), 100, "market {m}");
    }
    assert!(evs::<SweepBacklog>(&logs).is_empty());
}

/// The cap of 4 faulted candidates is each market's too, and a faulted candidate is no faulted step:
/// with no fee recipient every loser that reaches the fee-paying bid faults after writing.
#[test]
fn own_four_faulted_candidates_per_market() {
    let _lock = crate::trading::tests::lock_tripwire_counter();
    let saved = crate::sweep_skip::snapshot();
    let _allow = crate::sweep_skip::allow_sweep_skip();
    let c = Crowd { losers: 12, stops: 0, leftovers: 0, stranded: 0, waiting: 0, entries: 0, winners: 0 };
    let mut w = own_world(c, 0, false);
    for m in [A, B, C] {
        // 40 bids of one lot, each its owner's: a fault takes none of them away.
        let bidder = user(95_000 + m as u32);
        w.enroll(bidder, BIG);
        let rates = crate::interface::IPerpDex::setUserFeeRatesCall {
            user: bidder,
            makerFeePpm: 1_000,
            takerFeePpm: 0,
        };
        w.quick(ADMIN, &rates.abi_encode());
        for _ in 0..40 {
            w.quick(bidder, &gtc(m, BUY, 900, 1));
        }
    }
    storage::save_admin(&mut w.ctx, Address::ZERO).unwrap();
    w.set_now(T0 + 15);
    let (mut b, logs) =
        own_equals_singles(&w, &[(A, 900), (B, 900), (C, 900)], T0 + 15, "faulted candidates");
    assert!(skips(&logs).is_empty(), "no step failed");
    let s: Vec<_> = evs::<SweepItemSkipped>(&logs).iter().map(|e| (e.marketId, e.quarantined)).collect();
    let want: Vec<_> = [A, B, C].into_iter().flat_map(|m| [(m, true); 4]).collect();
    assert_eq!(s, want);
    for m in [A, B, C] {
        let row = evs::<SweepBacklog>(&logs).into_iter().find(|r| r.marketId == m).unwrap();
        assert!(!row.moreRemaining && row.uncheckedPositions > 0, "market {m}: the cap stopped it");
        assert!(!b.deferred(m));
    }
    crate::sweep_skip::restore(&saved);
}

/// Epochs of several markets that end in one batch, with accounts of their own and mixed intervals,
/// are the single pushes' epochs: their rates, slots and boundaries.
#[test]
fn own_epochs_of_several_markets_end_in_one_batch() {
    let mut w = own_world(CROWD, 12, true);
    w.set_now(T0 + 15);
    w.push(&[(A, 1_000), (B, 1_000), (C, 1_000)], T0 + 15);
    // One push after a silence of ten minutes crosses many boundaries at once.
    w.set_now(T0 + 615);
    let (mut b, logs) =
        own_equals_singles(&w, &[(A, 950), (B, 1_010), (C, 1_000)], T0 + 615, "after a silence");
    let f: Vec<u64> = evs::<FundingRateComputed>(&logs).iter().map(|e| e.marketId).collect();
    assert_eq!(f, [A, B, C]);
    for m in evs::<MarkPriceUpdated>(&logs) {
        assert!(m.nextFundingTime > T0 + 615 && m.nextFundingTime <= T0 + 615 + 60, "{}", m.marketId);
        assert_eq!(b.windows(m.marketId).2, m.priceWindowTs);
    }
    b.go(ADMIN, &batch(&[(A, 950), (B, 1_010), (C, 1_000)], T0 + 615)).unwrap();
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// §7.3 A batch of one is the single push
// ═════════════════════════════════════════════════════════════════════════════════════════════

#[test]
fn one_market_is_the_single_push() {
    // Crowds, with and without an epoch end, with and without a crossed budget.
    for (c, funding) in [(CROWD, true), (Crowd { losers: 60, stops: 40, ..CROWD }, false)] {
        let mut w = own_world(c, 12, funding);
        for (dt, p) in [(15u64, 1_000u64), (30, 900), (75, 870), (300, 1_200)] {
            w.set_now(T0 + dt);
            for m in [A, B, C] {
                for ts in [T0 + dt, T0 + dt + 60, T0 + 5] {
                    one_equals_single(&w, m, p, ts, &format!("market {m} to {p} at +{dt}, stamp {ts}"));
                }
            }
            w.push(&[(A, p), (B, p), (C, p)], T0 + dt);
        }
    }
    // Accounts across markets: the missing leg, the continuation, the flag.
    let mut w = missing_world();
    for (dt, items) in [(15u64, [(A, 900), (B, 950), (C, 930)]), (60, [(A, 890), (B, 700), (C, 930)])] {
        w.set_now(T0 + dt);
        for (m, p) in items {
            one_equals_single(&w, m, p, T0 + dt, &format!("missing_world {m} to {p} at +{dt}"));
        }
        w.push_one(A, items[0].1, T0 + dt);
        for (m, p) in items {
            one_equals_single(&w, m, p, T0 + dt, &format!("after A: {m} to {p} at +{dt}"));
        }
    }
    // A halted market, its forfeited epoch, its first push after the resume.
    let mut w = own_world(CROWD, 12, true);
    w.set_now(T0 + 15);
    w.push(&[(A, 1_000), (B, 1_000), (C, 1_000)], T0 + 15);
    for s in [2, 0] {
        for m in [A, B, C] {
            w.quick(ADMIN, &status(m, s));
        }
        let t = w.now + 60;
        w.set_now(t);
        for m in [A, B, C] {
            one_equals_single(&w, m, 900, t, &format!("market {m}, status {s}"));
        }
        w.push(&[(A, 905), (B, 905), (C, 905)], t);
    }
}

/// The hand-back ramp from the book-derived price, and both bases, with a book and a last trade.
#[test]
fn one_market_after_the_book_and_in_both_basis_modes() {
    for mode in [0u8, 1] {
        let mut w = World::new(vec![hspec(A, 100_000), hspec(B, 100_000)]);
        w.join(ALICE, BIG, false);
        for m in [A, B] {
            w.quick(ADMIN, &setBasisModeCall { marketId: m, mode }.abi_encode());
            w.quick(DAVE, &gtc(m, BUY, 101_000, 5_000));
            w.quick(DAVE, &gtc(m, SELL, 101_400, 5_000));
        }
        let (mut now, mut ramped) = (T0, 0);
        for i in 0..40 {
            now += 15;
            w.set_now(now);
            if i % 4 == 1 {
                w.quick(ALICE, &mkt(A, BUY, 10));
                w.quick(ALICE, &mkt(B, SELL, 10));
            }
            if i < 6 {
                for m in [A, B] {
                    w.go(ADMIN, &from_book(m)).unwrap();
                }
                continue;
            }
            let (pa, pb) = (100_500 + i * 7, 99_800 + i * 11);
            one_equals_single(&w, A, pa, now, &format!("mode {mode}, round {i}"));
            let (b, logs) = own_equals_singles(&w, &[(A, pa), (B, pb)], now, "a quiet round");
            ramped += usize::from(evs::<MarkPriceUpdated>(&logs)[0].indexPrice != pa);
            w = b;
        }
        assert!(ramped >= 15, "the 300 s ramp was not reached: {ramped}");
    }
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// §7.8 An engine fault costs one market one step
// ═════════════════════════════════════════════════════════════════════════════════════════════

use perp_core::keys::{
    algo_up_prices_key, market_key, position_registry_key, premium_accumulator_key, trail_meta_key,
};

/// A crowd whose stops place nothing: stage 1 writes, and never reads the registry whose corruption
/// is stage 2's fault here.
const QUIET: Crowd = Crowd { stops: 0, entries: 0, ..CROWD };

/// Three rounds in, one push before `now`, a window of every market.
fn fault_world(c: Crowd) -> (World, u64) {
    let mut w = own_world(c, 12, true);
    for r in 1..=3 {
        w.set_now(T0 + 15 * r);
        w.push(&[(A, 1_000), (B, 1_000), (C, 1_000)], T0 + 15 * r);
    }
    let now = T0 + 75;
    assert_eq!(now % 60, 0);
    w.set_now(now);
    (w, now)
}

/// The blob that makes each stage of market `m` fail as a whole.
fn stage_blob(m: u64, stage: u8) -> (B256, Vec<u8>) {
    match stage {
        0 => (premium_accumulator_key(m), vec![0xc1]),
        1 => (algo_up_prices_key(m), vec![7; 7]),
        _ => (position_registry_key(m), vec![7; 19]),
    }
}

/// A corrupt structure in one stage of one market, for every market and stage: the row, what stands,
/// what is undone, what is not tried, and that the other two markets are as without it.
#[test]
fn fault_a_corrupt_structure_costs_one_step() {
    let _lock = crate::trading::tests::lock_tripwire_counter();
    let saved = crate::sweep_skip::snapshot();
    let items = [(A, 900), (B, 900), (C, 900)];
    for stage in 0..3u8 {
        let (mut w, now) = fault_world(if stage == 2 { QUIET } else { CROWD });
        let mut good = copy(&w);
        good.push(&items, now);
        let (pre, full) = (whole(&w), whole(&good));
        let old = [A, B, C].map(|m| w.windows(m).2);
        for bad in [A, B, C] {
            for deferred in [false, true] {
                let what = format!("market {bad}, stage {stage}, deferred {deferred}");
                let _allow = crate::sweep_skip::allow_sweep_skip();
                let mut f = copy(&w);
                storage::save_deferred_work(&mut f.ctx, bad, deferred).unwrap();
                let (key, junk) = stage_blob(bad, stage);
                let was = storage::load_blob(&mut f.ctx, key).unwrap();
                storage::store_blob(&mut f.ctx, key, &junk).unwrap();
                let count = crate::sweep_skip::last_perp_sweep_skip().0;
                f.forget_trades([A, B, C]);
                let balances = f.balances();
                let logs = f.attempt(ADMIN, &batch(&items, now)).expect("the call stands");
                let got = skips(&logs);
                assert_eq!(got.len(), 1, "{what}: {got:?}");
                assert_eq!((got[0].0, got[0].1), (bad, stage), "{what}");
                assert!(!got[0].2.is_empty() && got[0].2.len() <= 256);
                let (n, kind, market) = crate::sweep_skip::last_perp_sweep_skip();
                assert_eq!((n - count, kind, market), (1, 4 + stage, bad), "{what}: the counters");
                assert_eq!(told(&logs), [A, B, C].into_iter().filter(|&m| m != bad || stage > 0).collect::<Vec<_>>());

                // What stands of the faulted market.
                let stamp = |m: u64, f: &mut World| f.windows(m).2;
                assert_eq!(stamp(bad, &mut f), if stage == 0 { old[bad as usize - 1] } else { now }, "{what}");
                assert_eq!(f.mark(bad), if stage == 0 { 1_000 } else { 900 }, "{what}");
                let of = |v: Vec<u64>| v.into_iter().filter(|&m| m == bad).count();
                let fired = of(evs::<AlgoOrderTriggered>(&logs).iter().map(|e| e.marketId).collect());
                let act = of(evs::<AlgoOrderActivated>(&logs).iter().map(|e| e.marketId).collect());
                let liq = of(evs::<Liquidation>(&logs).iter().map(|e| e.marketId).collect());
                let row = of(evs::<SweepBacklog>(&logs).iter().map(|e| e.marketId).collect());
                assert_eq!((fired > 0, act > 0, liq, row), (stage == 2, stage == 2, 0, 0), "{what}");
                assert_eq!(f.deferred(bad), deferred, "{what}: the bit is left as it was");
                if stage < 2 {
                    let meta = f.ctx.clone().journal_mut().take_perp_delta();
                    let key = trail_meta_key(bad);
                    assert_eq!(meta.get(&key).map(|e| e.bytes.clone()), pre.get(&key).cloned(), "{what}: the peaks");
                }
                // Every key that is not of the faulted market is what the good call made of it.
                let mut mine = copy(&w);
                let others: Vec<_> = items.into_iter().filter(|i| i.0 != bad).collect();
                mine.push(&others, now);
                let theirs = diff(&pre, &whole(&mine));
                let mut own = copy(&w);
                own.push(&[(bad, 900)], now);
                let bads = diff(&pre, &whole(&own));
                let got = whole(&f);
                for k in theirs.difference(&bads) {
                    assert_eq!(got.get(k), full.get(k), "{what}: another market's key");
                }
                for k in diff(&pre, &got) {
                    assert!(theirs.contains(&k) || bads.contains(&k) || k == key || k == market_key(bad), "{what}: a stray write");
                }
                if stage == 0 {
                    let shared: BTreeSet<_> = theirs.union(&BTreeSet::from([key, market_key(bad)])).copied().collect();
                    assert!(diff(&whole(&mine), &got).is_subset(&shared), "{what}: stage 0 left something");
                }
                // `liquidate()` is still there after a stage 1 fault.
                let victim = user(bad as u32 * 1_000 + 100_000 + CROWD.winners + 2);
                if stage == 1 {
                    let mut l = copy(&f);
                    assert_eq!(l.pos(victim, bad).amount, 1);
                    l.attempt(ERIN, &liquidate(victim, bad)).unwrap();
                    assert_eq!(l.pos(victim, bad).amount, 0, "{what}");
                }
                // Repaired, the next round does what was missed.
                storage::store_blob(&mut f.ctx, key, &was).unwrap();
                f.mirror(&balances, &logs);
                f.set_now(now + 60);
                let logs = f.push(&items, now + 60);
                assert!(skips(&logs).is_empty(), "{what}");
                assert_eq!(f.pos(victim, bad).amount, 0, "{what}: liquidated a round later");
                assert!(!f.deferred(bad));
            }
        }
    }
    crate::sweep_skip::restore(&saved);
}

/// All three stages of three markets at once, and a stage 1 fault in every market: no sweep, three
/// prices.
#[test]
fn fault_several_in_one_call() {
    let _lock = crate::trading::tests::lock_tripwire_counter();
    let saved = crate::sweep_skip::snapshot();
    let _allow = crate::sweep_skip::allow_sweep_skip();
    let (w, now) = fault_world(QUIET);
    for (stages, prices) in [([0u8, 1, 2], vec![B, C]), ([1, 1, 1], vec![A, B, C]), ([2, 2, 2], vec![A, B, C]), ([0, 0, 0], vec![])] {
        let mut f = copy(&w);
        for (m, s) in [A, B, C].into_iter().zip(stages) {
            let (k, junk) = stage_blob(m, s);
            storage::store_blob(&mut f.ctx, k, &junk).unwrap();
        }
        let count = crate::sweep_skip::last_perp_sweep_skip().0;
        let logs = f.attempt(ADMIN, &batch(&[(A, 900), (B, 900), (C, 900)], now)).unwrap();
        assert_eq!(told(&logs), prices);
        let mut got: Vec<(u64, u8)> = skips(&logs).iter().map(|s| (s.0, s.1)).collect();
        got.sort();
        assert_eq!(got, [A, B, C].into_iter().zip(stages).collect::<Vec<_>>());
        assert_eq!(crate::sweep_skip::last_perp_sweep_skip().0 - count, 3);
        assert!(evs::<Liquidation>(&logs).is_empty());
    }
    crate::sweep_skip::restore(&saved);
}

/// The single push keeps its rule: the same faults revert it whole.
#[test]
fn fault_the_single_push_still_reverts() {
    let _allow = crate::call::allow_backstop();
    let _lock = crate::trading::tests::lock_tripwire_counter();
    let (w, now) = fault_world(QUIET);
    for stage in 0..3u8 {
        let mut f = copy(&w);
        let (k, junk) = stage_blob(A, stage);
        storage::store_blob(&mut f.ctx, k, &junk).unwrap();
        let before = whole(&f);
        let out = f.run(ADMIN, &single(A, 900, now));
        assert!(out.reverted, "stage {stage}");
        assert_eq!(diff(&before, &whole(&f)), BTreeSet::new());
        assert!(take_logs(&mut f.ctx).is_empty());
    }
}

/// In the engine's own tests an engine fault of a step panics unless a test allows it; a refused
/// price does not.
#[test]
fn fault_a_step_is_strict_in_tests() {
    let _lock = crate::trading::tests::lock_tripwire_counter();
    let saved = crate::sweep_skip::snapshot();
    let (w, now) = fault_world(QUIET);
    for stage in 0..3u8 {
        let mut f = copy(&w);
        let (k, junk) = stage_blob(B, stage);
        storage::store_blob(&mut f.ctx, k, &junk).unwrap();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            f.run(ADMIN, &batch(&[(A, 900), (B, 900), (C, 900)], now))
        }));
        assert!(r.is_err(), "stage {stage} was absorbed silently");
    }
    crate::sweep_skip::restore(&saved);
    let n = crate::sweep_skip::last_perp_sweep_skip().0;
    let mut f = copy(&w);
    f.push(&[(A, 0), (B, u64::MAX), (99, 5)], now);
    assert_eq!(crate::sweep_skip::last_perp_sweep_skip().0, n, "a bad price is no engine fault");
}

/// Fault injection at every write and every read of a batch (`--features fault-inject`).
#[cfg(feature = "fault-inject")]
mod failpoints {
    use super::*;
    use crate::fault::{self, FaultKind};
    use crate::sweep_skip::SkipKind;
    use crate::PerpError;

    const SMALL: Crowd =
        Crowd { losers: 3, stops: 3, leftovers: 1, stranded: 1, waiting: 1, entries: 1, winners: 2 };
    const ITEMS: [(u64, u64); 3] = [(A, 900), (B, 900), (C, 900)];

    fn stride() -> u64 {
        env_u64("PB_FAULT_STRIDE", 1)
    }

    /// The state a stage of `m` leaves when it fails as a whole, made without the failpoint.
    fn by_corruption(w: &World, now: u64, m: u64, stage: u8) -> BTreeMap<B256, Vec<u8>> {
        let mut f = copy(w);
        let (key, junk) = stage_blob(m, stage);
        let was = storage::load_blob(&mut f.ctx, key).unwrap();
        storage::store_blob(&mut f.ctx, key, &junk).unwrap();
        let logs = f.attempt(ADMIN, &batch(&ITEMS, now)).unwrap();
        assert_eq!(skips(&logs).iter().map(|s| (s.0, s.1)).collect::<Vec<_>>(), [(m, stage)]);
        storage::store_blob(&mut f.ctx, key, &was).unwrap();
        whole(&f)
    }

    fn every_write(c: Crowd) -> BTreeMap<(u8, u64), u64> {
        let _lock = crate::trading::tests::lock_tripwire_counter();
        let saved = crate::sweep_skip::snapshot();
        let _allow = crate::sweep_skip::allow_sweep_skip();
        let _back = crate::call::allow_backstop();
        let (w, now) = fault_world(c);
        let input = batch(&ITEMS, now);
        let mut good = copy(&w);
        let balances = good.balances();
        let hits = {
            let _g = fault::arm(u64::MAX, FaultKind::Reject);
            let logs = good.attempt(ADMIN, &input).unwrap();
            assert_eq!(told(&logs), [A, B, C]);
            fault::hits()
        };
        let (pre, full) = (whole(&w), whole(&good));
        let part = |ms: &[u64]| {
            let mut x = copy(&w);
            let items: Vec<_> = ITEMS.into_iter().filter(|i| ms.contains(&i.0)).collect();
            x.go(ADMIN, &batch(&items, now)).unwrap();
            whole(&x)
        };
        // Per market: the state without it, and the keys the others write.
        let without: BTreeMap<u64, _> =
            [(A, part(&[B, C])), (B, part(&[A, C])), (C, part(&[A, B]))].into();
        let own: BTreeMap<u64, _> =
            [A, B, C].map(|m| (m, diff(&pre, &part(&[m])))).into_iter().collect();
        let mut groups: BTreeMap<(u8, u64), (BTreeMap<B256, Vec<u8>>, Vec<Row>, u64)> =
            BTreeMap::new();
        let mut seen: BTreeMap<(u8, u64), u64> = BTreeMap::new();
        for k in (1..=hits).step_by(stride() as usize) {
            let mut f = copy(&w);
            let depth = f.ctx.journal_ref().depth;
            let custody = f.custody();
            let out = {
                let _g = fault::arm(k, FaultKind::Reject);
                f.run(ADMIN, &input)
            };
            assert!(fault::take_tripped(), "write {k} of {hits}");
            let log = fault::take_skip_log();
            let logs = take_logs(&mut f.ctx);
            assert_eq!(f.ctx.journal_ref().depth, depth);
            let Some(kind) = fault::tripped_in_item() else {
                assert!(out.reverted && logs.is_empty(), "write {k}: outside every step");
                assert_eq!(diff(&pre, &whole(&f)), BTreeSet::new());
                *seen.entry((9, 0)).or_default() += 1;
                continue;
            };
            assert!(!out.reverted, "write {k} in {kind:?}: {}", revert_reason(&out));
            assert_eq!(log.len(), 1, "write {k}: one skip");
            let m = log[0].market_id;
            assert_eq!(log[0].kind, kind);
            *seen.entry((kind as u8, m)).or_default() += 1;
            assert_eq!(f.custody(), custody, "write {k}: value");
            f.check_invariants(&format!("write {k}"));
            told(&logs);
            f.mirror(&balances, &logs);
            let got = whole(&f);
            // The other markets' work is whole, whatever failed here.
            for (_, keys) in own.iter().filter(|x| *x.0 != m) {
                for key in keys.difference(&own[&m]) {
                    assert_eq!(got.get(key), full.get(key), "write {k} in {kind:?} of {m}");
                }
            }
            if (kind as u8) < SkipKind::PriceStep as u8 {
                assert!(skips(&logs).is_empty(), "write {k}: an item's fault is not the step's");
                let s = evs::<SweepItemSkipped>(&logs);
                assert_eq!((s.len(), s[0].kind, s[0].marketId), (1, kind as u8, m));
                continue;
            }
            let stage = kind as u8 - SkipKind::PriceStep as u8;
            assert_eq!(skips(&logs), [(m, stage, fault::FAULT_REASON.to_string())]);
            if stage == 0 {
                assert_eq!(diff(&got, &without[&m]), BTreeSet::new(), "write {k}: stage 0 of {m}");
            }
            // An exact rollback does not depend on where in the step the fault was.
            let g = groups
                .entry((stage, m))
                .or_insert_with(|| (got.clone(), rows_of(&logs), k));
            assert_eq!(diff(&g.0, &got), BTreeSet::new(), "writes {} and {k}: the state", g.2);
            assert_eq!(g.1, rows_of(&logs), "writes {} and {k}: the rows", g.2);
        }
        for (&(stage, m), (got, _, k)) in &groups {
            if stage < 2 || c.stops + c.entries == 0 {
                let want = by_corruption(&w, now, m, stage);
                assert_eq!(diff(got, &want), BTreeSet::new(), "write {k}: stage {stage} of {m}");
            }
        }
        crate::sweep_skip::restore(&saved);
        eprintln!("{hits} writes; by (kind, market): {seen:?}");
        seen
    }

    #[test]
    fn fault_at_every_write_costs_one_step_or_one_item() {
        let seen = every_write(SMALL);
        for m in [A, B, C] {
            for kind in [0u8, 1, 2, 4, 5] {
                assert!(seen.contains_key(&(kind, m)), "no fault in kind {kind} of {m}: {seen:?}");
            }
        }
    }

    #[test]
    fn fault_at_every_write_of_a_crowd_whose_stops_place_nothing() {
        every_write(Crowd { stops: 0, entries: 0, ..SMALL });
    }

    /// Past a budget the liquidation step writes its bit after the last candidate: a fault there is
    /// stage 2's own.
    #[test]
    fn fault_of_the_deferred_bit_undoes_the_whole_sweep() {
        let _lock = crate::trading::tests::lock_tripwire_counter();
        let saved = crate::sweep_skip::snapshot();
        let _allow = crate::sweep_skip::allow_sweep_skip();
        let mut w = World::new(whole_specs(&[1_000; 3]));
        for m in [A, B, C] {
            victims_of(&mut w, m, 3);
            storage::save_deferred_work(&mut w.ctx, m, true).unwrap();
        }
        w.set_now(T0 + 15);
        let input = batch(&ITEMS, T0 + 15);
        w.forget_trades([A, B, C]);
        let hits = {
            let _g = fault::arm(u64::MAX, FaultKind::Reject);
            copy(&w).run(ADMIN, &input);
            fault::hits()
        };
        let mut found = BTreeSet::new();
        for k in 1..=hits {
            let mut f = copy(&w);
            let balances = f.balances();
            let _g = fault::arm(k, FaultKind::Reject);
            let out = f.run(ADMIN, &input);
            fault::disarm();
            let log = fault::take_skip_log();
            if fault::tripped_in_item() != Some(SkipKind::LiquidationsStep) {
                continue;
            }
            assert!(!out.reverted);
            let m = log[0].market_id;
            found.insert(m);
            let logs = take_logs(&mut f.ctx);
            f.mirror(&balances, &logs);
            assert_eq!(skips(&logs), [(m, 2, fault::FAULT_REASON.to_string())]);
            assert!(f.deferred(m), "the bit is as it was");
            assert_eq!(f.mark(m), 900);
            for o in [A, B, C] {
                let left = (0..3).filter(|&i| f.pos(victim_of(o, i), o).amount != 0).count();
                assert_eq!(left, if o == m { 3 } else { 0 }, "victims of {o}, fault in {m}");
                assert_eq!(evs::<SweepBacklog>(&logs).iter().filter(|r| r.marketId == o).count(), usize::from(o != m));
            }
        }
        assert_eq!(found, BTreeSet::from([A, B, C]));
        crate::sweep_skip::restore(&saved);
    }

    fn victim_of(m: u64, i: u32) -> Address {
        user(500 + 10 * m as u32 + i)
    }

    fn victims_of(w: &mut World, m: u64, n: u32) {
        for i in 0..n {
            let u = victim_of(m, i);
            w.join(u, d(1_000), false);
            w.deal(DAVE, u, m, 1, 1_000);
            w.set_wallet(u, d(60));
        }
    }

    /// `Fatal` is caught by no step: at every write and at every read the call comes back as the
    /// error, and nothing of it stays.
    #[test]
    fn fault_a_fatal_error_is_never_caught() {
        let _lock = crate::trading::tests::lock_tripwire_counter();
        let saved = crate::sweep_skip::snapshot();
        let (w, now) = fault_world(SMALL);
        let input = batch(&ITEMS, now);
        let pre = whole(&w);
        let (writes, reads) = {
            let mut c = copy(&w);
            let _g = fault::arm(u64::MAX, FaultKind::Fatal);
            c.run(ADMIN, &input);
            let n = fault::hits();
            drop(_g);
            let mut c = copy(&w);
            let _r = fault::arm_read(u64::MAX);
            c.run(ADMIN, &input);
            (n, fault::read_hits())
        };
        for read in [false, true] {
            let n = if read { reads } else { writes };
            for k in (1..=n).step_by(stride() as usize) {
                let mut f = copy(&w);
                let depth = f.ctx.journal_ref().depth;
                let r = if read {
                    let _g = fault::arm_read(k);
                    run_perp_dex_call(&input, GAS, ADMIN, U256::ZERO, false, &mut f.ctx)
                } else {
                    let _g = fault::arm(k, FaultKind::Fatal);
                    run_perp_dex_call(&input, GAS, ADMIN, U256::ZERO, false, &mut f.ctx)
                };
                assert!(matches!(r, Err(PerpError::Fatal(_))), "read {read}, {k} of {n}: {r:?}");
                assert!(fault::take_skip_log().is_empty());
                assert_eq!(f.ctx.journal_ref().depth, depth);
                assert!(take_logs(&mut f.ctx).is_empty());
                assert_eq!(diff(&pre, &whole(&f)), BTreeSet::new(), "read {read}, {k}");
            }
        }
        eprintln!("{writes} writes, {reads} reads");
        assert_eq!(crate::sweep_skip::last_perp_sweep_skip().0, saved.0);
    }
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// The seeded random runs
// ═════════════════════════════════════════════════════════════════════════════════════════════

#[derive(Clone, Copy, Debug, PartialEq)]
enum Style {
    /// Any trader on any market.
    Shared,
    /// Every trader and provider on one market only: a batch must equal the single pushes.
    Own,
    /// As `Shared`, single pushes only: what two builds are compared on.
    Singles,
}

/// What the model knows of a market's prices.
#[derive(Clone, Copy, Debug, Default)]
struct Seen {
    /// Window of the index.
    index_ts: u64,
    /// Window of the mark.
    mark_ts: u64,
}

struct Random {
    w: World,
    rng: Rng,
    style: Style,
    traders: Vec<Address>,
    seen: BTreeMap<u64, Seen>,
    /// The last price sent for each market.
    walk: BTreeMap<u64, u64>,
    halted: BTreeSet<u64>,
    /// Markets whose status is not normal.
    curbed: BTreeSet<u64>,
    all_halted: bool,
    /// How many markets there are: 1 to `m`.
    m: u64,
    n: BTreeMap<&'static str, u64>,
    digest: B256,
}

fn random_specs(n: u64) -> Vec<Spec> {
    let mut v = fuzz_specs(n);
    for (s, interval) in v.iter_mut().zip([15, 5, 15, 30, 10].into_iter().cycle()) {
        s.interval = interval;
        s.band_bps = s.band_bps.min(2_000);
    }
    v
}

impl Random {
    fn new(seed: u64, style: Style, n_markets: u64) -> Random {
        let mut rng = Rng(seed);
        let specs = random_specs(n_markets);
        let mut w = World::new(specs.clone());
        for (m, f) in [(1u64, 60), (2, 20), (4, 60)] {
            w.update_market(m, |c| c.fundingInterval = f);
        }
        for s in &specs {
            if rng.chance(1, 3) {
                w.quick(ADMIN, &setBasisModeCall { marketId: s.id, mode: 1 }.abi_encode());
            }
        }
        w.set_fund(if rng.chance(1, 2) { d(500) } else { BIG });
        let markets = w.markets();
        for &m in &markets {
            w.enroll(lp(m), BIG);
            w.quick(lp(m), &setMarginTypeCall { marketId: m, marginType: ISOLATED }.abi_encode());
        }
        let mut traders = Vec::new();
        for i in 0..10u32 {
            let u = user(1_000 + i);
            w.enroll(u, d(300 + rng.below(6_000) as i128));
            for s in &specs {
                if rng.chance(1, 4) {
                    w.quick(u, &setMarginTypeCall { marketId: s.id, marginType: ISOLATED }.abi_encode());
                }
                let cap = s.tiers[0].lev as u64;
                let leverage = if rng.chance(2, 3) { cap } else { 1 + rng.below(cap) };
                w.quick(u, &setLeverageCall { marketId: s.id, leverage }.abi_encode());
            }
            traders.push(u);
        }
        let seen = markets
            .iter()
            .map(|&m| {
                let t = storage::load_index_price_state(&mut w.ctx, m).unwrap().timestamp;
                (m, Seen { index_ts: t, mark_ts: t })
            })
            .collect();
        let walk = specs.iter().map(|s| (s.id, s.mark0)).collect();
        Random {
            w,
            rng,
            style,
            traders,
            seen,
            walk,
            halted: BTreeSet::new(),
            curbed: BTreeSet::new(),
            all_halted: false,
            m: markets.len() as u64,
            n: BTreeMap::new(),
            digest: B256::ZERO,
        }
    }

    fn note(&mut self, what: &'static str, by: usize) {
        *self.n.entry(what).or_default() += by as u64;
    }

    fn is_halted(&self, m: u64) -> bool {
        self.all_halted || self.halted.contains(&m)
    }

    /// `m`'s effective age in seconds.
    fn age(&self, m: u64) -> u64 {
        self.w.now.saturating_sub(self.seen[&m].mark_ts)
    }

    fn call(&mut self, u: Address, input: &[u8]) -> Result<Vec<Log>, String> {
        let r = self.w.go(u, input);
        for m in self.w.markets() {
            let s = self.seen[&m];
            // The pushes update the model before they come here.
            let (_, i, k) = self.w.windows(m);
            assert_eq!((i, k), (s.index_ts, s.mark_ts), "the windows of {m}");
        }
        let mut h = self.digest.to_vec();
        match &r {
            Ok(logs) => {
                h.extend_from_slice(&self.w.last_out);
                for l in logs {
                    l.data.topics().iter().for_each(|t| h.extend_from_slice(t.as_slice()));
                    h.extend_from_slice(&l.data.data);
                }
            }
            Err(e) => {
                h.extend_from_slice(e.as_bytes())
            }
        }
        if self.style == Style::Singles {
            for (k, v) in whole(&self.w) {
                h.extend_from_slice(k.as_slice());
                h.extend_from_slice(&v);
            }
        }
        self.digest = primitives::keccak256(&h);
        r
    }

    /// The spec's verdict on one item: `Err` a skip, `Ok(None)` a window that is not newer,
    /// `Ok(Some(window))`.
    fn verdict(&self, m: u64, p: u64, stamp: u64) -> Result<Option<u64>, &'static str> {
        let Some(s) = self.seen.get(&m) else {
            return Err(if p == 0 { E_PRICE_0 } else { E_UNKNOWN });
        };
        if p == 0 {
            return Err(E_PRICE_0);
        }
        if p > 1_000_000 {
            return Err(E_MAX);
        }
        let window = stamp - stamp % self.w.spec(m).interval;
        Ok((window > s.index_ts).then_some(window))
    }

    fn accept(&mut self, m: u64, window: u64) {
        let halted = self.is_halted(m);
        let s = self.seen.get_mut(&m).unwrap();
        s.index_ts = window;
        if !halted {
            s.mark_ts = window;
        }
    }

    fn next_price(&mut self, m: u64, crash: Option<u64>) -> u64 {
        let cur = self.walk[&m];
        let mark0 = self.w.spec(m).mark0;
        let next = match crash {
            Some(bp) => cur - cur * bp / 10_000,
            None => {
                let bp = match self.rng.below(20) {
                    0..=13 => self.rng.below(150),
                    14..=17 => 150 + self.rng.below(800),
                    _ => 1_000 + self.rng.below(3_000),
                };
                let by = cur * bp / 10_000;
                // A pull back to the start keeps the run in range.
                if self.rng.chance(if cur < mark0 { 13 } else { 7 }, 20) { cur + by } else { cur - by }
            }
        };
        next.clamp((mark0 / 5).max(5), mark0 * 5)
    }

    fn stamp(&mut self) -> u64 {
        let oldest = self.seen.values().map(|s| s.index_ts).min().unwrap();
        let behind = self.w.now.saturating_sub(oldest);
        match self.rng.below(12) {
            0 => self.w.now + self.rng.below(61),
            1..=3 => self.w.now - self.rng.below(behind + 1),
            4 => self.w.now - self.rng.below(2_000),
            _ => self.w.now,
        }
    }

    /// An isolated position some sweep must find: a detector on `m`.
    fn plant(&mut self, m: u64) -> Option<Address> {
        let (n, at) = (self.traders.len(), self.rng.below(self.traders.len() as u64) as usize);
        let u = (0..n).map(|i| self.traders[(at + i) % n]).find(|&u| {
            let p = self.w.pos(u, m);
            p.amount != 0 && p.margin_type == ISOLATED
        })?;
        let value = i64::try_from(self.w.pos(u, m).amount.unsigned_abs() * 100_000).unwrap();
        self.w.thin(u, m, -(value * USD as i64));
        Some(u)
    }

    fn algos(&mut self, u: Address, m: u64) -> Vec<(Id, crate::interface::IPerpDex::getAlgoOrderReturn)> {
        storage::load_user_algo_orders(&mut self.w.ctx, u, m)
            .unwrap()
            .into_iter()
            .map(|id| {
                let out = self.w.view(&getAlgoOrderCall { algoId: id.into() }.abi_encode());
                (id, getAlgoOrderCall::abi_decode_returns(&out.bytes).unwrap())
            })
            .collect()
    }

    /// What a finished stage 1 leaves on `m`: nothing due, every peak at least the mark.
    fn no_stop_is_due(&mut self, m: u64, logs: &[Log]) {
        let mark = self.w.mark(m);
        let new: BTreeSet<Id> = evs::<AlgoOrderPlaced>(logs).iter().map(|e| e.algoId.0).collect();
        for u in self.w.users.clone() {
            for (id, a) in self.algos(u, m) {
                if new.contains(&id) {
                    continue; // armed by a fill of this call: first tested by the next
                }
                let sell = a.side == SELL;
                let (cb, peak) = (u128::from(a.callbackRateBps), u128::from(a.peakPrice));
                let due = if a.orderType != 4 || (a.activated && a.peakPrice == 0) {
                    // Stops trigger against the holder, take-profits for him.
                    let up = if a.orderType <= 1 || a.orderType == 4 { !sell } else { sell };
                    if up { mark >= a.triggerPrice } else { mark <= a.triggerPrice }
                } else if !a.activated {
                    if sell { mark >= a.triggerPrice } else { mark <= a.triggerPrice }
                } else {
                    let best = if sell { a.peakPrice >= mark } else { a.peakPrice <= mark };
                    assert!(best, "the peak {} of a stop on {m} is behind the mark {mark}", a.peakPrice);
                    let x = u128::from(mark) * 10_000;
                    if sell { x <= peak * (10_000 - cb) } else { x >= peak * (10_000 + cb) }
                };
                assert!(!due, "market {m} at {mark}: a stop is due after its sweep");
            }
        }
    }

    /// What finished sweeps leave: no position below its maintenance that a sweep of `swept` could
    /// have closed. An account another liquidation moved after its turn is left out.
    fn nobody_was_missed(&mut self, swept: &[u64], pre: &Balances, logs: &[Log]) {
        let mut late: BTreeSet<Address> = evs::<Adl>(logs).iter().map(|a| a.adlUser).collect();
        late.extend(evs::<Trade>(logs).iter().map(|t| t.maker));
        let busy: Vec<u64> = swept.iter().copied().filter(|&m| self.w.deferred(m)).collect();
        for u in self.w.users.clone() {
            if late.contains(&u) {
                continue;
            }
            let a = self.w.acct(u);
            for &m in swept {
                if !busy.contains(&m) {
                    assert!(!a.leg(m).iso_liquidatable(), "{u} isolated on {m} was missed");
                }
            }
            // Judged at least once: a cross position on a swept market that no stop of the call had
            // closed before the liquidations (a sweep looks at its own market's holders).
            let judged = swept.iter().any(|&m| {
                let taken = || liq_markets(logs, u).contains(&m);
                a.leg(m).cross && pre.1[&(u, m)].0 != 0 && (a.leg(m).amount != 0 || taken())
            });
            if busy.is_empty() && a.below() && judged {
                self.note("left below", 1);
                assert!(a.flagged, "{u} is below maintenance and not in liquidation");
                for l in a.legs.iter().filter(|l| l.cross && l.amount != 0) {
                    let k = l.market;
                    let old = self.age(k) > STALE_MULT * self.w.spec(k).interval;
                    assert!(
                        self.is_halted(k) || (old && !swept.contains(&k)),
                        "{u}: the leg on {k} could have been closed (age {}, swept {swept:?})",
                        self.age(k)
                    );
                }
            }
        }
    }

    /// Every cross close of the call was at a price the rules allow.
    fn closes_are_allowed(&mut self, fresh: &[u64], logs: &[Log]) {
        for l in evs::<Liquidation>(logs) {
            let k = l.marketId;
            assert!(!self.is_halted(k), "a close on a halted market");
            assert_eq!(l.markPrice, self.w.mark(k), "closed at the stored mark");
            if l.marginType == CROSSED {
                let old = self.age(k) > STALE_MULT * self.w.spec(k).interval;
                assert!(fresh.contains(&k) || !old, "a leg on {k} closed at a mark {} s old", self.age(k));
                self.note("closed at an old price", usize::from(!fresh.contains(&k)));
                self.note("exempt from the age rule", usize::from(fresh.contains(&k) && old));
            } else {
                assert!(fresh.contains(&k));
            }
        }
    }

    fn push_batch(&mut self, after_silence: bool) {
        let stamp = self.stamp();
        let whole_round = self.rng.chance(1, 3);
        let crash = self.rng.chance(1, if after_silence { 2 } else { 6 });
        let crash = crash.then(|| 500 + self.rng.below(4_000));
        let lone = self.rng.chance(1, 6);
        let mut items = Vec::new();
        for m in self.w.markets() {
            if !whole_round && self.rng.chance(1, 3) {
                continue;
            }
            let p = match self.rng.below(60) {
                0 => 0,
                1 => 1_000_001,
                2 => u64::MAX,
                _ => self.next_price(m, crash),
            };
            items.push((m, p));
        }
        if items.len() < 16 && self.rng.chance(1, 20) {
            items.push((77, if self.rng.chance(1, 2) { 0 } else { 5 }));
        }
        if lone || items.is_empty() {
            let m = 1 + self.rng.below(self.m);
            items = vec![(m, self.next_price(m, None))];
        }
        // Detectors on some markets, in the batch or not.
        let mut planted = Vec::new();
        for m in self.w.markets() {
            if self.rng.chance(1, 4) {
                if let Some(u) = self.plant(m) {
                    planted.push((u, m, self.w.pos(u, m).amount));
                }
            }
        }
        let input = batch(&items, stamp);

        // The model: who is skipped, who is written, who is swept.
        let (mut skipped, mut written, mut swept) = (Vec::new(), Vec::new(), Vec::new());
        // The price rows of each item are the single push's on the state before the call.
        let mut rows = Vec::new();
        for &(m, p) in &items {
            let mut c = copy(&self.w);
            let alone = c.w_push(m, p, stamp);
            match self.verdict(m, p, stamp) {
                Err(text) => {
                    assert_eq!(alone.unwrap_err(), text);
                    skipped.push((m, 0u8, text.to_string()));
                }
                Ok(None) => {
                    assert!(alone.unwrap().is_empty(), "an old window is silent");
                    self.note("old windows", 1);
                }
                Ok(Some(window)) => {
                    rows.extend(split(&alone.unwrap()).0);
                    written.push((m, window, p));
                    if !self.is_halted(m) {
                        swept.push(m);
                    }
                }
            }
        }
        let mut twin = copy(&self.w);
        let pre = self.w.balances();
        for &(m, window, p) in &written {
            self.accept(m, window);
            self.walk.insert(m, p);
        }
        let logs = self.call(ADMIN, &input).unwrap_or_else(|e| panic!("the batch reverted: {e}"));

        assert_eq!(told(&logs), written.iter().map(|x| x.0).collect::<Vec<_>>(), "the written markets");
        assert_eq!(skips(&logs), skipped);
        let told_rows: Vec<Row> = logs
            .iter()
            .filter(|l| is_price_row(l) && !is::<IndexPriceStepSkipped>(l))
            .map(row)
            .collect();
        assert_eq!(told_rows, rows, "stage 0 is the single push's");
        // Nothing of a sweep on a market that has none.
        for l in &logs {
            if let Some(m) = stop_row(l).or_else(|| liq_row(l)) {
                assert!(swept.contains(&m), "market {m} was swept; the spec: {swept:?}");
            }
        }
        for (u, m, amount) in planted {
            if swept.contains(&m) {
                if !self.w.deferred(m) {
                    assert!(self.w.pos(u, m).amount != amount, "{m} was not swept");
                }
                self.note("detectors taken", 1);
            } else if !evs::<Adl>(&logs).iter().any(|a| a.adlUser == u && a.marketId == m)
                && !evs::<Trade>(&logs).iter().any(|t| t.maker == u && t.marketId == m)
            {
                assert_eq!(self.w.pos(u, m).amount, amount, "{m} was swept");
                self.note("detectors left", 1);
            }
        }
        self.closes_are_allowed(&swept, &logs);
        for &m in &swept {
            if !self.w.deferred(m) {
                self.no_stop_is_due(m, &logs);
            }
        }
        self.nobody_was_missed(&swept, &pre, &logs);
        if items.len() == 1 || self.style == Style::Own {
            let mut single_logs = Vec::new();
            for &(m, p) in &items {
                if let Ok(l) = twin.go(ADMIN, &single(m, p, stamp)) {
                    single_logs.extend(l);
                }
            }
            assert_eq!(diff(&whole(&twin), &whole(&self.w)), BTreeSet::new(), "not the single pushes");
            if items.len() == 1 && skipped.is_empty() {
                assert_eq!(split(&single_logs), split(&logs), "a batch of one: the rows");
            }
            self.note("equal to single pushes", 1);
        }
        self.note("batches", 1);
        self.note("markets written", written.len());
        self.note("skipped items", skipped.len());
        self.note("fires", evs::<AlgoOrderTriggered>(&logs).len());
        self.note("activations", evs::<AlgoOrderActivated>(&logs).len());
        self.note("liquidations", evs::<Liquidation>(&logs).len());
        self.note("cross closes", evs::<Liquidation>(&logs).iter().filter(|l| l.marginType == CROSSED).count());
        self.note("episodes", evs::<CrossLiquidationStarted>(&logs).len());
        self.note("adl fills", evs::<Adl>(&logs).len());
        self.note("epochs", evs::<FundingRateComputed>(&logs).len());
        self.note("backlog rows", evs::<SweepBacklog>(&logs).len());
        // Sent again: nothing.
        if self.rng.chance(1, 5) {
            let good: Vec<_> = items.iter().copied().filter(|i| self.verdict(i.0, i.1, stamp).is_ok()).collect();
            if !good.is_empty() {
                let before = whole(&self.w);
                assert!(self.call(ADMIN, &batch(&good, stamp)).unwrap().is_empty());
                assert!(before == whole(&self.w), "a resend wrote");
                self.note("resends", 1);
            }
        }
    }

    fn push_single(&mut self) {
        let m = 1 + self.rng.below(self.m);
        let stamp = self.stamp();
        let p = self.next_price(m, None);
        let (input, window) = if self.rng.chance(1, 6) {
            let now = self.w.now;
            let window = now - now % self.w.spec(m).interval;
            (from_book(m), (window > self.seen[&m].index_ts).then_some(window))
        } else {
            (single(m, p, stamp), self.verdict(m, p, stamp).unwrap())
        };
        if let Some(window) = window {
            self.accept(m, window);
            self.walk.insert(m, p);
        }
        let pre = self.w.balances();
        let logs = self.call(ADMIN, &input).unwrap_or_else(|e| panic!("the push reverted: {e}"));
        if window.is_some() && !self.is_halted(m) {
            self.closes_are_allowed(&[m], &logs);
            if !self.w.deferred(m) {
                self.no_stop_is_due(m, &logs);
            }
            self.nobody_was_missed(&[m], &pre, &logs);
        }
        self.note("single pushes", 1);
    }

    fn step(&mut self) {
        // Now and then the feed is silent for a while; the next round may carry a stamp from inside
        // the silence.
        let silence = self.rng.chance(1, 14);
        let t = self.w.now + if silence { 40 + self.rng.below(260) } else { self.rng.below(7) };
        self.w.set_now(t);
        if silence && self.style != Style::Singles {
            return self.push_batch(true);
        }
        let i = self.rng.below(self.traders.len() as u64);
        let u = self.traders[i as usize];
        let m = if self.style == Style::Own { 1 + i % self.m } else { 1 + self.rng.below(self.m) };
        let mk = self.w.mark(m).max(1);
        let amount = self.w.pos(u, m).amount;
        let side = self.rng.pick(&[BUY, SELL]);
        let close = if amount > 0 { SELL } else { BUY };
        // `bp` away from the mark, against (`+`) or for the holder.
        let off = |bp: u64| (mk * bp / 10_000).max(1);
        // A halt lasts some 20 steps, a global one 5.
        if self.all_halted && self.rng.chance(1, 5) {
            self.all_halted = false;
            self.w.quick(ADMIN, &setGlobalStatusCall { status: 0 }.abi_encode());
        }
        if self.rng.chance(1, 20) {
            self.halted.clear();
            for mm in std::mem::take(&mut self.curbed) {
                self.w.quick(ADMIN, &status(mm, 0));
            }
        }
        if self.w.acct(u).flat() && self.rng.chance(1, 2) {
            return self.reload(u, if self.style == Style::Own { m } else { 0 });
        }
        match self.rng.below(40) {
            0..=13 => {
                // Up to nine tenths of what the wallet could carry at the leverage set.
                let lev = self.w.pos(u, m).leverage.max(1);
                let cap = (self.w.wallet(u).max(0) / USD) as u64 * lev * (1 + self.rng.below(9)) / 10;
                let qty = 1 + cap.min(45_000) / mk;
                let by = off(self.rng.below(60));
                let price = if side == BUY { mk + by } else { (mk - by.min(mk - 1)).max(1) };
                let rested = self.call(lp(m), &gtc(m, 1 - side, price, qty)).is_ok();
                let input = match self.rng.below(3) {
                    0 => {
                        let (up, down) = (mk + by + 2 + off(200 + self.rng.below(900)), (mk - by.min(mk - 1)).saturating_sub(2 + off(200 + self.rng.below(900))).max(1));
                        let (tp, sl) = if side == BUY { (up, down) } else { (down, up) };
                        let limit = if side == BUY { price + 1 } else { price.saturating_sub(1).max(1) };
                        with_tpsl(m, side, limit, qty, tp, sl)
                    }
                    _ => mkt(m, side, qty),
                };
                if self.call(u, &input).is_ok() {
                    self.note("entries", 1);
                }
                if rested && self.rng.chance(4, 5) {
                    self.cancel_book(lp(m), m);
                }
            }
            14..=15 => {
                let by = off(20 + self.rng.below(700));
                let price = if side == BUY { (mk - by.min(mk - 1)).max(1) } else { mk + by };
                let qty = 1 + self.rng.below(3_000 / mk + 2);
                let flags = if self.rng.chance(1, 3) { RO } else { 0 };
                let _ = self.call(u, &order(m, side, price, qty, LIMIT, GTC, flags));
            }
            16 => {
                let qty = 1 + self.rng.below(5_000 / mk + 1);
                let _ = self.call(lp(m), &mkt(m, side, qty));
            }
            17 => {
                if amount != 0 {
                    let _ = self.call(lp(m), &gtc(m, 1 - close, mk, amount.unsigned_abs()));
                    let _ = self.call(u, &mkt_ro(m, close, amount.unsigned_abs()));
                    self.cancel_book(lp(m), m);
                }
            }
            18..=23 => {
                if amount != 0 {
                    let q = 1 + self.rng.below(amount.unsigned_abs());
                    let by = off(30 + self.rng.below(900));
                    let against = if amount > 0 { (mk - by.min(mk - 1)).max(1) } else { mk + by };
                    let with = if amount > 0 { mk + by } else { (mk - by.min(mk - 1)).max(1) };
                    let bps = 10 * (1 + self.rng.below(60));
                    let input = match self.rng.below(5) {
                        0 => stop_market(m, close, against, 0, CLOSE_POSITION),
                        1 => stop_market(m, close, against, q, RO),
                        2 => trailing(m, close, q, bps),
                        3 => trailing_from(m, close, with, q, bps),
                        _ => {
                            let mut c = placeAlgoOrderCall::abi_decode(&stop_market(m, close, with, q, RO)).unwrap();
                            c.orderType = 3; // TAKE_PROFIT_MARKET
                            c.abi_encode()
                        }
                    };
                    if self.call(u, &input).is_ok() {
                        self.note("conditionals", 1);
                    }
                }
            }
            24 => self.cancel_book(u, m),
            25 => {
                let _ = self.call(KEEPER, &liquidate(u, m));
            }
            26 => {
                let logs = self.call(KEEPER, &drain(m)).expect("a drain does not revert");
                if !self.is_halted(m) {
                    self.closes_are_allowed_outside(&logs);
                }
            }
            27 if self.rng.chance(1, 3) => {
                // Halted, or reduce-only: a normal market for every push.
                let mm = 1 + self.rng.below(self.m);
                let s = 1 + self.rng.below(2) as u8;
                self.w.quick(ADMIN, &status(mm, s));
                self.curbed.insert(mm);
                if s == 2 {
                    self.halted.insert(mm);
                } else {
                    self.halted.remove(&mm);
                }
            }
            28 if self.rng.chance(1, 10) => {
                self.all_halted = true;
                self.w.quick(ADMIN, &setGlobalStatusCall { status: 2 }.abi_encode());
            }
            29 => {
                let t = if self.w.pos(u, m).margin_type == CROSSED { ISOLATED } else { CROSSED };
                let _ = self.call(u, &setMarginTypeCall { marketId: m, marginType: t }.abi_encode());
            }
            30..=31 => self.push_single(),
            _ if self.style == Style::Singles => self.push_single(),
            _ => self.push_batch(false),
        }
    }

    /// Fresh money for a flat account, and a leg in up to three markets (`only` when not 0).
    fn reload(&mut self, u: Address, only: u64) {
        let w = self.w.wallet(u).max(0).min(d(3_000));
        self.w.set_wallet(u, w + d(500 + self.rng.below(5_000) as i128));
        let cash = (self.w.wallet(u) / USD) as u64;
        let first = self.rng.below(self.m);
        for i in 0..if only == 0 { self.m.min(6) / 2 + 1 } else { 1 } {
            let m = if only == 0 { 1 + (first + i) % self.m } else { only };
            let mk = self.w.mark(m).max(1);
            let lev = self.w.pos(u, m).leverage.max(1);
            let qty = 1 + (cash * lev * 28 / 100).min(45_000) / mk;
            let side = self.rng.pick(&[BUY, BUY, BUY, SELL]);
            if self.call(lp(m), &gtc(m, 1 - side, mk, qty)).is_ok() {
                if self.call(u, &mkt(m, side, qty)).is_ok() {
                    self.note("entries", 1);
                }
                self.cancel_book(lp(m), m);
            }
        }
    }

    fn closes_are_allowed_outside(&mut self, logs: &[Log]) {
        for l in evs::<Liquidation>(logs) {
            let k = l.marketId;
            assert!(self.age(k) <= STALE_MULT * self.w.spec(k).interval && !self.is_halted(k));
        }
    }

    fn cancel_book(&mut self, u: Address, m: u64) {
        let ids: Vec<Id> = storage::load_buy_orders(&mut self.w.ctx, u, m)
            .unwrap()
            .iter()
            .chain(storage::load_sell_orders(&mut self.w.ctx, u, m).unwrap().iter())
            .map(|e| e.order_id)
            .collect();
        for id in ids {
            self.call(u, &cancelOrderCall { orderId: id.into(), marketId: m }.abi_encode()).unwrap();
        }
    }
}

impl World {
    /// A single push that may be refused, with no other check than the shell's.
    fn w_push(&mut self, m: u64, p: u64, ts: u64) -> Result<Vec<Log>, String> {
        let out = self.run(ADMIN, &single(m, p, ts));
        let logs = take_logs(&mut self.ctx);
        if out.reverted { Err(revert_reason(&out)) } else { Ok(logs) }
    }
}

fn random_runs(style: Style, markets: u64, base: u64, seeds: u64, steps: u64) -> (BTreeMap<&'static str, u64>, Vec<B256>) {
    let (mut total, mut digests, mut failed) = (BTreeMap::new(), Vec::new(), Vec::new());
    for i in 0..seeds {
        let seed = base + i;
        let r = std::panic::catch_unwind(|| {
            let mut f = Random::new(seed, style, markets);
            for k in 0..steps {
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f.step()));
                if let Err(e) = r {
                    eprintln!("{style:?}, seed {seed}, step {k}");
                    std::panic::resume_unwind(e);
                }
            }
            (f.n.clone(), f.digest)
        });
        match r {
            Ok((n, digest)) => {
                n.into_iter().for_each(|(k, v)| *total.entry(k).or_default() += v);
                digests.push(digest);
            }
            Err(_) => failed.push(seed),
        }
    }
    eprintln!("{style:?}, {markets} markets, {seeds} seeds of {steps} steps: {total:#?}");
    assert!(failed.is_empty(), "{style:?}: seeds {failed:?} failed");
    (total, digests)
}

fn floor(n: &BTreeMap<&'static str, u64>, what: &[&'static str]) {
    for k in what {
        assert!(n.get(k).copied().unwrap_or(0) > 0, "the runs never reached: {k}");
    }
}

/// Cross and isolated accounts over five markets. Per call: value, positions, registries, leg
/// summaries, the event mirror, every window against the model; per batch: the written markets, the
/// skips, the price rows of the single pushes, the swept markets, what may be closed at which age,
/// and that nothing a sweep could do is left.
#[test]
fn random_shared_accounts() {
    let n = random_runs(
        Style::Shared,
        5,
        env_u64("PB_BASE", 1),
        env_u64("PB_SEEDS", 6),
        env_u64("PB_STEPS", 600),
    )
    .0;
    floor(
        &n,
        &[
            "batches", "old windows", "skipped items", "detectors taken", "detectors left", "fires",
            "activations", "liquidations", "episodes", "adl fills", "epochs", "resends",
            "equal to single pushes", "closed at an old price", "exempt from the age rule",
            "left below", "conditionals",
        ],
    );
}

/// The cap of the call, which is also the most markets an account can hold.
#[test]
fn random_sixteen_markets() {
    let seeds = env_u64("PB_SEEDS", 2).div_ceil(4);
    let n = random_runs(Style::Shared, 16, env_u64("PB_BASE", 77), seeds, env_u64("PB_STEPS", 300)).0;
    floor(&n, &["batches", "liquidations", "episodes", "old windows"]);
}

/// Every account on one market: every batch leaves the state of the single pushes, byte for byte.
#[test]
fn random_own_accounts() {
    let n = random_runs(
        Style::Own,
        5,
        env_u64("PB_BASE", 1_000_000),
        env_u64("PB_SEEDS", 4),
        env_u64("PB_STEPS", 600),
    )
    .0;
    floor(&n, &["batches", "liquidations", "fires", "epochs", "skipped items"]);
}

/// Single pushes, pushes from the book and drains only. Prints a digest of every result, log and
/// state; the build before the batch must print the same.
#[test]
fn digest_of_the_old_calls() {
    let (n, d) = random_runs(Style::Singles, 5, 7, env_u64("PB_SEEDS", 4), env_u64("PB_STEPS", 600));
    floor(&n, &["single pushes", "conditionals"]);
    let all: Vec<u8> = d.iter().flat_map(|h| h.to_vec()).collect();
    eprintln!("digest of the old calls: {}", primitives::keccak256(all));
}
