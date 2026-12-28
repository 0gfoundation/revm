//! **TP/SL on entries (v47) through the long paths**: liquidation episodes that stop and go on, ADL
//! winners that keep part, walks past the touch cap, the drain of a halted market, the signed
//! cancels and sub-accounts — what [`super::attached_tpsl_spec`] left out. Written from the
//! specification (`docs/perpdex-v47-attached-tpsl-spec.md`, v0.3, read again at v0.4) and the ABI
//! docs; every number is worked out by hand in the comment next to it.
//!
//! The simulation is that suite's [`Sim`], here over up to four markets: every call goes through
//! the full shell, and after each one every market's event stream, lists, records, trigger levels,
//! caps and the total value are checked ([`Sim::ok`]). In particular an `OrderTpslAttached` whose
//! entry ends without exactly one `OrderTpslResolved`, or an id left in an index without its
//! record, fails the call that caused it; [`Sim::assert_traceless`] then only has to say that
//! nothing is left at all.
//!
//! Fixture writes, all before the action under test: the markets and the wallets (and the last
//! traded price, which [`Sim::tick`] resets so that the mark is the index). Everything else —
//! positions, the accounts liquidated first, quotes, marks, statuses, keys — is made by calls. The
//! one injected event is the fault that quarantines an account (`trading::post_flush_fault`).

use alloy_sol_types::{SolCall, SolEvent};
use context::{ContextTr, JournalTr};
use primitives::{keccak256, Address};

use super::attached_tpsl_spec::{
    announced, cancel, cancel_all, crowd, entry, extra, item, key, leg_ids, modify_in_mode,
    plain, plain_in, resolved, status_call, update_market, Call, Dir, Entry, Ev, Id, Sim,
    ADMIN, ALICE, ARMED, BOB, BUY, CAROL, CLEARED, DAVE, DEAD_SCANS, DIRS, E_2023, FOK, GTC,
    IOC, LIMIT, M, MARK, MAX_PRICE, NOTHING_OPEN, NOT_FILLED, NO_ID, PO, RO, R_ADL, R_LIQUIDATION,
    R_MARKET, R_POSITION_CLOSED, R_SIBLING, R_USER, SELL, SIGNED_TS,
};
use super::batch_cancel::{decode_statuses, Status};
use super::signed_recv_window::sign;
use crate::interface::IPerpDex::{
    asSubAccountCall, batchCancelOrdersCall, batchCancelOrdersSignedCall, cancelAllOrdersCall,
    cancelAllOrdersSignedCall, cancelMarketOrdersCall, cancelOrderSignedCall, createSubAccountCall,
    internalTransferCall, liquidateCall, modifyOrdersCall, modifyOrdersSignedCall,
    rearmLiquidationCall, setLeverageCall, setMarginTypeCall, CrossLiquidationEnded,
    CrossLiquidationStarted, PlaceItem,
};
use crate::storage;
use crate::trading::{post_flush_fault, TOUCH_CAP_REJECT};
use crate::types::{LIQ_FLAG_IN_LIQUIDATION, LIQ_FLAG_QUARANTINED};

/// $1 in quote units.
const USD: i64 = 1_000_000;
/// Triggers no mark here reaches: 40 % from the price.
const WIDE: i64 = 4_000;
/// `SweepItemSkipped.kind` of an account's cross liquidation.
const SKIP_CROSS: u8 = 1;
/// Liquidation steps one push has, less what its placing fires took (none here).
const SWEEP_STEPS: usize = 50;
/// Live makers one ordinary taker may touch, and one liquidation close.
const TOUCHES: usize = 64;
const LIQUIDATION_MAKERS: usize = 128;
/// Live removals of one `cancelMarketOrders`.
const MARKET_CANCELS: usize = 256;

// ═════════════════════════════════════════════════════════════════════════════════════════════
// Helpers
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// `e` with both triggers `k` from its price.
fn triggers(d: Dir, e: Entry, k: i64) -> Entry {
    e.tp(d.p(k)).sl(d.p(-k))
}

fn liquidate(user: Address, market: u64) -> Vec<u8> {
    liquidateCall { user, marketId: market }.abi_encode()
}

/// The account an order-life event is about; `None` for trades, balances and positions.
fn owner(e: &Ev) -> Option<Address> {
    match *e {
        Ev::Placed { user, .. }
        | Ev::Attached { user, .. }
        | Ev::Rested { user, .. }
        | Ev::Cancelled { user, .. }
        | Ev::Expired { user, .. }
        | Ev::Resolved { user, .. }
        | Ev::AlgoPlaced { user, .. }
        | Ev::Triggered { user, .. }
        | Ev::AlgoCancelled { user, .. }
        | Ev::Reduced { user, .. }
        | Ev::Skipped { user, .. }
        | Ev::Liquidated { user, .. } => Some(user),
        _ => None,
    }
}

/// `user`'s order-life events of one call, each with its market, in order.
fn rows(c: &Call, user: Address) -> Vec<(u64, Ev)> {
    c.markets
        .iter()
        .zip(&c.evs)
        .filter(|(_, e)| owner(e) == Some(user))
        .map(|(&m, &e)| (m, e))
        .collect()
}

/// `market` next to each of `evs`.
fn at(market: u64, evs: Vec<Ev>) -> Vec<(u64, Ev)> {
    evs.into_iter().map(|e| (market, e)).collect()
}

/// An entry and its TP/SL, both dropped by a cancel-all.
fn cleared(user: Address, id: Id, reason: u8) -> Vec<Ev> {
    vec![
        Ev::Cancelled { user, id, reason },
        Ev::Resolved { user, id, qty: 0, outcome: CLEARED },
    ]
}

/// Both legs of the entry `id` cancelled, the take-profit first.
fn pair_gone(user: Address, id: Id, reason: u8) -> Vec<Ev> {
    let (tp_id, sl_id) = leg_ids(id);
    [tp_id, sl_id].map(|id| Ev::AlgoCancelled { user, id, reason }).to_vec()
}

fn count(c: &Call, topic: primitives::B256) -> usize {
    c.evs.iter().filter(|e| **e == Ev::Other(topic)).count()
}

fn started(c: &Call) -> usize {
    count(c, CrossLiquidationStarted::SIGNATURE_HASH)
}

fn ended(c: &Call) -> usize {
    count(c, CrossLiquidationEnded::SIGNATURE_HASH)
}

/// `(market, amount)` of `user`'s `Liquidation` rows.
fn liquidations(c: &Call, user: Address) -> Vec<(u64, i64)> {
    rows(c, user)
        .into_iter()
        .filter_map(|(m, e)| match e {
            Ev::Liquidated { amount, .. } => Some((m, amount)),
            _ => None,
        })
        .collect()
}

impl Sim {
    /// Markets 1 ..= `n`, all like [`Sim::new`]'s but with a ±50 % price band.
    fn with_markets(n: u64) -> Self {
        let mut s = Sim::new();
        let mut market = storage::load_market(&mut s.ctx, M).unwrap().unwrap();
        market.price_band_bps = 5_000;
        for id in 1..=n {
            market.market_id = id;
            crate::tests::save_live_market(&mut s.ctx, &market).unwrap();
            storage::save_mark_price(&mut s.ctx, id, MARK).unwrap();
        }
        s.markets = (1..=n).collect();
        s
    }

    /// The helpers speak about market `m` from here on.
    fn on(&mut self, m: u64) -> &mut Self {
        assert!(self.markets.contains(&m));
        self.m = m;
        self
    }

    fn crossed(&mut self, u: Address) {
        self.ok(u, &setMarginTypeCall { marketId: self.m, marginType: 0 }.abi_encode());
    }

    fn liq_flags(&mut self, u: Address) -> u8 {
        storage::load_account(&mut self.ctx, u).unwrap().liq_flags
    }

    fn wallet(&mut self, u: Address) -> i64 {
        storage::load_account(&mut self.ctx, u).unwrap().perp_wallet_balance.try_into().unwrap()
    }

    fn deferred(&mut self, m: u64) -> bool {
        storage::load_market(&mut self.ctx, m).unwrap().unwrap().deferred_work != 0
    }

    /// `(book orders, live conditionals, attached triggers)` of `u`, market by market.
    fn loads(&mut self, u: Address) -> Vec<(usize, usize, usize)> {
        let at = self.m;
        let v = self.markets.clone().into_iter().map(|m| self.on(m).load(u)).collect();
        self.m = at;
        v
    }

    fn amounts(&mut self, u: Address) -> Vec<i64> {
        let at = self.m;
        let v = self.markets.clone().into_iter().map(|m| self.on(m).amount(u)).collect();
        self.m = at;
        v
    }

    /// A resting entry of `u` of which `by` then takes `filled`.
    fn part_filled(&mut self, u: Address, e: Entry, by: Address, filled: u64) -> Id {
        let id = self.rest_entry(u, e);
        let c = self.take(by, 1 - e.side, e.price, filled);
        assert_eq!(c.filled(c.id()), filled, "fixture");
        let want = if filled == e.qty { vec![(id, filled, ARMED)] } else { vec![] };
        assert_eq!(c.resolutions(), want, "fixture");
        id
    }

    /// `n` accounts, ISOLATED at 3x, that each take 1 contract on `side` from BOB at the mark. At
    /// 22 % against them $33.33 − $22 = $11.33 is under a sixth of the notional, so the next push
    /// liquidates each in one step. Registered in this order.
    fn victims(&mut self, side: u8, n: usize) {
        if n == 0 {
            return;
        }
        let m = self.m;
        let who: Vec<Address> = (0..n).map(|k| extra(m * 1_000 + k as u64)).collect();
        self.rest(BOB, 1 - side, MARK, n as u64);
        for &u in &who {
            self.enroll(u);
            let leverage = setLeverageCall { marketId: m, leverage: 3 }.abi_encode();
            for input in [leverage, plain_in(m, side, MARK, 1, LIMIT, IOC, 0)] {
                // Not `ok`: the checks after every one of these would be most of the run time. The
                // next checked call covers what they wrote.
                assert!(!self.raw(u, &input).reverted, "fixture");
            }
            assert_eq!(self.amount(u), Dir(side).sign(), "fixture");
        }
    }

    /// Nothing `u` ever placed, or an entry of it was to become, is left anywhere: no entry, no
    /// conditional, no record, no attached trigger. (That no index holds an id without its record
    /// is checked after every call.)
    fn assert_traceless(&mut self, u: Address) {
        assert!(self.loads(u).iter().all(|l| *l == (0, 0, 0)), "{:?}", self.loads(u));
        assert!(self.open.values().all(|a| a.user != u), "an entry was never resolved");
        for id in self.ids.clone() {
            let left = self.record(id).filter(|r| r.owner == u.into_array());
            assert!(left.is_none(), "{id:?} still has a record: {left:?}");
        }
    }
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// §1, §2 A CROSSED account's episode, in four markets
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// The direction ALICE trades in market `m`: `d`, except in market 3, where she is on the other
/// side.
fn side_in(d: Dir, m: u64) -> Dir {
    if m == 3 {
        Dir(d.close())
    } else {
        d
    }
}

/// What ALICE holds, for `d` = BUY (SELL mirrors all of it):
///
/// | market | position | live legs | resting |
/// |---|---|---|---|
/// | 1 | long 30 | `held[0]`, for 30 | `deep`: 10 at 6,500, untouched |
/// | 2 | long 9 | `held[1]`, for 5 | `part[0]`: 10 at the mark, 4 filled |
/// | 3 | short 9 | `held[2]`, for 5 | `part[1]`: 10 at the mark, 4 filled |
/// | 4 | long 3 | none | `part[2]`: 10 at the mark, 3 filled, a stop-loss only |
struct Held {
    held: [Id; 3],
    deep: Id,
    part: [Id; 3],
    /// The entries behind `part`.
    of: [Entry; 3],
}

/// ALICE, CROSSED at 3x (a sixth of the notional is maintenance), holding [`Held`] with `wallet`
/// dollars; in market `m` she comes after `victims[m − 1]` accounts in the registry the sweep
/// walks. With `far`, every trigger is 40 % away; without, only market 1's are.
fn account(d: Dir, wallet: i64, victims: [usize; 4], far: bool) -> (Sim, Held) {
    let mut s = Sim::with_markets(4);
    for m in 1..=4 {
        s.on(m).victims(side_in(d, m).open(), victims[m as usize - 1]);
        s.crossed(ALICE);
        s.leverage(ALICE, 3);
    }
    let near = |k: i64| if far { WIDE } else { k };
    let x = side_in(d, 3);

    let wide = triggers(d, entry(d, 30), WIDE);
    let h1 = s.on(1).part_filled(ALICE, wide, BOB, 30);
    let deep = s.rest_entry(ALICE, Entry { qty: 10, ..wide }.at(d.p(-3_500)));

    let h2 = s.on(2).part_filled(ALICE, triggers(d, entry(d, 5), near(500)), BOB, 5);
    let e2 = triggers(d, entry(d, 10), near(600));
    let p2 = s.part_filled(ALICE, e2, BOB, 4);

    let h3 = s.on(3).part_filled(ALICE, triggers(x, entry(x, 5), near(500)), BOB, 5);
    let e3 = entry(x, 10).tp(x.p(near(400))).sl(x.p(-near(600)));
    let p3 = s.part_filled(ALICE, e3, BOB, 4);

    let e4 = entry(d, 10).tp(0).sl(d.p(-near(600)));
    let p4 = s.on(4).part_filled(ALICE, e4, BOB, 3);

    s.set_wallet(ALICE, wallet * USD);
    let g = d.sign();
    assert_eq!(s.amounts(ALICE), [30 * g, 9 * g, -9 * g, 3 * g], "fixture");
    assert_eq!(s.loads(ALICE), [(1, 2, 2), (1, 2, 2), (1, 2, 2), (1, 0, 1)], "fixture");
    assert_eq!(s.liq_flags(ALICE), 0);
    (s, Held { held: [h1, h2, h3], deep, part: [p2, p3, p4], of: [e2, e3, e4] })
}

/// ALICE with $900, her episode stopped by the step budget between markets 2 and 3, and then met by
/// a taker in market 3.
///
/// Market 1 moves 30 % against her: 30 · $30 = $900 lost, so her cross balance is exactly $0
/// against $350 of maintenance in market 1 (a short: $650) and $150 + $150 + $50 in the others. The
/// push has 50 steps and 48 accounts before hers take one each. Her two cancel markets 1 and 2;
/// market 3 still has orders, and the push is over.
fn interrupted(d: Dir) -> (Sim, Held) {
    let (mut s, a) = account(d, 900, [SWEEP_STEPS - 2, 0, 0, 0], false);
    let crash = d.p(-3_000);
    s.on(1).rest(DAVE, d.open(), crash, 48);
    let before = s.amounts(ALICE);
    let c = s.tick(crash);

    assert_eq!(c.evs.iter().filter(|e| matches!(e, Ev::Liquidated { .. })).count(), 48);
    assert!(liquidations(&c, ALICE).is_empty(), "no step was left for a close");
    let mut want = at(1, cleared(ALICE, a.deep, R_LIQUIDATION));
    want.extend(at(1, pair_gone(ALICE, a.held[0], R_LIQUIDATION)));
    want.extend(at(2, cleared(ALICE, a.part[0], R_LIQUIDATION)));
    want.extend(at(2, pair_gone(ALICE, a.held[1], R_LIQUIDATION)));
    assert_eq!(rows(&c, ALICE), want);
    assert_eq!((started(&c), ended(&c)), (1, 0));
    assert_eq!(s.liq_flags(ALICE), LIQ_FLAG_IN_LIQUIDATION, "the episode is not over");
    assert_eq!(s.amounts(ALICE), before);
    assert_eq!(s.loads(ALICE), [(0, 0, 0), (0, 0, 0), (1, 2, 2), (1, 0, 1)]);
    assert!(s.deferred(1), "and the drain of market 1 knows");

    // BOB comes for 2 at her price in market 3. She is in liquidation, so her entry is cancelled
    // (3) instead of filled, and since that is no cancel-all its 4 filled contracts get their legs.
    let x = side_in(d, 3);
    let c = s.on(3).take(BOB, x.close(), MARK, 2);
    assert_eq!(c.filled(c.id()), 0);
    let mut want =
        vec![Ev::Cancelled { user: ALICE, id: a.part[1], reason: R_LIQUIDATION }];
    want.extend(resolved(ALICE, a.of[1], a.part[1], 4, ARMED));
    assert_eq!(rows(&c, ALICE), at(3, want));
    s.assert_legs(ALICE, a.of[1], a.part[1], 4);
    assert_eq!(s.loads(ALICE)[2..], [(0, 4, 0), (1, 0, 1)]);
    assert_eq!(s.amounts(ALICE), before);
    (s, a)
}

/// The next call takes the episode up where it stopped: it cancels market 3 — the legs the taker's
/// walk has just armed included — and market 4, whose part-filled entry it removes itself, so that
/// one gets no legs; then it closes everything (at $0 of equity every close is at the mark), market
/// 1 first, the others by maintenance. Nothing of ALICE's is left anywhere.
#[test]
fn an_episode_stopped_between_two_markets_is_finished_by_the_next_call() {
    for d in DIRS {
        let (mut s, a) = interrupted(d);
        let x = side_in(d, 3);
        s.on(1).rest(DAVE, d.open(), d.p(-3_000), 30);
        s.on(2).rest(CAROL, d.open(), MARK, 9);
        s.on(3).rest(CAROL, x.open(), MARK, 9);
        s.on(4).rest(CAROL, d.open(), MARK, 3); // behind ALICE's own entry
        let (more, c) = s.on(1).drain();
        assert!(!more);

        let mut want = at(3, pair_gone(ALICE, a.held[2], R_LIQUIDATION));
        want.extend(at(3, pair_gone(ALICE, a.part[1], R_LIQUIDATION)));
        want.extend(at(4, cleared(ALICE, a.part[2], R_LIQUIDATION)));
        assert_eq!(rows(&c, ALICE)[..want.len()], want[..]);
        assert_eq!(c.resolutions(), vec![(a.part[2], 0, CLEARED)]);
        assert_eq!(c.algo_cancels().len(), 4, "nothing was armed on the way");
        let g = d.sign();
        assert_eq!(
            liquidations(&c, ALICE),
            vec![(1, 30 * g), (2, 9 * g), (3, -9 * g), (4, 3 * g)]
        );
        assert!(!c.evs.iter().any(|e| matches!(e, Ev::Adl { .. })), "the quotes took it all");
        assert_eq!((started(&c), ended(&c)), (0, 1), "the same episode, and its end");
        assert_eq!((s.liq_flags(ALICE), s.wallet(ALICE)), (0, 0));
        assert_eq!(s.amounts(ALICE), [0; 4]);
        s.assert_traceless(ALICE);
        assert!(storage::load_user_markets(&mut s.ctx, ALICE).unwrap().is_empty());
    }
}

/// How much there is left for an episode of `u` to do: markets with an order, markets with a
/// position. One step takes one off.
fn work(s: &mut Sim, u: Address) -> usize {
    let orders = s.loads(u).iter().filter(|(book, live, _)| book + live > 0).count();
    orders + s.amounts(u).iter().filter(|a| **a != 0).count()
}

/// 1, 2 or 3 steps are left for ALICE in each of four pushes, one per market, each of which turns
/// against her; after the first a taker meets her last resting entry. The first push takes exactly
/// that many markets off her orders, every later call of the episode makes progress, and it ends
/// within one `liquidate` after the pushes, with nothing left.
///
/// Her $1,362 is what the four moves cost: 30 · $30 + 9 · $22 + 9 · $22 + 3 · $22. All her closes
/// are at the marks, so she ends at exactly $0 whatever the order. With 1 step, the sweep of market
/// 2 also closes its 49 other accounts against ALICE's still resting entry before it comes to her:
/// the first of them ends it with reason 3 inside the push, and the cancel-all that follows takes
/// the legs away again.
#[test]
fn an_episode_makes_progress_in_every_call_and_ends() {
    for d in DIRS {
        for steps in 1..=3 {
            let tag = format!("{d:?}, {steps} steps");
            let n = SWEEP_STEPS - steps;
            let (mut s, a) = account(d, 1_362, [n; 4], true);
            let own = [30, 9, 9, 3];
            let to = |m: u64| side_in(d, m).p(if m == 1 { -3_000 } else { -2_200 });
            for m in 1..=4 {
                // Room at the new mark for the victims and for her.
                let qty = n as u64 + own[m as usize - 1];
                s.on(m).rest(DAVE, side_in(d, m).open(), to(m), qty);
            }
            let mut met = 0;
            for m in 1..=4 {
                let before = work(&mut s, ALICE);
                let c = s.on(m).tick(to(m));
                let others = c.evs.iter().filter(|e| match e {
                    Ev::Liquidated { user, .. } => *user != ALICE,
                    _ => false,
                });
                assert_eq!(others.count(), n, "{tag}: market {m}: the accounts before hers");
                let after = work(&mut s, ALICE);
                assert!(after < before || before == 0, "{tag}: market {m}: {before} -> {after}");
                met += c.resolutions().iter().filter(|r| r.2 == ARMED).count();
                if m > 1 {
                    continue;
                }
                assert_eq!((started(&c), s.liq_flags(ALICE)), (1, 1), "{tag}");
                assert_eq!(before - after, steps, "{tag}");
                let left = s.loads(ALICE).iter().filter(|l| **l != (0, 0, 0)).count();
                assert_eq!(left, 4 - steps, "{tag}");
                let c = s.on(4).take(CAROL, d.close(), MARK, 1);
                assert_eq!(c.cancels(), vec![(a.part[2], R_LIQUIDATION)], "{tag}");
                assert_eq!(c.resolutions(), vec![(a.part[2], 3, ARMED)], "{tag}");
                assert_eq!(s.loads(ALICE)[3], (0, 1, 0), "{tag}");
            }
            // In a push: market 2's entry with 1 step, market 3's with 1 (the fourth push finds
            // market 4's already ended by CAROL).
            assert_eq!(met, if steps == 1 { 2 } else { 0 }, "{tag}");
            if s.liq_flags(ALICE) != 0 {
                let before = work(&mut s, ALICE);
                let c = s.ok(CAROL, &liquidate(ALICE, 1));
                assert!(work(&mut s, ALICE) < before, "{tag}");
                assert_eq!(ended(&c), 1, "{tag}");
            }
            assert_eq!((s.liq_flags(ALICE), s.wallet(ALICE)), (0, 0), "{tag}");
            assert_eq!(s.amounts(ALICE), [0; 4], "{tag}");
            s.assert_traceless(ALICE);
        }
    }
}

// ── The episode does not go on ───────────────────────────────────────────────────────────────

/// What brings ALICE back over maintenance.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Cure {
    /// Market 1 turns to 10 % in her favour: 30 · $10 = $300 over her $900, against at most $550 +
    /// $350 of maintenance.
    Price,
    /// Her sub-account sends her $100,000.
    Deposit,
}

/// The account recovers right after the taker armed the legs. The push that finds it healthy ends
/// the episode and touches nothing else: the four legs in market 3 and the part-filled entry in
/// market 4 are as they were. From then on they work like any others: the entry is filled by the
/// next taker (the account is no longer frozen) and arms for all 10; the legs of the cancelled
/// entry close its 4 and only those, those of the older one its 5.
#[test]
fn legs_armed_during_an_episode_work_after_the_account_recovers() {
    for d in DIRS {
        for cure in [Cure::Price, Cure::Deposit] {
            let tag = format!("{d:?} {cure:?}");
            let (mut s, a) = interrupted(d);
            let x = side_in(d, 3);
            let g = d.sign();
            let c = match cure {
                Cure::Price => s.on(1).tick(d.p(1_000)),
                Cure::Deposit => {
                    let sub = s.sub_account(200_000);
                    let send = internalTransferCall {
                        to: ALICE,
                        fromWallet: 1,
                        toWallet: 1,
                        amount: 100_000 * USD as u64,
                    };
                    s.via(sub, send.abi_encode());
                    assert_eq!(s.liq_flags(ALICE), LIQ_FLAG_IN_LIQUIDATION, "until a sweep looks");
                    s.on(4).tick(MARK)
                }
            };
            assert_eq!((started(&c), ended(&c)), (0, 1), "{tag}");
            assert!(rows(&c, ALICE).is_empty(), "{tag}: {:?}", rows(&c, ALICE));
            assert_eq!(s.liq_flags(ALICE), 0, "{tag}");
            assert_eq!(s.loads(ALICE), [(0, 0, 0), (0, 0, 0), (0, 4, 0), (1, 0, 1)], "{tag}");
            s.on(3).assert_legs(ALICE, a.of[1], a.part[1], 4);

            // Market 4: the other 7 of the entry fill.
            let c = s.on(4).take(BOB, d.close(), MARK, 7);
            assert_eq!(c.filled(c.id()), 7, "{tag}");
            assert_eq!(c.resolutions(), vec![(a.part[2], 10, ARMED)], "{tag}");
            s.assert_legs(ALICE, a.of[2], a.part[2], 10);

            // Market 3, 4 % her way: the younger pair's take-profit.
            let ((old_tp, old_sl), (tp_id, sl_id)) = (leg_ids(a.held[2]), leg_ids(a.part[1]));
            s.on(3).rest(CAROL, x.open(), x.p(390), 4);
            let c = s.tick(x.p(400));
            assert_eq!((c.triggered(), c.filled(tp_id)), (vec![tp_id], 4), "{tag}");
            assert_eq!(c.algo_cancels(), vec![(sl_id, R_SIBLING)], "{tag}");
            assert_eq!(s.amount(ALICE), -5 * g, "{tag}");
            assert_eq!((s.algo_qty(old_tp), s.algo_qty(old_sl)), (Some(5), Some(5)), "{tag}");
            // Then 5 % the other way: the older pair's stop-loss closes the rest of the position.
            s.rest(CAROL, x.open(), x.p(-510), 5);
            let c = s.tick(x.p(-500));
            assert_eq!((c.triggered(), c.filled(old_sl)), (vec![old_sl], 5), "{tag}");
            assert_eq!(c.algo_cancels(), vec![(old_tp, R_POSITION_CLOSED)], "{tag}");
            assert_eq!(s.load(ALICE), (0, 0, 0), "{tag}");

            // Market 4's stop-loss, for all 10.
            let sl_id = leg_ids(a.part[2]).1;
            s.on(4).rest(CAROL, d.open(), d.p(-610), 10);
            let c = s.tick(d.p(-600));
            assert_eq!((c.triggered(), c.filled(sl_id)), (vec![sl_id], 10), "{tag}");
            assert!(c.algo_cancels().is_empty(), "{tag}: it had no pair");
            assert_eq!(s.amounts(ALICE), [30 * g, 9 * g, 0, 0], "{tag}");
            assert_eq!(s.liq_flags(ALICE), 0, "{tag}");
            s.assert_traceless(ALICE);
        }
    }
}

/// The next pass of the episode faults instead: it has cancelled markets 3 and 4 and is closing
/// market 1 when the attempt fails, so all of it is rolled back and the account is quarantined. The
/// four legs in market 3 and the entry in market 4 are back exactly. While the account is
/// quarantined its entry is still cancelled with 3 when a taker meets it (and arms), a leg still
/// fires for its quantity, and no sweep touches the rest. Re-armed by the admin, the episode
/// finishes and leaves nothing.
#[test]
fn legs_armed_during_an_episode_work_while_the_account_is_quarantined() {
    let _lock = super::lock_tripwire_counter();
    let _allow = crate::sweep_skip::allow_sweep_skip();
    for d in DIRS {
        let (mut s, a) = interrupted(d);
        let x = side_in(d, 3);
        let g = d.sign();
        s.on(1).rest(DAVE, d.open(), d.p(-3_000), 30);
        let c = {
            let _fault = post_flush_fault::arm(ALICE);
            s.drain().1
        };
        assert_eq!(rows(&c, ALICE), at(1, vec![SKIPPED]));
        assert_eq!(s.liq_flags(ALICE), LIQ_FLAG_IN_LIQUIDATION | LIQ_FLAG_QUARANTINED);
        assert_eq!(s.loads(ALICE), [(0, 0, 0), (0, 0, 0), (0, 4, 0), (1, 0, 1)]);
        s.on(3).assert_legs(ALICE, a.of[1], a.part[1], 4);

        let c = s.on(4).take(BOB, d.close(), MARK, 7);
        let mut want = vec![Ev::Cancelled { user: ALICE, id: a.part[2], reason: R_LIQUIDATION }];
        want.extend(resolved(ALICE, a.of[2], a.part[2], 3, ARMED));
        assert_eq!((c.filled(c.id()), rows(&c, ALICE)), (0, at(4, want)));

        let (tp_id, sl_id) = leg_ids(a.part[1]);
        s.on(3).rest(CAROL, x.open(), x.p(390), 4);
        let c = s.tick(x.p(400));
        assert_eq!((c.triggered(), c.filled(tp_id)), (vec![tp_id], 4));
        assert_eq!(c.algo_cancels(), vec![(sl_id, R_SIBLING)]);
        assert!(liquidations(&c, ALICE).is_empty(), "the sweep passes a quarantined account over");
        assert_eq!(s.amounts(ALICE), [30 * g, 9 * g, -5 * g, 3 * g]);
        assert_eq!(s.loads(ALICE), [(0, 0, 0), (0, 0, 0), (0, 2, 0), (0, 1, 0)]);
        s.refused(CAROL, &liquidate(ALICE, 1), "liquidate: account quarantined");

        // The 4 closed at CAROL's quote made 4 · $3.90, the 5 still open are $4 up each: $35.60 in
        // all, under the $50 the smallest position needs. So all four are closed, at the marks.
        let rearm = rearmLiquidationCall { user: ALICE, marketId: 1, kind: 1 };
        s.ok(ADMIN, &rearm.abi_encode());
        s.on(2).rest(CAROL, d.open(), MARK, 9);
        s.on(3).rest(CAROL, x.open(), x.p(400), 5);
        s.on(4).rest(CAROL, d.open(), MARK, 3);
        let c = s.ok(CAROL, &liquidate(ALICE, 1));
        let mut want = at(3, pair_gone(ALICE, a.held[2], R_LIQUIDATION));
        let sl_id = leg_ids(a.part[2]).1;
        want.push((4, Ev::AlgoCancelled { user: ALICE, id: sl_id, reason: R_LIQUIDATION }));
        assert_eq!(rows(&c, ALICE)[..3], want[..]);
        assert_eq!((c.algo_cancels().len(), ended(&c)), (3, 1));
        assert_eq!((s.liq_flags(ALICE), s.wallet(ALICE)), (0, 35_600_000));
        assert_eq!(s.amounts(ALICE), [0; 4]);
        s.assert_traceless(ALICE);
    }
}

const SKIPPED: Ev = Ev::Skipped { user: ALICE, id: NO_ID, kind: SKIP_CROSS };

/// An account quarantined by its FIRST attempt was never flagged as in liquidation. Its TP/SL
/// survive the attempt in all four markets, the ones the attempt had already cancelled included;
/// and each of its entries is cancelled with 3 by the taker that meets it, with legs for what it
/// filled — or none, for the one that had filled nothing. An opening order is refused meanwhile.
/// Re-armed, the liquidation clears it all.
#[test]
fn a_quarantined_account_keeps_its_tpsl_and_its_entries_arm_when_met() {
    let _lock = super::lock_tripwire_counter();
    let _allow = crate::sweep_skip::allow_sweep_skip();
    for d in DIRS {
        let (mut s, a) = account(d, 900, [0; 4], false);
        let crash = d.p(-3_000);
        s.on(1).rest(DAVE, d.open(), crash, 30);
        let c = {
            let _fault = post_flush_fault::arm(ALICE);
            s.tick(crash)
        };
        assert_eq!(rows(&c, ALICE), at(1, vec![SKIPPED]));
        assert_eq!((started(&c), s.liq_flags(ALICE)), (0, LIQ_FLAG_QUARANTINED));
        assert_eq!(s.loads(ALICE), [(1, 2, 2), (1, 2, 2), (1, 2, 2), (1, 0, 1)]);
        s.refused(ALICE, &entry(d, 1).at(d.p(-3_100)).call(), E_2023);

        // The deep entry first: DAVE's 30 are in front of it.
        let c = s.take(BOB, d.close(), d.p(-3_500), 31);
        assert_eq!(c.filled(c.id()), 30);
        assert_eq!(c.cancels(), vec![(a.deep, R_LIQUIDATION)]);
        assert_eq!(c.resolutions(), vec![(a.deep, 0, NOT_FILLED)]);
        for (k, filled) in [4, 4, 3].into_iter().enumerate() {
            let m = k as u64 + 2;
            let c = s.on(m).take(BOB, side_in(d, m).close(), MARK, 1);
            assert_eq!(c.filled(c.id()), 0);
            assert_eq!(c.cancels(), vec![(a.part[k], R_LIQUIDATION)]);
            assert_eq!(c.resolutions(), vec![(a.part[k], filled, ARMED)]);
            s.assert_legs(ALICE, a.of[k], a.part[k], filled);
        }
        assert_eq!(s.loads(ALICE), [(0, 2, 0), (0, 4, 0), (0, 4, 0), (0, 1, 0)]);

        let rearm = rearmLiquidationCall { user: ALICE, marketId: 1, kind: 1 };
        s.ok(ADMIN, &rearm.abi_encode());
        for (m, qty, price) in [(1, 30, crash), (2, 9, MARK), (3, 9, MARK), (4, 3, MARK)] {
            s.on(m).rest(CAROL, side_in(d, m).open(), price, qty);
        }
        let c = s.ok(CAROL, &liquidate(ALICE, 1));
        assert_eq!((started(&c), ended(&c)), (1, 1));
        assert!(c.resolutions().is_empty(), "no entry was left to resolve");
        assert_eq!(c.algo_cancels().len(), 2 + 4 + 4 + 1);
        assert!(c.algo_cancels().iter().all(|x| x.1 == R_LIQUIDATION));
        assert_eq!((s.liq_flags(ALICE), s.wallet(ALICE)), (0, 0));
        assert_eq!(s.amounts(ALICE), [0; 4]);
        s.assert_traceless(ALICE);
    }
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// §3 An ADL winner that keeps part of its position
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// ALICE holds 12 (a pair for 10, a part-filled entry for 5, a stop of her own) against CAROL's 4
/// at 3x and BOB's 8 at 1x. The market goes 22 % her way; CAROL is liquidated into an empty book,
/// and ALICE, the only one on the other side, gives up 4. Her entry and all her conditionals go
/// with 8 and no leg is created — but 8 stay open, in the same position life, without any TP/SL.
///
/// What she does next is judged on those 8: a new entry of 3 arms for 3, an entry on the other side
/// that only closes 5 arms nothing, and the pair for 3 closes 3 of the 6 that are left.
#[test]
fn an_adl_winner_that_keeps_part_starts_again_without_tpsl() {
    for d in DIRS {
        for crossed in [false, true] {
            let mut s = Sim::new();
            s.ok(ADMIN, &update_market(1_000_000, MAX_PRICE, 5_000));
            s.leverage(CAROL, 3);
            if crossed {
                s.crossed(ALICE);
            }
            let g = d.sign();
            let wide = |q| triggers(d, entry(d, q), WIDE);
            let held = s.rest_entry(ALICE, wide(10));
            s.take(CAROL, d.close(), MARK, 4);
            let c = s.take(BOB, d.close(), MARK, 6);
            assert_eq!(c.resolutions(), vec![(held, 10, ARMED)]);
            let part = s.part_filled(ALICE, wide(5), BOB, 2);
            let own = s.stop(ALICE, d.close(), d.p(-3_900), 1);
            let life = s.pos(ALICE).generation;
            assert_eq!((s.amount(ALICE), s.load(ALICE)), (12 * g, (1, 3, 2)));

            let mark = d.p(2_200);
            let c = s.tick(mark);
            assert!(c.evs.contains(&Ev::Adl { loser: CAROL, winner: ALICE, qty: 4 }));
            let mut want = cleared(ALICE, part, R_ADL);
            want.extend(pair_gone(ALICE, held, R_ADL));
            want.push(Ev::AlgoCancelled { user: ALICE, id: own, reason: R_ADL });
            assert_eq!(rows(&c, ALICE), at(M, want));
            assert_eq!((s.amount(CAROL), s.amount(ALICE)), (0, 8 * g));
            assert_eq!(s.pos(ALICE).generation, life, "the same position");
            s.assert_traceless(ALICE);

            let e = entry(d, 3).at(mark).tp(d.p(2_600)).sl(d.p(1_800));
            let id = s.part_filled(ALICE, e, BOB, 3);
            s.assert_legs(ALICE, e, id, 3);
            let o = Dir(d.close());
            let less = entry(o, 5).at(mark).tp(d.p(1_700)).sl(d.p(2_700));
            let less_id = s.rest_entry(ALICE, less);
            let c = s.take(BOB, d.open(), mark, 5);
            assert_eq!(c.resolutions(), vec![(less_id, 0, NOTHING_OPEN)]);
            assert_eq!((s.amount(ALICE), s.load(ALICE)), (6 * g, (0, 2, 0)));

            s.rest(BOB, d.open(), d.p(2_590), 3);
            let c = s.tick(d.p(2_600));
            let (tp_id, sl_id) = leg_ids(id);
            assert_eq!((c.triggered(), c.filled(tp_id)), (vec![tp_id], 3));
            assert_eq!(c.algo_cancels(), vec![(sl_id, R_SIBLING)]);
            assert_eq!(s.amount(ALICE), 3 * g);
            s.assert_traceless(ALICE);
        }
    }
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// §4 More than 64 makers in one walk
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// An IOC or market entry for 70 against 70 single-lot quotes takes 64 and expires the rest: it
/// ended partly filled, so its legs are for what the 64 opened — all of them, or 54 when the first
/// 10 closed an opposite position. A GTC or FOK is refused before anything is written.
#[test]
fn an_entry_that_meets_more_than_64_makers() {
    for d in DIRS {
        for against in [0u64, 10] {
            let b = entry(d, 70);
            for e in [b.tif(IOC), b.market(), b, b.tif(FOK)] {
                let mut s = Sim::new();
                if against > 0 {
                    s.trade(Dir(d.close()), ALICE, d.close(), against);
                }
                for _ in 0..70 {
                    s.rest(BOB, d.close(), MARK, 1);
                }
                if e.kind == LIMIT && e.tif != IOC {
                    s.refused(ALICE, &e.call(), TOUCH_CAP_REJECT);
                    continue;
                }
                let (id, c) = s.enter(ALICE, e);
                assert_eq!(c.filled(id), 64, "{e:?}");
                let expired = Ev::Expired { user: ALICE, id, filled: 64, expired: 6, reason: 0 };
                let tail = resolved(ALICE, e, id, 64 - against, ARMED);
                assert_eq!(c.evs[c.evs.len() - tail.len()..], tail[..], "{e:?}");
                assert!(c.at(expired) < c.at(tail[0]), "{e:?}");
                s.assert_legs(ALICE, e, id, 64 - against);
                assert_eq!(s.amount(ALICE), (64 - against as i64) * d.sign());
                assert_eq!(s.load(BOB).0, 6, "the other quotes were not touched");
            }
        }
    }
}

/// A GTC entry that meets exactly 64 makers is accepted: 64 fill, 6 rest with the TP/SL and no leg
/// exists. It then arms for 64 if it is cancelled, for 70 if it is completed, each less the 10 that
/// closed an opposite position.
#[test]
fn a_gtc_entry_that_fills_64_makers_and_rests() {
    for d in DIRS {
        for against in [0u64, 10] {
            for completed in [false, true] {
                let mut s = Sim::new();
                if against > 0 {
                    s.trade(Dir(d.close()), ALICE, d.close(), against);
                }
                for _ in 0..TOUCHES {
                    s.rest(BOB, d.close(), MARK, 1);
                }
                let e = entry(d, 70);
                let (id, c) = s.enter(ALICE, e);
                assert_eq!((c.filled(id), c.resolutions().len()), (64, 0));
                c.at(Ev::Rested { user: ALICE, id, price: MARK, qty: 6 });
                assert_eq!(s.load(ALICE), (1, 0, 2));
                let (c, opened) = if completed {
                    (s.take(BOB, d.close(), MARK, 6), 70 - against)
                } else {
                    (s.ok(ALICE, &cancel(id)), 64 - against)
                };
                assert_eq!(c.resolutions(), vec![(id, opened, ARMED)]);
                s.assert_legs(ALICE, e, id, opened);
            }
        }
    }
}

/// BOB's own entries, IOC, against 70 single-lot entries of 70 accounts: the first call completes
/// 64 of them, in the order they rest, and expires with 6 to go; the other six are untouched, open
/// and without legs. The second call completes those. Every one gets a pair for 1, in the call that
/// completed it, and BOB's two get theirs after them, for 64 and for 6.
#[test]
fn a_taker_completes_more_than_64_entries_over_two_calls() {
    for d in DIRS {
        let mut s = Sim::new();
        let makers: Vec<(Address, Id)> = (0..70)
            .map(|k| {
                let u = extra(k);
                s.enroll(u);
                (u, s.rest_entry(u, entry(d, 1)))
            })
            .collect();
        let t = entry(Dir(d.close()), 70);
        s.refused(BOB, &t.call(), TOUCH_CAP_REJECT);

        let (first, second) = makers.split_at(TOUCHES);
        for (now, later, qty) in [(first, second, 70), (second, &[][..], 6)] {
            let e = Entry { qty, ..t.tif(IOC) };
            let (id, c) = s.enter(BOB, e);
            let filled = now.len() as u64;
            assert_eq!(c.filled(id), filled);
            let mut want: Vec<(Id, u64, u8)> = now.iter().map(|m| (m.1, 1, ARMED)).collect();
            want.push((id, filled, ARMED));
            assert_eq!(c.resolutions(), want);
            s.assert_legs(BOB, e, id, filled);
            for &(u, id) in now {
                s.assert_legs(u, entry(d, 1), id, 1);
                assert_eq!((s.amount(u), s.load(u)), (d.sign(), (0, 2, 0)));
            }
            for &(u, _) in later {
                assert_eq!((s.amount(u), s.load(u)), (0, (1, 0, 2)));
            }
        }
        assert_eq!(s.amount(BOB), -70 * d.sign());
        assert!(s.open.is_empty());
    }
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// §5 The budget of the positions' end inside a liquidation close
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// The legs of `makers` that a match ended, in its order.
fn dead(makers: &[(Address, Id)]) -> Vec<(Id, u8)> {
    makers
        .iter()
        .flat_map(|m| [leg_ids(m.1).0, leg_ids(m.1).1])
        .map(|id| (id, R_POSITION_CLOSED))
        .collect()
}

/// A liquidation closes against 128 makers whose positions all end, each with one pair: 128
/// conditional ids are the pairs of the first 64, in the order the walk met them. DAVE, the taker,
/// is charged first and holds 32 conditionals when the liquidation starts, but its cancel-all has
/// taken them (reason 3) before the close, so he is charged nothing.
///
/// The other 64 accounts are flat with two dead legs each. One of them opens and closes again: the
/// match that ends that position takes the old pair with the new. For the rest the trigger comes:
/// each fires once, closes nothing, and is spent with 11.
#[test]
fn a_liquidation_close_ends_the_pairs_of_the_first_64_of_its_128_makers() {
    for d in DIRS {
        let short = Dir(d.close());
        let mut s = Sim::new();
        s.crossed(DAVE);
        s.leverage(DAVE, 3);
        let makers = crowd(&mut s, d, &[2; LIQUIDATION_MAKERS]);
        s.rest(BOB, d.close(), MARK, 1);
        let (own, _) = s.enter(DAVE, entry(d, 1));
        let mut his = vec![leg_ids(own).0, leg_ids(own).1];
        his.extend((0..30).map(|_| s.stop(DAVE, d.close(), d.p(-900), 1)));
        // 129 at the mark on $500: $2,150 of maintenance. The bankruptcy price is $3.87 away, the
        // makers' quotes $0.10. The 128 leave one, which $487.20 carries.
        s.set_wallet(DAVE, 500 * USD);
        let c = s.ok(CAROL, &liquidate(DAVE, M));
        assert_eq!((s.amount(DAVE), s.liq_flags(DAVE)), (d.sign(), 0));

        let (served, missed) = makers.split_at(DEAD_SCANS / 2);
        let mut want: Vec<(Id, u8)> = his.into_iter().map(|id| (id, R_LIQUIDATION)).collect();
        want.extend(dead(served));
        assert_eq!(c.algo_cancels(), want);
        for &(u, _) in &makers {
            assert_eq!(s.amount(u), 0);
        }
        assert!(served.iter().all(|m| s.algos(m.0).is_empty()));
        assert!(missed.iter().all(|m| s.algos(m.0) == [leg_ids(m.1).0, leg_ids(m.1).1]));

        // The next position of the first of them.
        let (u, old) = missed[0];
        let new = s.rest_entry(u, entry(short, 3));
        s.take(BOB, d.open(), MARK, 3);
        let c = s.trade(short, u, d.open(), 3);
        assert_eq!(c.algo_cancels(), dead(&[(u, old), (u, new)]));

        // The triggers of the others: the take-profits 5 % one way, the stop-losses 5 % the other.
        for (mark, pick) in [(short.p(500), 0), (short.p(-500), 1)] {
            let c = s.tick(mark);
            let legs: Vec<Id> =
                missed[1..].iter().map(|m| [leg_ids(m.1).0, leg_ids(m.1).1][pick]).collect();
            assert_eq!(c.triggered(), legs);
            let spent: Vec<(Id, u8)> = legs.iter().map(|&id| (id, R_POSITION_CLOSED)).collect();
            assert_eq!(c.algo_cancels(), spent);
            assert!(!c.evs.iter().any(|e| matches!(e, Ev::Trade { .. })), "nothing is closed");
        }
        assert!(makers.iter().all(|m| s.load(m.0) == (0, 0, 0)));
    }
}

/// The pass stops at the first list that does not fit, in a liquidation close as in any match. 32 +
/// 32 + 32 + 30 leave 2: the fifth account's 3 do not fit, and the sixth's 2 are not reached
/// although they would. (Were DAVE's 10 charged, 22 would be left after three and the fourth not
/// served.)
#[test]
fn a_liquidation_close_stops_at_the_first_list_that_does_not_fit() {
    for d in DIRS {
        let mut s = Sim::new();
        s.crossed(DAVE);
        s.leverage(DAVE, 3);
        let lists = [32, 32, 32, 30, 3, 2];
        let makers = crowd(&mut s, d, &lists);
        for _ in 0..10 {
            s.stop(DAVE, d.close(), d.p(-900), 1);
        }
        // 6 on $20: $100 of maintenance, bankrupt $3.33 away.
        s.set_wallet(DAVE, 20 * USD);
        let c = s.ok(CAROL, &liquidate(DAVE, M));
        assert_eq!(s.amount(DAVE), 0);
        assert_eq!(c.algo_cancels()[10..], dead(&makers[..4])[..]);
        for (k, &(u, id)) in makers.iter().enumerate() {
            assert_eq!(s.amount(u), 0);
            let gone = if k < 4 { 2 } else { 0 };
            assert_eq!(s.algos(u).len(), lists[k] - gone, "maker {k}: its plain stops stay");
            assert_eq!(s.algo(leg_ids(id).0).is_some(), k >= 4, "maker {k}");
        }
    }
}

/// The same inside a push: ALICE's isolated 130 are liquidated against 130 makers. The close stops
/// at 128 distinct ones and leaves the rest to the drain, which is a match of its own with a budget
/// of its own: the pairs of makers 0 to 63 end in the push, those of 128 and 129 in the drain, and
/// the 64 in between are dead. Her own resting entry goes with the liquidation's cancel-all.
#[test]
fn a_liquidation_over_two_passes_has_a_fresh_budget_in_each() {
    for d in DIRS {
        let short = Dir(d.close());
        let mut s = Sim::new();
        s.ok(ADMIN, &update_market(1_000_000, MAX_PRICE, 5_000));
        s.leverage(ALICE, 3);
        let makers: Vec<(Address, Id)> = (0..130)
            .map(|k| {
                let u = extra(k);
                s.enroll(u);
                (u, s.part_filled(u, triggers(short, entry(short, 1), WIDE), ALICE, 1))
            })
            .collect();
        for &(u, _) in &makers {
            s.rest(u, d.open(), d.p(-2_210), 1);
        }
        let mine = s.rest_entry(ALICE, triggers(d, entry(d, 3), WIDE).at(d.p(-2_300)));
        let c = s.tick(d.p(-2_200));
        assert_eq!((s.amount(ALICE), s.deferred(M)), (2 * d.sign(), true));
        assert_eq!(c.resolutions(), vec![(mine, 0, CLEARED)]);
        assert_eq!(c.algo_cancels(), dead(&makers[..64]));

        let (more, c) = s.drain();
        assert!(!more);
        assert_eq!(s.amount(ALICE), 0);
        assert_eq!(c.algo_cancels(), dead(&makers[128..]));
        for (k, &(u, _)) in makers.iter().enumerate() {
            let left = if (64..128).contains(&k) { 2 } else { 0 };
            assert_eq!((s.amount(u), s.algos(u).len()), (0, left), "maker {k}");
        }
        s.assert_traceless(ALICE);
    }
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// §6 The drain of a halted market
// ═════════════════════════════════════════════════════════════════════════════════════════════

impl Sim {
    /// `cancelMarketOrders` by the admin: `(book orders, conditionals, done)` and the call.
    fn cancel_market(&mut self) -> ((u32, u32, bool), Call) {
        let c = self.ok(ADMIN, &cancelMarketOrdersCall { marketId: self.m }.abi_encode());
        let r = cancelMarketOrdersCall::abi_decode_returns(&c.ret).unwrap();
        ((r.cancelledOrders, r.cancelledAlgoOrders, r.done), c)
    }
}

/// 191 asks, 193 bids and 194 conditionals on a halted market, 256 removals per call: the first
/// call ends among the bids, the second among the conditionals, the third is the last.
///
/// Part-filled entries stand on both sides of the first call's end. DAVE's ask, the furthest from
/// the mark, is removed by it: reason 13, `Cleared`, no legs for the 3 it had filled. ALICE's bids,
/// the nearest, are not reached. She cancels one that filled 4 and one that filled nothing before
/// the second call: the first gets its pair although the market is halted. The second call removes
/// her other part-filled bid (`Cleared`), then takes her live legs with the conditionals, the new
/// pair included. Nothing is left, and nothing fires after the market resumes.
#[test]
fn draining_a_halted_market_ends_although_an_owner_arms_legs_in_between() {
    let (b, o) = (Dir(BUY), Dir(SELL));
    let mut s = Sim::new();
    let far = s.part_filled(DAVE, entry(o, 5).at(10_900).sl(11_400), BOB, 3);
    for _ in 0..190 {
        s.rest(BOB, SELL, 10_800, 1);
    }
    let held = s.part_filled(ALICE, entry(b, 5), CAROL, 5);
    let (e2, e1) = (entry(b, 10).at(9_890), entry(b, 10).at(9_900));
    let p2 = s.part_filled(ALICE, e2, CAROL, 4);
    let p1 = s.part_filled(ALICE, e1, CAROL, 4);
    let untouched = s.rest_entry(ALICE, entry(b, 2).at(9_880));
    for _ in 0..190 {
        s.rest(CAROL, BUY, 9_100, 1);
    }
    // 192 plain stops of six accounts, half of them above the mark, half below.
    for k in 0..6 {
        let u = extra(k);
        s.enroll(u);
        let (side, trigger) = if k < 3 { (BUY, 10_900) } else { (SELL, 9_000) };
        for _ in 0..32 {
            s.stop(u, side, trigger, 1);
        }
    }
    assert_eq!((s.load(ALICE), s.load(DAVE)), ((3, 2, 6), (1, 0, 2)));
    s.ok(ADMIN, &status_call(2));

    // 191 asks, then 65 of CAROL's bids.
    let (r, c) = s.cancel_market();
    assert_eq!(r, (256, 0, false));
    assert_eq!(rows(&c, DAVE), at(M, cleared(DAVE, far, R_MARKET)));
    assert!(rows(&c, ALICE).is_empty(), "not reached yet");
    assert_eq!((s.load(DAVE), s.amount(DAVE)), ((0, 0, 0), -3));

    s.refused(DAVE, &cancel(far), "cancelOrder: order not found");
    s.refused(ALICE, &entry(b, 1).call(), "placeOrder: market halted");
    let c = s.ok(ALICE, &cancel(p1));
    let mut want = vec![Ev::Cancelled { user: ALICE, id: p1, reason: R_USER }];
    want.extend(resolved(ALICE, e1, p1, 4, ARMED));
    assert_eq!(c.evs, want);
    let c = s.ok(ALICE, &cancel(untouched));
    assert_eq!(c.resolutions(), vec![(untouched, 0, NOT_FILLED)]);
    assert_eq!(s.load(ALICE), (1, 4, 2));

    // The other 125 bids of CAROL's and ALICE's last; then 130 of the 196 conditionals: the 98
    // above the mark from the lowest trigger up, and 32 of those below from the highest down.
    let (r, c) = s.cancel_market();
    assert_eq!(r, (126, 130, false));
    let ((held_tp, held_sl), (tp_id, sl_id)) = (leg_ids(held), leg_ids(p1));
    let mut want = cleared(ALICE, p2, R_MARKET);
    want.extend(
        [held_tp, tp_id, held_sl, sl_id]
            .map(|id| Ev::AlgoCancelled { user: ALICE, id, reason: R_MARKET }),
    );
    assert_eq!(rows(&c, ALICE), at(M, want));
    assert_eq!((s.load(ALICE), s.amount(ALICE)), ((0, 0, 0), 13));

    let (r, c) = s.cancel_market();
    assert_eq!((r, c.resolutions().len()), ((0, 66, true), 0));
    let (r, c) = s.cancel_market();
    assert_eq!((r, c.evs.len()), ((0, 0, true), 0));
    for u in s.users.clone() {
        s.assert_traceless(u);
    }

    s.ok(ADMIN, &status_call(0));
    for mark in [10_600, 9_400, MARK] {
        let c = s.tick(mark);
        assert!(c.triggered().is_empty() && rows(&c, ALICE).is_empty());
    }
    assert_eq!(s.amount(ALICE), 13);
    let again = s.part_filled(ALICE, entry(b, 2), BOB, 2);
    s.assert_legs(ALICE, entry(b, 2), again, 2);
}

/// Every order of the market is an entry with TP/SL at one price, 320 of them (20 accounts at the
/// cap of 16), and the first is part-filled. The first call ends inside the level. The owner of an
/// entry behind that point cancels it; the second call finishes the level without it. Each entry is
/// resolved exactly once.
#[test]
fn the_drain_cuts_a_level_of_entries_in_two() {
    for d in DIRS {
        let mut s = Sim::new();
        let e = entry(d, 10);
        let mut all = Vec::new();
        for k in 0..20 {
            let u = extra(k);
            s.enroll(u);
            for _ in 0..16 {
                all.push((u, s.rest_entry(u, e)));
            }
        }
        s.take(BOB, d.close(), MARK, 4);
        s.ok(ADMIN, &status_call(2));

        let gone = |ids: &[(Address, Id)]| -> Vec<(Id, u64, u8)> {
            ids.iter().map(|x| (x.1, 0, CLEARED)).collect()
        };
        let (r, c) = s.cancel_market();
        assert_eq!((r, c.resolutions()), ((256, 0, false), gone(&all[..MARKET_CANCELS])));
        assert_eq!(s.amount(all[0].0), 4 * d.sign(), "the part-filled one: 4 held, no legs");
        assert_eq!(s.open.len(), 64);

        let (u, id) = all.remove(300);
        let c = s.ok(u, &cancel(id));
        assert_eq!(c.resolutions(), vec![(id, 0, NOT_FILLED)]);

        let (r, c) = s.cancel_market();
        assert_eq!((r, c.resolutions()), ((63, 0, true), gone(&all[MARKET_CANCELS..])));
        for u in s.users.clone() {
            s.assert_traceless(u);
        }
    }
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// §7 The signed cancels, and modifyOrders in STOP_ON_FAILURE
// ═════════════════════════════════════════════════════════════════════════════════════════════

const STOP_ON_FAILURE: u8 = 0;
/// ALICE's key slot ([`Sim::with_key`]).
const KEY: u8 = 1;

fn signed_cancel(id: Id, recv: u64) -> Vec<u8> {
    let signature = sign(
        &key(),
        b"perpdex_v1_cancel",
        &[
            ALICE.as_slice(),
            &id.0,
            &M.to_be_bytes(),
            &SIGNED_TS.to_be_bytes(),
            &recv.to_be_bytes(),
            &[KEY],
        ],
    );
    cancelOrderSignedCall {
        account: ALICE,
        orderId: id.into(),
        marketId: M,
        timestamp: SIGNED_TS,
        recvWindow: recv,
        keyId: KEY,
        signature,
    }
    .abi_encode()
}

fn signed_batch_cancel(ids: &[Id], recv: u64) -> Vec<u8> {
    let list: Vec<u8> = ids.iter().flat_map(|id| id.0).collect();
    let signature = sign(
        &key(),
        b"perpdex_v1_batch_cancel",
        &[
            ALICE.as_slice(),
            &[KEY],
            &SIGNED_TS.to_be_bytes(),
            &recv.to_be_bytes(),
            &(ids.len() as u32).to_be_bytes(),
            &list,
        ],
    );
    batchCancelOrdersSignedCall {
        account: ALICE,
        keyId: KEY,
        timestamp: SIGNED_TS,
        recvWindow: recv,
        orderIds: ids.iter().map(|&id| id.into()).collect(),
        signature,
    }
    .abi_encode()
}

fn signed_cancel_all(recv: u64) -> Vec<u8> {
    let signature = sign(
        &key(),
        b"perpdex_v1_mass_cancel",
        &[
            ALICE.as_slice(),
            &M.to_be_bytes(),
            &SIGNED_TS.to_be_bytes(),
            &recv.to_be_bytes(),
            &[KEY],
        ],
    );
    cancelAllOrdersSignedCall {
        account: ALICE,
        marketId: M,
        timestamp: SIGNED_TS,
        recvWindow: recv,
        keyId: KEY,
        signature,
    }
    .abi_encode()
}

/// A signed `modifyOrders`, and the ids its new orders will have:
/// `keccak256(signature ‖ uint32(k))`.
fn signed_modify(mode: u8, ids: &[Id], items: &[PlaceItem], recv: u64) -> (Vec<u8>, Vec<Id>) {
    let list: Vec<u8> = ids.iter().flat_map(|id| id.0).collect();
    let mut news = Vec::new();
    for i in items {
        news.extend_from_slice(&i.marketId.to_be_bytes());
        news.push(i.side);
        news.extend_from_slice(&i.price.to_be_bytes());
        news.extend_from_slice(&i.quantity.to_be_bytes());
        news.extend_from_slice(&[i.orderType, i.tif]);
        news.extend_from_slice(i.clientOrderId.as_slice());
        news.push(i.flags);
    }
    assert_eq!(news.len(), 44 * items.len());
    let signature = sign(
        &key(),
        b"perpdex_v1_modify",
        &[
            ALICE.as_slice(),
            &[KEY],
            &SIGNED_TS.to_be_bytes(),
            &recv.to_be_bytes(),
            &[mode],
            &(ids.len() as u32).to_be_bytes(),
            &list,
            &(items.len() as u32).to_be_bytes(),
            &news,
        ],
    );
    let new_ids = (0..items.len() as u32)
        .map(|k| Id(keccak256([&signature[..], &k.to_be_bytes()].concat()).0))
        .collect();
    let input = modifyOrdersSignedCall {
        account: ALICE,
        keyId: KEY,
        timestamp: SIGNED_TS,
        recvWindow: recv,
        mode,
        cancelOrderIds: ids.iter().map(|&id| id.into()).collect(),
        newOrders: items.to_vec(),
        signature,
    }
    .abi_encode();
    (input, new_ids)
}

fn records(blob: &[u8]) -> Vec<(u8, Id, u8)> {
    decode_statuses(blob)
        .into_iter()
        .map(|Status { tag, order_id, reason }| (tag, Id(order_id), reason))
        .collect()
}

/// ALICE with a key and, at the mark or just behind it: `armed`, 5, filled, its pair live; `part`,
/// 10 with 4 filled; `none`, 3, untouched.
struct Quoted {
    s: Sim,
    armed: Id,
    part: Id,
    none: Id,
    /// The entry behind `part`.
    e: Entry,
}

fn quoted(d: Dir) -> Quoted {
    let mut s = Sim::with_key();
    let armed = s.part_filled(ALICE, entry(d, 5), CAROL, 5);
    let e = entry(d, 10);
    let part = s.part_filled(ALICE, e, CAROL, 4);
    let none = s.rest_entry(ALICE, entry(d, 3).at(d.p(-20)));
    assert_eq!((s.amount(ALICE), s.load(ALICE)), (9 * d.sign(), (2, 2, 4)));
    Quoted { s, armed, part, none, e }
}

impl Quoted {
    /// The rows of `part` cancelled by its owner: `OrderCancelled` 0, the resolution, the legs.
    fn part_cancelled(&self) -> Vec<Ev> {
        let mut v = vec![Ev::Cancelled { user: ALICE, id: self.part, reason: R_USER }];
        v.extend(resolved(ALICE, self.e, self.part, 4, ARMED));
        v
    }
    fn none_cancelled(&self) -> Vec<Ev> {
        vec![
            Ev::Cancelled { user: ALICE, id: self.none, reason: R_USER },
            Ev::Resolved { user: ALICE, id: self.none, qty: 0, outcome: NOT_FILLED },
        ]
    }
    /// The same signed bytes again: refused, nothing written, the legs untouched.
    fn resent(&mut self, input: &[u8], selector: &str) {
        let text = format!("{selector}: duplicate signature (already submitted)");
        self.s.refused(DAVE, input, &text);
    }
}

/// Each signed cancel, relayed by DAVE, ends entries exactly as the direct one does. One by one and
/// in a batch the part-filled entry gets legs for its 4, the untouched one none; the id listed
/// twice is not found the second time. A modify cancels it first and its new order is a plain one,
/// with the id its signature gives. The cancel-all drops the TP/SL of both and the live pair with
/// them. The same bytes sent again do nothing.
#[test]
fn the_signed_cancels_end_part_filled_entries_like_the_direct_ones() {
    for d in DIRS {
        // cancelOrderSigned.
        let mut q = quoted(d);
        let input = signed_cancel(q.part, 60);
        let c = q.s.ok(DAVE, &input);
        assert_eq!(c.evs, q.part_cancelled());
        q.s.assert_legs(ALICE, q.e, q.part, 4);
        assert_eq!(q.s.load(ALICE), (1, 4, 2));
        q.resent(&input, "cancelOrderSigned");
        // A leg is not in the book: refused, the signature spent, the leg still there.
        let (tp_id, _) = leg_ids(q.part);
        let input = signed_cancel(tp_id, 60);
        q.s.refusal(DAVE, &input, E_UNTRIGGERED, true);
        q.resent(&input, "cancelOrderSigned");
        assert_eq!(q.s.algo_qty(tp_id), Some(4));

        // batchCancelOrdersSigned.
        let mut q = quoted(d);
        let input = signed_batch_cancel(&[q.part, q.none, q.part], 60);
        let c = q.s.ok(DAVE, &input);
        assert_eq!(c.evs, [q.part_cancelled(), q.none_cancelled()].concat());
        let r = batchCancelOrdersSignedCall::abi_decode_returns(&c.ret).unwrap();
        assert_eq!(records(&r), vec![(1, q.part, 0), (1, q.none, 0), (0, q.part, 1)]);
        q.s.assert_legs(ALICE, q.e, q.part, 4);
        assert_eq!(q.s.load(ALICE), (0, 4, 0));
        q.resent(&input, "batchCancelOrdersSigned");

        // modifyOrdersSigned.
        let mut q = quoted(d);
        let new = item(d.open(), d.p(-30), 6, GTC);
        let (input, ids) = signed_modify(STOP_ON_FAILURE, &[q.part], &[new], 60);
        let c = q.s.ok(DAVE, &input);
        let mut want = q.part_cancelled();
        let (side, price, qty) = (d.open(), d.p(-30), 6);
        let (user, id) = (ALICE, ids[0]);
        want.push(Ev::Placed { user, id, side, price, qty, kind: LIMIT, tif: GTC, flags: 0 });
        want.push(Ev::Rested { user, id, price, qty });
        assert_eq!(c.evs, want);
        let r = modifyOrdersSignedCall::abi_decode_returns(&c.ret).unwrap();
        assert_eq!(records(&r.cancelStatuses), vec![(1, q.part, 0)]);
        assert_eq!(records(&r.placeStatuses), vec![(1, id, 0)]);
        q.s.assert_legs(ALICE, q.e, q.part, 4);
        assert_eq!(q.s.load(ALICE), (2, 4, 2), "the replacement carries no TP/SL");
        q.resent(&input, "modifyOrdersSigned");

        // cancelAllOrdersSigned.
        let mut q = quoted(d);
        let input = signed_cancel_all(60);
        let c = q.s.ok(DAVE, &input);
        let mut want = cleared(ALICE, q.part, R_USER);
        want.extend(cleared(ALICE, q.none, R_USER));
        want.extend(pair_gone(ALICE, q.armed, R_USER));
        assert_eq!(c.evs, want);
        let r = cancelAllOrdersSignedCall::abi_decode_returns(&c.ret).unwrap();
        assert_eq!((r.cancelledOrders, r.cancelledAlgoOrders), (2, 2));
        assert_eq!(q.s.amount(ALICE), 9 * d.sign());
        q.s.assert_traceless(ALICE);
        q.resent(&input, "cancelAllOrdersSigned");
    }
}

const E_UNTRIGGERED: &str = "cancelOrder: order not cancellable (an untriggered conditional order \
                             — use cancelAlgoOrder)";

/// `modifyOrders` with `STOP_ON_FAILURE`, by its owner or signed: whatever is wrong with one target
/// or one new order, the part-filled entry before it is not cancelled. It keeps its TP/SL and gets
/// no leg (nothing is written but a signature's burn, nothing is logged), and later it completes
/// and arms for all 10.
#[test]
fn a_refused_stop_on_failure_modify_leaves_the_entry_open() {
    for d in DIRS {
        let mut q = quoted(d);
        let good = item(d.open(), d.p(-30), 6, GTC);
        let odd = item(d.open(), d.p(-35), 6, GTC);
        let (tp_id, _) = leg_ids(q.armed);
        let cases: [(Vec<Id>, &PlaceItem, String); 5] = [
            (vec![q.part, q.part], &good, "cancel item 1: duplicate order id".into()),
            (vec![q.part, q.armed], &good, "cancel item 1: cancelOrder: order not found".into()),
            (vec![q.part, tp_id], &good, format!("cancel item 1: {E_UNTRIGGERED}")),
            // The legs it would get are not orders yet either.
            (
                vec![q.part, leg_ids(q.part).1],
                &good,
                "cancel item 1: cancelOrder: order not found".into(),
            ),
            (
                vec![q.part],
                &odd,
                "order item 0: placeOrder: price not multiple of tick_size".into(),
            ),
        ];
        for (k, (ids, new, text)) in cases.into_iter().enumerate() {
            let direct = modify_in_mode(STOP_ON_FAILURE, &ids, vec![new.clone()]);
            q.s.refused(ALICE, &direct, &format!("modifyOrders: {text}"));
            let recv = 60 - k as u64;
            let (input, _) = signed_modify(STOP_ON_FAILURE, &ids, std::slice::from_ref(new), recv);
            q.s.refusal(DAVE, &input, &format!("modifyOrdersSigned: {text}"), true);
            q.resent(&input, "modifyOrdersSigned");
            assert_eq!(q.s.load(ALICE), (2, 2, 4));
        }
        let c = q.s.take(BOB, d.close(), MARK, 6);
        assert_eq!(c.resolutions(), vec![(q.part, 10, ARMED)]);
        q.s.assert_legs(ALICE, q.e, q.part, 10);
    }
}

/// `STOP_ON_FAILURE` that goes through. The entry ends first and gets its legs; then the new order:
/// * a PostOnly the book refuses (27) is only a record, and the cancel and the legs stand;
/// * an IOC that closes the position ends every leg the account holds there with 11 — the pair
///   created a moment before in the same call included — and leaves the untouched entry alone.
#[test]
fn a_stop_on_failure_modify_arms_the_entry_before_its_new_order_runs() {
    for d in DIRS {
        let mut q = quoted(d);
        q.s.rest(BOB, d.close(), d.p(10), 1);
        let post_only = item(d.open(), d.p(10), 6, PO);
        let c = q.s.ok(ALICE, &modify_in_mode(STOP_ON_FAILURE, &[q.part], vec![post_only]));
        assert_eq!(c.evs, q.part_cancelled());
        let r = modifyOrdersCall::abi_decode_returns(&c.ret).unwrap();
        assert_eq!(records(&r.cancelStatuses), vec![(1, q.part, 0)]);
        assert_eq!(records(&r.placeStatuses), vec![(0, NO_ID, 27)]);
        q.s.assert_legs(ALICE, q.e, q.part, 4);

        let mut q = quoted(d);
        q.s.rest(BOB, d.open(), d.p(-10), 9);
        let close = item(d.close(), d.p(-10), 9, IOC);
        let c = q.s.ok(ALICE, &modify_in_mode(STOP_ON_FAILURE, &[q.part], vec![close]));
        assert_eq!(c.evs[..4], q.part_cancelled()[..]);
        assert_eq!(c.resolutions(), vec![(q.part, 4, ARMED)]);
        assert_eq!(c.algo_cancels(), dead(&[(ALICE, q.armed), (ALICE, q.part)]));
        assert_eq!((q.s.amount(ALICE), q.s.load(ALICE)), (0, (1, 0, 2)));
        assert!(!q.s.book_gone(q.none));
    }
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// §8 A sub-account, in two markets
// ═════════════════════════════════════════════════════════════════════════════════════════════

impl Sim {
    /// A new sub-account of ALICE's with `dollars` from her perp wallet.
    fn sub_account(&mut self, dollars: i64) -> Address {
        let c = self.raw(ALICE, &createSubAccountCall { name: "s0".into() }.abi_encode());
        assert!(!c.reverted);
        let sub = createSubAccountCall::abi_decode_returns(&c.bytes).unwrap();
        JournalTr::load_account(self.ctx.journal_mut(), sub).unwrap();
        self.users.push(sub);
        self.set_wallet(sub, dollars * USD);
        sub
    }

    /// ALICE calls `data` as `sub`.
    fn via(&mut self, sub: Address, data: Vec<u8>) -> Call {
        self.ok(ALICE, &asSubAccountCall { subAccount: sub, data: data.into() }.abi_encode())
    }

    /// [`Self::part_filled`] for `sub`, in the current market.
    fn sub_part_filled(&mut self, sub: Address, e: Entry, filled: u64) -> Id {
        let c = self.via(sub, e.call_in(self.m));
        let Some(&Ev::Placed { id, .. }) = c.evs.first() else { panic!("{:?}", c.evs) };
        let mut want = announced(sub, e, id);
        want.push(Ev::Rested { user: sub, id, price: e.price, qty: e.qty });
        assert_eq!(c.evs, want);
        if filled > 0 {
            let c = self.take(BOB, 1 - e.side, e.price, filled);
            assert_eq!(c.filled(c.id()), filled, "fixture");
        }
        id
    }
}

/// `sub`'s entries in one market: `held` 5, filled, its pair live; `part` 10 with 4 filled; `none`
/// 2, untouched.
#[derive(Clone, Copy)]
struct Three {
    held: Id,
    part: Id,
    none: Id,
    of: Entry,
}

/// Sub-account `sub` with [`Three`] on side `d` in market 1 and on the other side in market 2, one
/// tick in front of ALICE's own part-filled entry (10, 4 filled) in each of `hers`.
fn in_two_markets(d: Dir, hers: &[u64], k: i64) -> (Sim, Address, [Three; 2], Vec<(u64, Id)>) {
    let mut s = Sim::with_markets(2);
    let sub = s.sub_account(1_000_000);
    let own = hers
        .iter()
        .map(|&m| {
            let x = if m == 1 { d } else { Dir(d.close()) };
            (m, s.on(m).part_filled(ALICE, triggers(x, entry(x, 10), WIDE), BOB, 4))
        })
        .collect();
    let mut three = |m: u64| {
        let x = if m == 1 { d } else { Dir(d.close()) };
        s.on(m);
        let e = |q| triggers(x, entry(x, q), k).at(x.p(10));
        let held = s.sub_part_filled(sub, e(5), 5);
        let part = s.sub_part_filled(sub, e(10), 4);
        let none = s.sub_part_filled(sub, e(2).at(x.p(-20)), 0);
        Three { held, part, none, of: e(10) }
    };
    let both = [three(1), three(2)];
    assert_eq!(s.loads(sub), [(2, 2, 4), (2, 2, 4)], "fixture");
    (s, sub, both, own)
}

/// `cancelAllOrders` through `asSubAccount` clears the sub-account's entries and legs in the one
/// market it names; the other market's stay, and so do its master's in the same market. The entry
/// left in market 2 still completes and arms.
#[test]
fn a_sub_accounts_cancel_all_clears_one_market_only() {
    for d in DIRS {
        let (mut s, sub, [one, two], own) = in_two_markets(d, &[1, 2], 500);
        let c = s.via(sub, cancel_all());
        let mut want = cleared(sub, one.part, R_USER);
        want.extend(cleared(sub, one.none, R_USER));
        want.extend(pair_gone(sub, one.held, R_USER));
        assert_eq!(c.evs, want);
        assert_eq!(c.markets, vec![1; 6]);
        assert_eq!(s.loads(sub), [(0, 0, 0), (2, 2, 4)]);
        assert_eq!(s.loads(ALICE), [(1, 0, 2), (1, 0, 2)]);
        assert_eq!(s.amounts(sub), [9 * d.sign(), -9 * d.sign()]);

        let c = s.on(2).take(BOB, d.open(), two.of.price, 6);
        assert_eq!(c.resolutions(), vec![(two.part, 10, ARMED)]);
        s.assert_legs(sub, two.of, two.part, 10);
        // Then the other market's, by the same selector.
        let c = s.via(sub, cancelAllOrdersCall { marketId: 2 }.abi_encode());
        assert_eq!(c.resolutions(), vec![(two.none, 0, CLEARED)]);
        assert_eq!(c.algo_cancels().len(), 4);
        s.assert_traceless(sub);
        // The master's entries are its own.
        for (m, id) in own {
            let c = s.on(m).ok(ALICE, &cancel(id));
            assert_eq!(c.resolutions(), vec![(id, 4, ARMED)]);
        }
    }
}

/// `batchCancelOrders` through `asSubAccount` over entries in both markets: each arms in its own
/// market, for its own position.
#[test]
fn a_sub_accounts_batch_cancel_arms_in_each_market() {
    for d in DIRS {
        let (mut s, sub, [one, two], _) = in_two_markets(d, &[1], 500);
        let ids = [one.part, two.part, two.none];
        let batch = batchCancelOrdersCall { orderIds: ids.map(|id| id.into()).to_vec() };
        let c = s.via(sub, batch.abi_encode());
        let off = |id| Ev::Cancelled { user: sub, id, reason: R_USER };
        let mut want = at(1, vec![off(one.part)]);
        want.extend(at(1, resolved(sub, one.of, one.part, 4, ARMED)));
        want.extend(at(2, vec![off(two.part)]));
        want.extend(at(2, resolved(sub, two.of, two.part, 4, ARMED)));
        want.extend(at(2, vec![off(two.none)]));
        want.extend(at(2, resolved(sub, two.of, two.none, 0, NOT_FILLED)));
        assert_eq!(rows(&c, sub), want);
        s.on(1).assert_legs(sub, one.of, one.part, 4);
        s.on(2).assert_legs(sub, two.of, two.part, 4);
        assert_eq!(s.loads(sub), [(1, 4, 2), (0, 4, 0)]);
        assert_eq!(s.loads(ALICE), [(1, 0, 2), (0, 0, 0)]);

        // The sub closes market 1: both pairs there end, market 2's do not.
        let quote = d.p(20);
        s.on(1).rest(CAROL, d.open(), quote, 9);
        let c = s.via(sub, plain(d.close(), quote, 9, LIMIT, IOC, RO));
        assert_eq!(c.algo_cancels(), dead(&[(sub, one.held), (sub, one.part)]));
        assert_eq!(s.loads(sub), [(1, 0, 2), (0, 4, 0)]);
    }
}

/// A CROSSED sub-account's liquidation is one cancel-all over both its markets, in one call:
/// entries `Cleared`, legs gone with 3, nothing armed. Its close of market 1 is then enough —
/// market 2's position stays, without any TP/SL — and its master, with an entry of her own in that
/// market, is not touched.
///
/// 9 contracts each way at $100: $300 of maintenance on $400. Market 1 moves 22 % against it: $202
/// left, against $117 (a short: $183) + $150. Closed at the mark, $202 carries market 2's $150.
#[test]
fn a_sub_accounts_liquidation_clears_both_markets_in_one_call() {
    for d in DIRS {
        let mut s = Sim::with_markets(2);
        let sub = s.sub_account(1_000_000);
        for m in 1..=2 {
            s.via(sub, setMarginTypeCall { marketId: m, marginType: 0 }.abi_encode());
        }
        let x = Dir(d.close());
        let hers = s.on(2).part_filled(ALICE, triggers(x, entry(x, 10), WIDE), BOB, 4);
        let mut three = |m: u64| {
            let x = if m == 1 { d } else { x };
            s.on(m);
            let e = |q| triggers(x, entry(x, q), WIDE);
            // In market 2 ALICE's 6 at the mark come first; this one stands a tick in front.
            let front = if m == 1 { MARK } else { x.p(10) };
            let held = s.sub_part_filled(sub, e(5).at(front), 5);
            let part = s.sub_part_filled(sub, e(10).at(front), 4);
            let none = s.sub_part_filled(sub, e(2).at(x.p(-3_000)), 0);
            [part, none, held]
        };
        let ids = [three(1), three(2)];
        s.set_wallet(sub, 400 * USD);
        let mark = d.p(-2_200);
        s.on(1).rest(CAROL, d.open(), mark, 9);
        let c = s.tick(mark);

        let mut want = Vec::new();
        for (k, [part, none, held]) in ids.into_iter().enumerate() {
            want.extend(at(k as u64 + 1, cleared(sub, part, R_LIQUIDATION)));
            want.extend(at(k as u64 + 1, cleared(sub, none, R_LIQUIDATION)));
            want.extend(at(k as u64 + 1, pair_gone(sub, held, R_LIQUIDATION)));
        }
        assert_eq!(rows(&c, sub)[..want.len()], want[..]);
        assert_eq!(liquidations(&c, sub), vec![(1, 9 * d.sign())]);
        assert_eq!((started(&c), ended(&c), s.liq_flags(sub)), (1, 1, 0));
        assert_eq!(s.amounts(sub), [0, -9 * d.sign()]);
        s.assert_traceless(sub);
        assert!(rows(&c, ALICE).is_empty());
        assert_eq!(s.loads(ALICE)[1], (1, 0, 2));
        let c = s.on(2).ok(ALICE, &cancel(hers));
        assert_eq!(c.resolutions(), vec![(hers, 4, ARMED)]);
    }
}
