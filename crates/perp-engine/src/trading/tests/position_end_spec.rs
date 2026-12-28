//! **The position ends (v47), written from the specification**
//! (`docs/perpdex-v47-attached-tpsl-spec.md`, v0.5, section 7, and the ABI texts of
//! `placeAlgoOrder`, `AlgoOrderCancelled`, `drainDeferredWork`, `SweepBacklog`). The model and the
//! expected values were fixed before the writer read the function that cancels the orders; reading
//! it, and a mutation pass, then added scenarios and changed no expectation. Every call goes
//! through the full shell.
//!
//! A child of [`super`] (`attached_tpsl_spec.rs`), whose private helpers it uses.
//!
//! The rule: a match that takes a position to zero or to the other side cancels every conditional
//! of that account in the market which is BOUND to the position (`closePosition`, a trailing stop
//! in any state, a TP/SL leg) with reason 11; at most 128 conditional ids are looked at per match,
//! the taker's account first, and the pass stops at the first account whose list does not fit. A
//! fixed-quantity conditional stays. What a match missed is dead: it closes nothing, whatever is
//! open later, and it goes at its trigger, at its activation price, or with the next position of
//! its owner that a match ends.
//!
//! # What every successful call is held to
//!
//! [`W`] follows the event stream alone and predicts from it which conditionals live, in which
//! state (fixed trigger, waiting, activated with which best mark, re-armed) and in which life of
//! the position ([`W::follow`]). After each call
//!
//! * the `AlgoOrderCancelled(11)` rows of each match are exactly the ones the rule predicts,
//!   account by account, after the reduce-only evictions and before the taker's own rows and any
//!   `OrderTpslResolved`;
//! * the stored state is the predicted one ([`W::check`]): owner lists, records, generations, the
//!   fixed index (prices, levels, raw blobs), the trailing structure walked link by link, the
//!   per-user market index, the caps; an id that ended is in none of them;
//! * a live bound conditional belongs to the current generation unless the budget left it behind;
//! * after a push or a drain that reports no deferred work nothing that is due is left, and a
//!   reported deferral names work that exists (or that a re-arm had just made);
//! * no value is created or lost.

use perp_core::keys::{
    trail_bucket_key, trail_dir_key, trail_link_key, trail_meta_key, trail_pending_level_key,
    trail_pending_prices_key,
};

use super::*;
use crate::interface::IPerpDex::{AlgoOrderActivated, SweepBacklog};

/// `flags` bit 1.
const CP: u8 = 0b10;
/// `AlgoOrderType`: the limit pair.
const STOP: u8 = 0;
const TAKE_PROFIT: u8 = 2;
/// The reduce-only evictions.
const EVICTIONS: [u8; 3] = [5, 6, 7];
/// `placeAlgoOrder`: 30 placing fires, 64 that place nothing, 64 activations per sweep; 64 touched
/// makers per fire.
const PLACING: usize = 30;
const NOOP: usize = 64;
const ACTIVATIONS: usize = 64;
const TOUCHES: usize = 64;

/// The other side of every trade that sets a scene. It never holds a conditional.
fn house() -> Address {
    extra(0x4005e)
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// The model
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// Where a live conditional waits.
#[derive(Clone, Copy, Debug, PartialEq)]
enum St {
    /// In the fixed index: fires at `mark >= price` (`up`) or `mark <= price`. A re-armed trailing
    /// stop is one.
    Fixed { up: bool, price: u64 },
    /// A trailing stop waiting for its activation price.
    Waiting { price: u64 },
    /// A trailing stop following the best mark.
    Active { peak: u64 },
}

#[derive(Clone, Debug, PartialEq)]
struct Cond {
    user: Address,
    side: u8,
    kind: u8,
    tif: u8,
    qty: u64,
    /// `closePosition`.
    cp: bool,
    /// The callback rate of a trailing stop, 0 for every other kind.
    cb: u16,
    leg: bool,
    /// The life of the owner's position it was placed in.
    life: u64,
    st: St,
}

impl Cond {
    fn bound(&self) -> bool {
        self.cp || self.cb != 0 || self.leg
    }
    /// Would it fire (or activate) at `mark`?
    fn due(&self, mark: u64) -> bool {
        match self.st {
            St::Fixed { up: true, price } => mark >= price,
            St::Fixed { up: false, price } => mark <= price,
            // A SELL activates on the way up, a BUY on the way down.
            St::Waiting { price } => {
                if self.side == SELL {
                    mark >= price
                } else {
                    mark <= price
                }
            }
            St::Active { peak } => {
                let (m, p, b) = (u128::from(mark) * 10_000, u128::from(peak), u128::from(self.cb));
                if self.side == SELL {
                    m <= p * (10_000 - b)
                } else {
                    m >= p * (10_000 + b)
                }
            }
        }
    }
    /// The stop a trailing order reports: its threshold on the tick grid, away from the mark.
    fn stop(&self) -> u64 {
        let St::Active { peak } = self.st else { panic!("not activated: {self:?}") };
        let (p, b, t) = (u128::from(peak), u128::from(self.cb), u128::from(TICK));
        let x = if self.side == SELL {
            p * (10_000 - b) / 10_000 / t * t
        } else {
            (p * (10_000 + b)).div_ceil(10_000).div_ceil(t) * t
        };
        x as u64
    }
}

/// `SweepBacklog`, the part this file judges.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Backlog {
    more: bool,
    legs: u8,
    placing: usize,
    noop: usize,
}

/// The conditional that fired last, until its child's match is over.
#[derive(Clone, Debug)]
struct Fired {
    id: Id,
    c: Cond,
    at: u64,
}

struct W {
    s: Sim,
    conds: BTreeMap<Id, Cond>,
    amount: BTreeMap<Address, i64>,
    life: BTreeMap<Address, u64>,
    /// Bound conditionals a match's budget left behind.
    missed: BTreeSet<Id>,
    /// The ids the legs of every entry will have.
    legs: BTreeSet<Id>,
    /// Every fixed trigger price, activation price and callback rate ever used.
    prices: BTreeSet<u64>,
    activations: BTreeSet<(u8, u64)>,
    callbacks: BTreeSet<(u8, u16)>,
    fired: Option<Fired>,
    max_qty: u64,
    /// Of the last call: `(id, mark, stop)` of every `AlgoOrderActivated`, and its `SweepBacklog`.
    activated: Vec<(Id, u64, u64)>,
    backlog: Option<Backlog>,
    /// Legs armed in the last call.
    armed_now: BTreeSet<Id>,
    /// The last call re-armed a conditional.
    rearmed_now: bool,
    seen: BTreeMap<String, u32>,
    log: Vec<Ev>,
    calls: u64,
}

fn ended(old: i64, new: i64) -> bool {
    old != 0 && (new == 0 || (old > 0) != (new > 0))
}

fn be(b: &[u8]) -> u64 {
    u64::from_be_bytes(b[..8].try_into().unwrap())
}

fn id_at(b: &[u8]) -> Id {
    Id(b[..32].try_into().unwrap())
}

impl W {
    fn new() -> W {
        let mut s = Sim::new();
        s.enroll(house());
        W {
            s,
            conds: BTreeMap::new(),
            amount: BTreeMap::new(),
            life: BTreeMap::new(),
            missed: BTreeSet::new(),
            legs: BTreeSet::new(),
            prices: BTreeSet::new(),
            activations: BTreeSet::new(),
            callbacks: BTreeSet::new(),
            fired: None,
            max_qty: 1_000_000,
            activated: Vec::new(),
            backlog: None,
            armed_now: BTreeSet::new(),
            rearmed_now: false,
            seen: BTreeMap::new(),
            log: Vec::new(),
            calls: 0,
        }
    }

    fn note(&mut self, what: impl Into<String>) {
        *self.seen.entry(what.into()).or_default() += 1;
    }

    fn amt(&self, u: Address) -> i64 {
        self.amount.get(&u).copied().unwrap_or(0)
    }

    fn life_of(&self, u: Address) -> u64 {
        self.life.get(&u).copied().unwrap_or(0)
    }

    fn dead(&self, c: &Cond) -> bool {
        c.bound() && c.life != self.life_of(c.user)
    }

    fn save(&mut self, u: Address, amount: i64) {
        let old = self.amount.insert(u, amount).unwrap_or(0);
        if ended(old, amount) {
            *self.life.entry(u).or_default() += 1;
        }
    }

    // ── Calls ────────────────────────────────────────────────────────────────────────────────

    fn ok(&mut self, caller: Address, input: &[u8]) -> Call {
        self.attempt(caller, input).unwrap_or_else(|text| panic!("unexpected revert: {text}"))
    }

    /// `Err` with the refusal, which must have written nothing.
    fn attempt(&mut self, caller: Address, input: &[u8]) -> Result<Call, String> {
        let (before, writes) = (self.s.value(), self.s.ctx.perp_write_count());
        let out = self.s.raw(caller, input);
        if out.reverted {
            assert_eq!(self.s.ctx.perp_write_count(), writes, "a refusal wrote");
            return Err(revert_reason(&out));
        }
        assert_eq!(self.s.value(), before, "value not conserved");
        let logs = take_logs(&mut self.s.ctx);
        self.activated.clear();
        self.backlog = None;
        let mut evs = Vec::new();
        let mut markets = Vec::new();
        for (i, log) in logs.iter().enumerate() {
            let (m, e) = decode(log);
            assert!(m == 0 || m == M, "{e:?} of another market ({m})");
            let (t, d) = (log.data.topics(), &log.data.data);
            if t[0] == AlgoOrderActivated::SIGNATURE_HASH {
                let a = AlgoOrderActivated::decode_raw_log(t, d).unwrap();
                self.activated.push((Id(a.algoId.0), a.markPrice, a.stopPrice));
                // Its place in the stream: the model reads it from here.
                assert_eq!(i, evs.len());
            }
            if t[0] == SweepBacklog::SIGNATURE_HASH {
                let b = SweepBacklog::decode_raw_log(t, d).unwrap();
                assert!(self.backlog.is_none(), "two SweepBacklog rows in one call");
                self.backlog = Some(Backlog {
                    more: b.moreRemaining,
                    legs: b.deferredLegs,
                    placing: usize::from(b.placingFires),
                    noop: usize::from(b.noopFires),
                });
            }
            evs.push(e);
            markets.push(m);
        }
        self.s.check_stream(&evs, &markets);
        let sweep = [updateIndexPriceCall::SELECTOR, drainDeferredWorkCall::SELECTOR]
            .iter()
            .any(|x| input.starts_with(x));
        self.follow(&evs, sweep);
        self.check(&evs, sweep);
        self.log.extend_from_slice(&evs);
        Ok(Call { ret: out.bytes, gas: out.gas_used, evs, markets })
    }

    fn refused(&mut self, caller: Address, input: &[u8], text: &str) {
        self.s.refusal(caller, input, text, false);
    }

    fn rest(&mut self, u: Address, side: u8, price: u64, qty: u64) -> Id {
        let c = self.ok(u, &plain(side, price, qty, LIMIT, GTC, 0));
        assert!(
            matches!(c.evs[..], [Ev::Placed { .. }, Ev::Rested { .. }]),
            "it did not simply rest: {:?}",
            c.evs
        );
        c.id()
    }

    fn take(&mut self, u: Address, side: u8, price: u64, qty: u64) -> Call {
        self.ok(u, &plain(side, price, qty, LIMIT, IOC, 0))
    }

    /// The oracle publishes `index` one interval after its last push; the mark is the index.
    fn tick(&mut self, index: u64) -> Call {
        storage::save_last_traded_price(&mut self.s.ctx, M, 0).unwrap();
        let ts = storage::load_index_price_state(&mut self.s.ctx, M).unwrap().timestamp + INTERVAL;
        if U256::from(ts) > self.s.ctx.block.timestamp {
            self.s.ctx.block.timestamp = U256::from(ts);
        }
        let push = updateIndexPriceCall { marketId: M, indexPrice: index, timestamp: ts };
        let c = self.ok(ADMIN, &push.abi_encode());
        assert_eq!(self.s.mark(), index, "fixture: mark != index");
        c
    }

    fn drain(&mut self) -> (bool, Call) {
        let c = self.ok(DAVE, &drainDeferredWorkCall { marketId: M }.abi_encode());
        (drainDeferredWorkCall::abi_decode_returns(&c.ret).unwrap(), c)
    }

    fn deferred(&mut self) -> bool {
        storage::load_market_ref(&mut self.s.ctx, M).unwrap().unwrap().deferred_work != 0
    }

    fn set_max_quantity(&mut self, q: u64) {
        self.ok(ADMIN, &update_market(q, MAX_PRICE, 5_000));
        self.max_qty = q;
    }

    /// `u` opens `qty` in direction `d` against the house, at the mark.
    fn open(&mut self, d: Dir, u: Address, qty: u64) {
        let mark = self.s.mark();
        self.rest(house(), d.close(), mark, qty);
        let c = self.take(u, d.open(), mark, qty);
        assert_eq!(c.filled(c.id()), qty, "{:?}", c.evs);
    }

    /// The house bids `qty` for what `d` holds, `k` away from $100.
    fn bid(&mut self, d: Dir, k: i64, qty: u64) -> Id {
        self.rest(house(), d.open(), d.p(k), qty)
    }

    fn cond(&mut self, u: Address, input: &[u8]) -> Id {
        self.ok(u, input).id()
    }

    fn close_stop(&mut self, u: Address, d: Dir, k: i64) -> Id {
        self.cond(u, &algo(STOP_MARKET, d.close(), d.p(k), 0, 0, CP))
    }
    fn close_tp(&mut self, u: Address, d: Dir, k: i64) -> Id {
        self.cond(u, &algo(TAKE_PROFIT_MARKET, d.close(), d.p(k), 0, 0, CP))
    }
    fn fixed_tp(&mut self, u: Address, d: Dir, k: i64, qty: u64) -> Id {
        self.cond(u, &algo(TAKE_PROFIT_MARKET, d.close(), d.p(k), 0, qty, RO))
    }
    fn waiting(&mut self, u: Address, d: Dir, k: i64, cb: u64, qty: u64) -> Id {
        self.cond(u, &algo(TRAILING, d.close(), d.p(k), cb, qty, RO))
    }
    fn active(&mut self, u: Address, d: Dir, cb: u64, qty: u64) -> Id {
        self.cond(u, &algo(TRAILING, d.close(), 0, cb, qty, RO))
    }
    fn fixed_stop(&mut self, u: Address, d: Dir, k: i64, qty: u64) -> Id {
        self.cond(u, &algo(STOP_MARKET, d.close(), d.p(k), 0, qty, RO))
    }

    /// Fixed-quantity stops far out of reach until the account's list has `n` ids.
    fn stuff(&mut self, u: Address, d: Dir, n: usize) {
        while self.s.algos(u).len() < n {
            self.fixed_stop(u, d, -4_900, 1);
        }
    }

    // ── Following the events ─────────────────────────────────────────────────────────────────

    fn list_len(&self, u: Address) -> usize {
        self.conds.values().filter(|c| c.user == u).count()
    }

    fn follow(&mut self, evs: &[Ev], sweep: bool) {
        let mark = self.s.mark();
        self.armed_now.clear();
        self.rearmed_now = false;
        if sweep {
            for c in self.conds.values_mut() {
                if let St::Active { peak } = &mut c.st {
                    *peak = if c.side == SELL { mark.max(*peak) } else { mark.min(*peak) };
                }
            }
        }
        // Rows of a match that `matched` has judged, and rows told together with a trigger.
        let mut done: BTreeSet<usize> = BTreeSet::new();
        let mut activated = self.activated.clone().into_iter();
        let (mut placing, mut noop, mut crossed, mut odd) = (0, 0, 0, false);
        for (i, e) in evs.iter().enumerate() {
            if done.contains(&i) {
                continue;
            }
            match *e {
                Ev::Attached { id, .. } => {
                    let (t, s) = leg_ids(id);
                    self.legs.extend([t, s]);
                }
                Ev::AlgoPlaced { user, id, side, kind, trigger, price, qty, tif, flags, .. } => {
                    let leg = self.legs.contains(&id);
                    if leg {
                        self.armed_now.insert(id);
                    }
                    let up = matches!((kind, side), (STOP | STOP_MARKET, BUY))
                        || matches!((kind, side), (TAKE_PROFIT | TAKE_PROFIT_MARKET, SELL));
                    let (cb, st) = if kind == TRAILING {
                        self.activations.insert((side, trigger));
                        self.callbacks.insert((side, price as u16));
                        (price as u16, St::Waiting { price: trigger })
                    } else {
                        self.prices.insert(trigger);
                        (0, St::Fixed { up, price: trigger })
                    };
                    let life = self.life_of(user);
                    let cp = flags & CP != 0;
                    let c = Cond { user, side, kind, tif, qty, cp, cb, leg, life, st };
                    if c.bound() && !leg {
                        assert!(self.amt(user) != 0, "bound to no position: {c:?}");
                    }
                    assert!(self.conds.insert(id, c).is_none(), "{id:?} placed twice");
                }
                Ev::Other(h) if h == AlgoOrderActivated::SIGNATURE_HASH => {
                    let (id, m, stop) = activated.next().unwrap();
                    crossed += usize::from(sweep);
                    let life = self.life_of(self.conds[&id].user);
                    let c = self.conds.get_mut(&id).expect("activated, but not live");
                    let St::Waiting { price } = c.st else { panic!("activated twice: {c:?}") };
                    assert_eq!(c.life, life, "a dead stop activated: {id:?} {c:?}");
                    assert_eq!(m, mark);
                    assert!(c.due(mark) || price == mark, "activated early: {c:?} at {mark}");
                    c.st = St::Active { peak: m };
                    assert_eq!(stop, c.stop());
                    self.note("activated");
                }
                Ev::Triggered { user, id, trigger, mark: m } => {
                    let c = self.conds.remove(&id).expect("fired, but not live");
                    assert_eq!((c.user, m), (user, mark));
                    assert!(c.due(mark), "{id:?} fired at {mark}: {c:?}");
                    let want = match c.st {
                        St::Fixed { price, .. } => price,
                        St::Active { .. } => c.stop(),
                        St::Waiting { .. } => panic!("a waiting stop fired: {c:?}"),
                    };
                    assert_eq!(trigger, want, "the stop that fired: {c:?}");
                    let dead = self.dead(&c);
                    match evs.get(i + 1) {
                        Some(&Ev::AlgoCancelled { id: x, reason, .. }) if x == id => {
                            done.insert(i + 1);
                            assert_eq!(reason == R_POSITION_CLOSED, dead, "{reason}: {c:?}");
                            if dead {
                                assert!(self.missed.remove(&id), "dead without a reason: {c:?}");
                                self.note(format!("spent at its trigger: {}", self.what(&c)));
                            }
                            noop += 1;
                            odd |= matches!(reason, R_REJECTED | R_FAULTED);
                            self.fired = None;
                        }
                        Some(&Ev::Placed { id: x, .. }) if x == id => {
                            assert!(!dead, "a dead order placed one: {id:?} {c:?}");
                            placing += 1;
                            self.fired = Some(Fired { id, c, at: trigger });
                        }
                        other => panic!("{id:?} fired, then {other:?}"),
                    }
                }
                Ev::Placed { user, id, qty, tif, .. } => {
                    self.matched(evs, i, user, id, qty, tif, &mut done)
                }
                // Outside a match: ADL, or a row that moves no amount.
                Ev::Position { user, amount, .. } => self.save(user, amount),
                Ev::AlgoCancelled { user, id, reason } => {
                    let c = self.conds.remove(&id).expect("cancelled, but not live");
                    assert_eq!(c.user, user);
                    match reason {
                        R_POSITION_CLOSED => {
                            // Not in a match and not after a trigger: a waiting stop whose
                            // position is over and whose activation price came.
                            assert!(sweep, "a stray 11: {id:?} {c:?}");
                            assert!(matches!(c.st, St::Waiting { .. }), "a stray 11: {c:?}");
                            assert!(self.dead(&c) && c.due(mark), "a stray 11: {c:?} at {mark}");
                            assert!(self.missed.remove(&id), "dead without a reason: {c:?}");
                            crossed += 1;
                            self.note("spent at its activation price");
                        }
                        R_SIBLING => {
                            assert!(c.leg && !self.dead(&c), "14 for {c:?}");
                        }
                        R_USER | R_LIQUIDATION | R_ADL | R_MARKET => {
                            self.missed.remove(&id);
                        }
                        _ => panic!("cancelled with {reason}: {c:?}"),
                    }
                }
                Ev::Reduced { id, qty, .. } => {
                    self.conds.get_mut(&id).expect("reduced, but not live").qty = qty
                }
                _ => {}
            }
        }
        assert!(placing <= PLACING && noop <= NOOP && crossed <= ACTIVATIONS);
        if let Some(b) = self.backlog.filter(|_| !odd) {
            assert_eq!((b.placing, b.noop), (placing, noop), "what the sweep charged");
        }
    }

    /// A short name for coverage counts.
    fn what(&self, c: &Cond) -> &'static str {
        match (c.leg, c.cp, c.cb != 0, c.st) {
            (true, ..) => "leg",
            (_, true, ..) => "closePosition",
            (_, _, true, St::Fixed { .. }) => "trailing, re-armed",
            (_, _, true, St::Waiting { .. }) => "trailing, waiting",
            (_, _, true, St::Active { .. }) => "trailing, activated",
            _ => "fixed quantity",
        }
    }

    /// One match: from the taker's `OrderPlaced` at `evs[i]` to the taker's last position row.
    #[allow(clippy::too_many_arguments)]
    fn matched(
        &mut self,
        evs: &[Ev],
        i: usize,
        taker: Address,
        taker_id: Id,
        qty: u64,
        tif: u8,
        done: &mut BTreeSet<usize>,
    ) {
        let fired = self.fired.take().filter(|f| f.id == taker_id);
        let life = self.life_of(taker);
        let end = evs[i + 1..]
            .iter()
            .position(|e| {
                matches!(
                    e,
                    Ev::Placed { .. }
                        | Ev::Triggered { .. }
                        | Ev::Adl { .. }
                        | Ev::Liquidated { .. }
                )
            })
            .map_or(evs.len(), |k| i + 1 + k);
        // Everybody the match met, the taker first; what each one has after it.
        let mut order = vec![taker];
        let mut touched: BTreeSet<Id> = BTreeSet::new();
        let (mut filled, mut traded) = (0, false);
        for e in &evs[i + 1..end] {
            let (maker, id) = match *e {
                Ev::Trade { taker: t, maker, maker_id, taker_id: x, qty, .. } => {
                    assert_eq!((t, x), (taker, taker_id));
                    (filled, traded) = (filled + qty, true);
                    (maker, maker_id)
                }
                Ev::Cancelled { user, id, reason: R_INSOLVENT | R_LIQUIDATION | R_STP } => {
                    (user, id)
                }
                _ => continue,
            };
            touched.insert(id);
            if !order.contains(&maker) {
                order.push(maker);
            }
        }
        if traded {
            let last = (i + 1..end)
                .rev()
                .find(|&k| matches!(evs[k], Ev::Position { user, .. } if user == taker))
                .expect("a match without the taker's position row");
            let mut finals: BTreeMap<Address, i64> = BTreeMap::new();
            for (k, e) in evs[..=last].iter().enumerate().skip(i + 1) {
                if let Ev::Position { user, amount, .. } = *e {
                    finals.insert(user, amount);
                    done.insert(k);
                }
            }
            let over: Vec<Address> = order
                .iter()
                .copied()
                .filter(|u| finals.get(u).is_some_and(|&a| ended(self.amt(*u), a)))
                .collect();
            for (&u, &a) in &finals {
                self.save(u, a);
            }
            // The rule of section 7.
            let mut want: Vec<(Address, BTreeSet<Id>)> = Vec::new();
            let (mut left, mut stopped) = (DEAD_SCANS, false);
            for u in over {
                let n = self.list_len(u);
                stopped |= n > left;
                let bound: BTreeSet<Id> = self
                    .conds
                    .iter()
                    .filter(|(_, c)| c.user == u && self.dead(c))
                    .map(|(&id, _)| id)
                    .collect();
                if stopped {
                    if !bound.is_empty() {
                        self.note("missed by the budget");
                    }
                    self.missed.extend(bound);
                    continue;
                }
                left -= n;
                if !bound.is_empty() {
                    want.push((u, bound));
                }
            }
            // What the match said.
            let mut got: Vec<(Address, BTreeSet<Id>)> = Vec::new();
            let mut rows = Vec::new();
            for (k, e) in evs[..last].iter().enumerate().skip(i + 1) {
                let Ev::AlgoCancelled { user, id, reason: R_POSITION_CLOSED } = *e else {
                    continue;
                };
                rows.push(k);
                done.insert(k);
                if got.last().is_none_or(|g| g.0 != user) {
                    got.push((user, BTreeSet::new()));
                }
                assert!(got.last_mut().unwrap().1.insert(id), "{id:?} cancelled twice");
            }
            assert_eq!(got, want, "the conditionals of the positions this match ended: {evs:#?}");
            if let (Some(&a), Some(&b)) = (rows.first(), rows.last()) {
                for (k, e) in evs[..end].iter().enumerate().skip(i + 1) {
                    match *e {
                        Ev::Cancelled { reason, .. }
                            if k <= last && EVICTIONS.contains(&reason) =>
                        {
                            assert!(k < a, "an eviction after the 11s")
                        }
                        Ev::Resolved { .. } => assert!(k > b, "an entry resolved before the 11s"),
                        Ev::Trade { .. } => assert!(k < a, "a trade after the 11s"),
                        Ev::Position { user, .. } if user != taker && k <= last => {
                            assert!(k < a, "a maker's position row after the 11s")
                        }
                        _ => {}
                    }
                }
                assert!(b < last, "the taker's own rows come after the 11s");
            }
            for (_, ids) in want {
                for id in ids {
                    let c = self.conds.remove(&id).unwrap();
                    if self.missed.remove(&id) {
                        self.note("missed, then cancelled with a later position");
                    }
                    let whose = if c.user == taker { "taker" } else { "maker" };
                    let how = if fired.is_some() { "a fire" } else { "an order" };
                    self.note(format!("11: {} of the {whose}, {how}", self.what(&c)));
                }
            }
        }
        // Is the conditional that placed this order armed again?
        let Some(Fired { id, c, at }) = fired else { return };
        let open = self.amt(taker) != 0 && self.life_of(taker) == life;
        let left = if c.cp { 0 } else { c.qty - filled };
        let tranche = filled == qty && qty == self.max_qty && open && (c.cp || left > 0);
        let limit = matches!(c.kind, STOP | TAKE_PROFIT);
        let capped = filled < qty && touched.len() >= TOUCHES && !(limit && tif == FOK);
        if tranche || capped {
            let up = match c.st {
                St::Fixed { up, .. } => up,
                _ => c.side == BUY,
            };
            self.prices.insert(at);
            let c = Cond { qty: left, st: St::Fixed { up, price: at }, ..c };
            self.note(format!("re-armed: {}", self.what(&c)));
            self.rearmed_now = true;
            self.conds.insert(id, c);
        }
    }

    // ── The stored state ─────────────────────────────────────────────────────────────────────

    fn blob(&mut self, key: B256) -> Vec<u8> {
        self.s.ctx.perp_load(key).unwrap()
    }

    /// The stored state against the model. Everything live is checked after every call; every id,
    /// trigger price, activation price and callback rate EVER used too, but in a long random run
    /// only after each 16th call (they add up to thousands).
    fn check(&mut self, evs: &[Ev], sweep: bool) {
        self.calls += 1;
        let all = self.s.ids.len() < 300 || self.calls.is_multiple_of(16);
        let mark = self.s.mark();
        // Accounts: positions, lists, caps, the per-user market index.
        let mut book: BTreeSet<Id> = BTreeSet::new();
        for u in self.s.users.clone() {
            let p = self.s.pos(u);
            assert_eq!((p.amount, p.generation), (self.amt(u), self.life_of(u)), "position of {u}");
            let ids = storage::load_user_algo_orders(&mut self.s.ctx, u, M).unwrap();
            let set: BTreeSet<Id> = ids.iter().map(|&i| Id(i)).collect();
            assert_eq!(set.len(), ids.len(), "{u}: an id twice in the list");
            let want: BTreeSet<Id> =
                self.conds.iter().filter(|x| x.1.user == u).map(|x| *x.0).collect();
            assert_eq!(set, want, "{u}: the conditional list; events {evs:#?}");
            for e in storage::load_buy_orders(&mut self.s.ctx, u, M).unwrap() {
                book.insert(Id(e.order_id));
            }
            for e in storage::load_sell_orders(&mut self.s.ctx, u, M).unwrap() {
                book.insert(Id(e.order_id));
            }
            let (orders, live, reserved) = self.s.load(u);
            assert!(live + reserved <= ALGO_CAP && orders + live + reserved <= OPEN_CAP);
            let member = storage::load_user_markets(&mut self.s.ctx, u).unwrap().contains(&M);
            assert_eq!(member, p.amount != 0 || orders + live > 0, "{u}: the market index");
        }
        // Records.
        let ids: Vec<Id> = if all {
            self.s.ids.iter().copied().collect()
        } else {
            self.conds.keys().copied().collect()
        };
        for id in ids {
            let r = self.s.record(id);
            let Some(c) = self.conds.get(&id).cloned() else {
                assert_eq!(r.is_some(), book.contains(&id), "{id:?}: a record nobody lists");
                assert!(r.is_none_or(|r| r.trigger_price == 0), "{id:?}: an ended conditional");
                assert!(self.blob(trail_link_key(&id.0)).is_empty(), "{id:?}: a link left over");
                continue;
            };
            let r = r.unwrap_or_else(|| panic!("{id:?} has no record: {c:?}"));
            let gen = self.s.pos(c.user).generation;
            assert_eq!((r.owner, r.market_id, r.side as u8), (c.user.into_array(), M, c.side));
            assert_eq!((r.close_position, r.trail_bps), (c.cp, c.cb));
            assert_eq!(r.is_position_bound(), c.bound(), "{id:?} {c:?}");
            assert_eq!(r.quantity - r.filled, c.qty, "{id:?} {c:?}");
            if c.bound() {
                let dead = self.dead(&c);
                assert_eq!(r.position_generation != gen, dead, "{id:?} {c:?}");
                assert_eq!(dead, self.missed.contains(&id), "{id:?} is dead: {c:?}");
            }
            if let St::Fixed { price, .. } | St::Waiting { price } = c.st {
                assert_eq!(r.trigger_price, price, "{id:?} {c:?}");
            }
        }
        assert!(self.missed.iter().all(|id| self.conds.contains_key(id)));
        assert!(self.conds.keys().all(|id| self.s.ids.contains(id)));
        self.check_fixed(all);
        for side in [BUY, SELL] {
            self.check_trailing(side, all);
        }
        // The deferred-work bit.
        if !sweep {
            return;
        }
        let deferred = self.deferred();
        if let Some(b) = self.backlog {
            assert_eq!(b.more, deferred);
        }
        let mut due = [0usize; 3];
        for (id, c) in &self.conds {
            if c.due(mark) && !self.armed_now.contains(id) {
                due[match c.st {
                    St::Fixed { .. } => 0,
                    St::Active { .. } => 1,
                    St::Waiting { .. } => 2,
                }] += 1;
            }
        }
        if !deferred {
            assert_eq!(due, [0; 3], "due and forgotten (fixed, trailing, waiting) at {mark}");
        } else if let Some(b) = self.backlog.filter(|_| !self.rearmed_now) {
            // A re-armed conditional sets the bit by itself (`drainDeferredWork`, "Returns"), also
            // when a later fire of the same sweep then ends its position.
            //
            // 2 fixed triggers, 4 trailing fires (a re-armed one is a fixed trigger by now), 8
            // activations.
            assert!(b.legs & 2 == 0 || due[0] > 0, "deferred fires that do not exist: {b:?}");
            assert!(b.legs & 4 == 0 || due[0] + due[1] > 0, "the same, trailing: {b:?}");
            assert!(b.legs & 8 == 0 || due[2] > 0, "deferred activations of nothing: {b:?}");
        }
    }

    /// The fixed index holds exactly the fixed conditionals: prices sorted, no empty level, no id
    /// twice.
    fn check_fixed(&mut self, all: bool) {
        let mut levels: BTreeMap<(bool, u64), BTreeSet<Id>> = BTreeMap::new();
        for (&id, c) in &self.conds {
            if let St::Fixed { up, price } = c.st {
                levels.entry((up, price)).or_default().insert(id);
                assert!(self.prices.contains(&price));
            }
        }
        let up = storage::load_algo_up_prices(&mut self.s.ctx, M).unwrap();
        let down = storage::load_algo_down_prices(&mut self.s.ctx, M).unwrap();
        let want = |dir| levels.keys().filter(|k| k.0 == dir).map(|k| k.1).collect::<Vec<_>>();
        assert_eq!(up, want(true), "the up prices");
        assert_eq!(down, want(false).into_iter().rev().collect::<Vec<_>>(), "the down prices");
        let mut prices: BTreeSet<u64> = levels.keys().map(|k| k.1).collect();
        if all {
            prices.extend(&self.prices);
        }
        for price in prices {
            for dir in [true, false] {
                let key = if dir { algo_up_level_key } else { algo_down_level_key }(M, price);
                let blob = self.blob(key);
                let ids: Vec<Id> = blob.chunks(32).map(id_at).collect();
                let set: BTreeSet<Id> = ids.iter().copied().collect();
                assert_eq!(set.len(), ids.len(), "an id twice in level {price}");
                let want = levels.get(&(dir, price)).cloned().unwrap_or_default();
                assert_eq!(set, want, "level {price} (up: {dir})");
            }
        }
    }

    /// One FIFO of the trailing structure, head to tail, both directions of every link checked.
    fn queue(&mut self, key: B256, active: bool) -> Vec<(Id, u64)> {
        let q = self.blob(key);
        if q.is_empty() {
            return Vec::new();
        }
        assert_eq!(q.len(), 64);
        let (mut at, tail) = (id_at(&q), id_at(&q[32..]));
        let (mut prev, mut out) = (None, Vec::new());
        loop {
            let l = self.blob(trail_link_key(&at.0));
            assert_eq!(l.len(), 73, "{at:?} is queued without a link");
            assert_eq!(l[0] & 1 != 0, active, "{at:?}: the link's state");
            assert_eq!((l[0] & 2 != 0).then(|| id_at(&l[9..])), prev, "{at:?}: prev");
            out.push((at, be(&l[1..])));
            assert!(out.len() < 10_000, "a cycle");
            if l[0] & 4 == 0 {
                assert_eq!(at, tail, "the tail");
                return out;
            }
            prev = Some(at);
            at = id_at(&l[41..]);
        }
    }

    /// The trailing structure of one side holds exactly the trailing orders the model has, each in
    /// the queue of its state, and its directory, price list and cached meta agree.
    fn check_trailing(&mut self, side: u8, all: bool) {
        let meta = self.blob(trail_meta_key(M));
        let m: Vec<u64> = if meta.is_empty() {
            vec![0; 10]
        } else {
            assert_eq!(meta.len(), 160);
            meta[80 * usize::from(side)..][..80].chunks(8).map(be).collect()
        };
        let (base, len, dir_len, best_thr, max_front, pend_front) =
            (m[0], m[1], m[6], m[7], m[8], m[9]);
        // Activated: directory → buckets → links.
        let dir: Vec<(u16, u64, u64, u64)> = self
            .blob(trail_dir_key(M, side))
            .chunks(26)
            .map(|c| {
                (u16::from_be_bytes([c[0], c[1]]), be(&c[2..]), be(&c[10..]), be(&c[18..]))
            })
            .collect();
        assert_eq!(dir_len, dir.len() as u64, "side {side}: dir_len");
        assert_eq!(base == len, dir.is_empty(), "side {side}: stack and directory");
        let mut active: BTreeMap<Id, u16> = BTreeMap::new();
        let mut thrs = Vec::new();
        for &(cb, tag, elem, peak) in &dir {
            let q = self.queue(trail_bucket_key(M, side, cb), true);
            assert_eq!(q.first().map(|x| x.1), Some(tag), "side {side} cb {cb}: the front's tag");
            assert!(q.windows(2).all(|w| w[0].1 <= w[1].1), "side {side} cb {cb}: tags fall");
            assert!(base <= elem && elem < len && elem <= max_front);
            let front = &self.conds[&q[0].0];
            assert_eq!(front.st, St::Active { peak }, "side {side} cb {cb}: the front's peak");
            let (p, b) = (u128::from(peak), u128::from(cb));
            thrs.push(if side == SELL {
                (p * (10_000 - b) / 10_000) as u64
            } else {
                (p * (10_000 + b)).div_ceil(10_000) as u64
            });
            for (id, _) in q {
                assert!(active.insert(id, cb).is_none());
            }
        }
        if side == SELL {
            assert!(thrs.windows(2).all(|w| w[0] >= w[1]), "directory order: {thrs:?}");
        } else {
            assert!(thrs.windows(2).all(|w| w[0] <= w[1]), "directory order: {thrs:?}");
        }
        assert_eq!(best_thr, thrs.first().copied().unwrap_or(0), "side {side}: best_thr");
        let want: BTreeMap<Id, u16> = self
            .conds
            .iter()
            .filter(|(_, c)| c.side == side && matches!(c.st, St::Active { .. }))
            .map(|(&id, c)| (id, c.cb))
            .collect();
        assert_eq!(active, want, "side {side}: the activated stops");
        for (s, cb) in self.callbacks.clone() {
            if all && s == side && !dir.iter().any(|d| d.0 == cb) {
                assert!(self.blob(trail_bucket_key(M, side, cb)).is_empty(), "bucket {cb}");
            }
        }
        // Waiting: price list → levels → links.
        let prices: Vec<u64> =
            self.blob(trail_pending_prices_key(M, side)).chunks(8).map(be).collect();
        if side == SELL {
            assert!(prices.windows(2).all(|w| w[0] < w[1]), "activation prices: {prices:?}");
        } else {
            assert!(prices.windows(2).all(|w| w[0] > w[1]), "activation prices: {prices:?}");
        }
        assert_eq!(pend_front, prices.first().copied().unwrap_or(0), "side {side}: pend_front");
        let mut waiting: BTreeMap<Id, u64> = BTreeMap::new();
        for &p in &prices {
            let q = self.queue(trail_pending_level_key(M, side, p), false);
            assert!(!q.is_empty(), "an activation price without orders");
            for (id, _) in q {
                assert!(waiting.insert(id, p).is_none());
            }
        }
        let want: BTreeMap<Id, u64> = self
            .conds
            .iter()
            .filter(|(_, c)| c.side == side)
            .filter_map(|(&id, c)| match c.st {
                St::Waiting { price } => Some((id, price)),
                _ => None,
            })
            .collect();
        assert_eq!(waiting, want, "side {side}: the waiting stops");
        for (s, p) in self.activations.clone() {
            if all && s == side && !prices.contains(&p) {
                assert!(self.blob(trail_pending_level_key(M, side, p)).is_empty(), "level {p}");
            }
        }
        // The views: the best mark of every activated stop, and the state of the others.
        for (id, c) in self.conds.clone() {
            if c.side != side || c.cb == 0 {
                continue;
            }
            let v = self.s.algo(id).expect("getAlgoOrder of a live conditional");
            let got = (v.orderType, v.callbackRateBps, v.activated, v.peakPrice, v.currentStop);
            let want = match c.st {
                St::Waiting { .. } => (false, 0, 0),
                St::Active { peak } => (true, peak, c.stop()),
                St::Fixed { price, .. } => (true, 0, price),
            };
            assert_eq!(got, (TRAILING, c.cb, want.0, want.1, want.2), "{id:?} {c:?}");
        }
    }

    // ── Shared assertions ────────────────────────────────────────────────────────────────────

    /// The conditionals of `u` that are not TP/SL legs, in list order.
    fn without_legs(&mut self, u: Address) -> Vec<Id> {
        let ids = self.s.algos(u);
        ids.into_iter().filter(|x| !self.legs.contains(x)).collect()
    }

    /// `ids` are gone: the view refuses them and the owner's list does not have them.
    fn assert_gone(&mut self, u: Address, ids: &[Id]) {
        let list = self.s.algos(u);
        for &id in ids {
            assert!(!list.contains(&id), "{id:?} is still listed");
            assert!(self.s.algo(id).is_none(), "{id:?} still answers getAlgoOrder");
        }
    }
}

/// `(id, 11)` of each.
fn eleven(ids: &[Id]) -> Vec<(Id, u8)> {
    ids.iter().map(|&id| (id, R_POSITION_CLOSED)).collect()
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// §1 Every kind × every way a match ends a position × opened again the same way
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// A position-bound conditional in one of its states. Its trigger is `k` from $100 in the
/// position's favour.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    /// `closePosition` STOP_MARKET, 6 % against.
    CloseStop,
    /// `closePosition` TAKE_PROFIT_MARKET, 16 % in favour.
    CloseTp,
    /// The stop at 1 % against, after its first tranche.
    BetweenTranches,
    /// A trailing stop waiting for 15 % in favour.
    Waiting,
    /// A trailing stop activated at the mark, 10 % callback.
    Activated,
    /// A trailing stop with 1 % callback, re-armed by a tranche as a fixed stop …
    RearmedByTranche,
    /// … and by the 64-touch cap.
    RearmedByTouches,
}

/// How the position of 100 (or what the state left of it) ends.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Way {
    /// Her own market order for all of it.
    Market,
    /// Her own IOC for 5 more than it.
    Flip,
    /// Her resting order, filled in BOB's call: reduce-only, plain, and for 5 more.
    ReduceOnlyMaker,
    Maker,
    MakerFlip,
    /// Her own fixed-quantity stop, in a push.
    OwnStop,
    /// BOB's stop meets her resting order, in a push.
    StrangersStop,
    /// CAROL's liquidation close meets her resting order, in a push.
    StrangersLiquidation,
    /// One batch: close; close and open 7 again; flip by 5 and flip back by 12.
    Batch,
    BatchAndAgain,
    BatchThereAndBack,
    /// A cancel-and-replace whose replacement closes it.
    Modify,
    /// Somebody relays her signed order, which flips it by 5.
    SignedFlip,
}

const WAYS: [Way; 13] = [
    Way::Market,
    Way::Flip,
    Way::ReduceOnlyMaker,
    Way::Maker,
    Way::MakerFlip,
    Way::OwnStop,
    Way::StrangersStop,
    Way::StrangersLiquidation,
    Way::Batch,
    Way::BatchAndAgain,
    Way::BatchThereAndBack,
    Way::Modify,
    Way::SignedFlip,
];

impl W {
    /// [`W::new`] with a ±50 % price band and ALICE's API key.
    fn wide() -> W {
        let mut w = W::new();
        w.set_max_quantity(1_000_000);
        w.ok(
            ALICE,
            &registerApiKeyCall {
                keyId: 1,
                pubkey: key().verifying_key().to_bytes().into(),
                expiry: 0,
            }
            .abi_encode(),
        );
        w
    }

    /// `n` one-lot bids of the house (as `d` reads it), `k` from $100.
    fn wall(&mut self, d: Dir, k: i64, n: usize) {
        for part in vec![item(d.open(), d.p(k), 1, GTC); n].chunks(64) {
            self.ok(house(), &batchPlaceOrdersCall { orders: part.to_vec() }.abi_encode());
        }
    }

    /// Puts one conditional of `kind` on ALICE's position of 100 and returns its id. The mark is
    /// $100 again afterwards.
    fn arm(&mut self, d: Dir, kind: Kind) -> Id {
        match kind {
            Kind::CloseStop => self.close_stop(ALICE, d, -600),
            Kind::CloseTp => self.close_tp(ALICE, d, 1_600),
            Kind::Waiting => self.waiting(ALICE, d, 1_500, 100, 100),
            Kind::Activated => self.active(ALICE, d, 1_000, 100),
            Kind::BetweenTranches | Kind::RearmedByTranche | Kind::RearmedByTouches => {
                let before = self.s.amount(ALICE).abs();
                let id = if kind == Kind::BetweenTranches {
                    self.close_stop(ALICE, d, -100)
                } else {
                    self.active(ALICE, d, 100, 100)
                };
                let closes = if kind == Kind::RearmedByTouches {
                    self.wall(d, -110, 70);
                    TOUCHES as i64
                } else {
                    self.set_max_quantity(30);
                    self.bid(d, -110, 30);
                    30
                };
                let c = self.tick(d.p(-100));
                assert_eq!((c.triggered(), c.filled(id)), (vec![id], closes as u64));
                assert_eq!(self.s.amount(ALICE), (before - closes) * d.sign());
                assert!(self.deferred(), "a re-armed order is deferred work");
                let v = self.s.algo(id).expect("re-armed under its own id");
                assert_eq!((v.triggerPrice, v.closePosition), (d.p(-100), !v.activated));
                assert_eq!(v.quantity, if v.closePosition { 0 } else { 100 - closes as u64 });
                self.set_max_quantity(1_000_000);
                self.ok(house(), &cancel_all());
                assert!(self.tick(MARK).triggered().is_empty());
                id
            }
        }
    }

    /// Ends ALICE's position in direction `d`. Returns the call that ended it, what she holds after
    /// it (counted in `d`) and the conditionals that fired in it.
    fn end(&mut self, d: Dir, way: Way) -> (Call, i64, Vec<Id>) {
        let a = self.s.amount(ALICE).unsigned_abs();
        let other = Dir(d.close());
        match way {
            Way::Market => {
                self.bid(d, 0, a);
                (self.ok(ALICE, &plain(d.close(), 0, a, MKT, IOC, 0)), 0, vec![])
            }
            Way::Flip => {
                self.bid(d, 0, a + 5);
                (self.take(ALICE, d.close(), MARK, a + 5), -5, vec![])
            }
            Way::ReduceOnlyMaker => {
                self.ok(ALICE, &plain(d.close(), d.p(10), a, LIMIT, GTC, RO));
                (self.take(BOB, d.open(), d.p(10), a), 0, vec![])
            }
            Way::Maker | Way::MakerFlip => {
                let more = if way == Way::Maker { 0 } else { 5 };
                self.rest(ALICE, d.close(), d.p(10), a + more);
                (self.take(BOB, d.open(), d.p(10), a + more), -(more as i64), vec![])
            }
            Way::OwnStop => {
                let id = self.fixed_stop(ALICE, d, -40, a);
                self.bid(d, -50, a);
                (self.tick(d.p(-40)), 0, vec![id])
            }
            Way::StrangersStop => {
                self.open(other, BOB, a);
                let id = self.fixed_stop(BOB, other, -40, a);
                self.rest(ALICE, d.close(), d.p(30), a);
                (self.tick(d.p(40)), 0, vec![id])
            }
            Way::StrangersLiquidation => {
                // Crossed, with $20 a contract: maintenance is a sixth, $16.67 at $100. 10 %
                // against her leave $10 of the $18.33 she then needs: liquidated, and solvent.
                self.ok(CAROL, &setMarginTypeCall { marketId: M, marginType: 0 }.abi_encode());
                self.open(other, CAROL, a);
                self.s.set_wallet(CAROL, 20_000_000 * a as i64);
                self.rest(ALICE, d.close(), d.p(980), a);
                let c = self.tick(d.p(1_000));
                assert!(c.evs.iter().any(|e| matches!(e, Ev::Liquidated { user: CAROL, .. })));
                assert_eq!(self.s.amount(CAROL), 0);
                (c, 0, vec![])
            }
            Way::Batch | Way::BatchAndAgain | Way::BatchThereAndBack => {
                let (first, then) = match way {
                    Way::Batch => (a, 0),
                    Way::BatchAndAgain => (a, 7),
                    _ => (a + 5, 12),
                };
                self.bid(d, -10, first);
                let mut orders = vec![item(d.close(), d.p(-10), first, IOC)];
                if then > 0 {
                    self.rest(house(), d.close(), d.p(10), then);
                    orders.push(item(d.open(), d.p(10), then, IOC));
                }
                let c = self.ok(ALICE, &batchPlaceOrdersCall { orders }.abi_encode());
                (c, a as i64 - first as i64 + then as i64, vec![])
            }
            Way::Modify => {
                let old = self.rest(ALICE, d.close(), d.p(700), 1);
                self.bid(d, 0, a);
                let c = self.ok(ALICE, &modify(&[old], vec![item(d.close(), MARK, a, IOC)]));
                (c, 0, vec![])
            }
            Way::SignedFlip => {
                self.bid(d, 0, a + 5);
                let e = entry(other, a + 5).tif(IOC).tp(other.p(4_500)).sl(other.p(-4_500));
                let (input, _) = signed(&self.s, e, 1);
                (self.ok(DAVE, &input), -5, vec![])
            }
        }
    }

    /// ALICE holds 20 in direction `d` again and places the same protection at the same trigger. It
    /// must be accepted, and must close the 20 when its trigger comes. Nothing older acts: [`W`]
    /// knows every id that lives.
    fn the_same_again(&mut self, d: Dir, kind: Kind) {
        self.tick(MARK);
        let held = self.s.amount(ALICE) * d.sign();
        self.open(d, ALICE, (20 - held) as u64);
        assert_eq!(self.s.amount(ALICE), 20 * d.sign());
        let (new, path) = match kind {
            Kind::CloseStop => (self.close_stop(ALICE, d, -600), vec![-600]),
            Kind::CloseTp => (self.close_tp(ALICE, d, 1_600), vec![1_600]),
            Kind::Waiting => (self.waiting(ALICE, d, 1_500, 100, 20), vec![1_500, 300]),
            Kind::Activated => (self.active(ALICE, d, 1_000, 20), vec![-1_000]),
            _ => (self.close_stop(ALICE, d, -100), vec![-100]),
        };
        for (i, &k) in path.iter().enumerate() {
            self.bid(d, k - 10, 20);
            let c = self.tick(d.p(k));
            if i + 1 < path.len() {
                assert!(c.triggered().is_empty() && self.activated.iter().any(|a| a.0 == new));
                self.ok(house(), &cancel_all());
            } else {
                assert_eq!((c.triggered(), c.filled(new)), (vec![new], 20), "{kind:?}");
            }
        }
        assert_eq!(self.s.amount(ALICE), 0);
    }
}

/// One kind through every way, both directions, isolated or crossed.
fn ends_with_its_position(kind: Kind, crossed: bool) {
    for d in DIRS {
        for way in WAYS {
            let mut w = W::wide();
            if crossed {
                w.ok(ALICE, &setMarginTypeCall { marketId: M, marginType: 0 }.abi_encode());
            }
            // It belongs to no position: it stays through everything below.
            let survivor = w.fixed_stop(ALICE, d, -4_500, 3);
            w.open(d, ALICE, 100);
            let id = w.arm(d, kind);
            assert_eq!(w.s.algos(ALICE), vec![survivor, id], "{kind:?} {way:?}");
            let (c, left, fired) = w.end(d, way);
            assert_eq!(w.s.amount(ALICE), left * d.sign(), "{kind:?} {way:?}");
            assert_eq!(c.algo_cancels(), eleven(&[id]), "{d:?} {kind:?} {way:?}");
            assert_eq!(c.triggered(), fired, "{d:?} {kind:?} {way:?}");
            w.assert_gone(ALICE, &[id]);
            let rest = w.without_legs(ALICE);
            assert_eq!(rest, vec![survivor], "{d:?} {kind:?} {way:?}");
            w.the_same_again(d, kind);
            w.assert_gone(ALICE, &[id]);
            assert!(w.s.algo(survivor).is_some());
        }
    }
}

#[test]
fn a_close_position_stop_ends_with_its_position() {
    ends_with_its_position(Kind::CloseStop, false);
}

#[test]
fn a_close_position_take_profit_ends_with_its_position() {
    ends_with_its_position(Kind::CloseTp, false);
}

#[test]
fn a_close_position_stop_between_tranches_ends_with_its_position() {
    ends_with_its_position(Kind::BetweenTranches, false);
}

#[test]
fn a_waiting_trailing_stop_ends_with_its_position() {
    ends_with_its_position(Kind::Waiting, false);
}

#[test]
fn an_activated_trailing_stop_ends_with_its_position() {
    ends_with_its_position(Kind::Activated, false);
}

#[test]
fn a_trailing_stop_re_armed_by_a_tranche_ends_with_its_position() {
    ends_with_its_position(Kind::RearmedByTranche, false);
}

#[test]
fn a_trailing_stop_re_armed_by_the_touch_cap_ends_with_its_position() {
    ends_with_its_position(Kind::RearmedByTouches, false);
}

/// The rule does not know the margin mode.
#[test]
fn a_crossed_position_takes_them_along_too() {
    for kind in [Kind::CloseStop, Kind::Waiting, Kind::Activated, Kind::RearmedByTranche] {
        ends_with_its_position(kind, true);
    }
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// §2 All kinds at once
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// What [`mixed`] put on ALICE's position.
struct Mixed {
    /// The bound ones, in the order of her list.
    bound: Vec<Id>,
    /// The fixed-quantity ones, one of each type.
    fixed: Vec<Id>,
    /// BOB's, bound to his own position, next to hers in every level and queue.
    bobs: Vec<Id>,
}

/// ALICE and BOB hold 100 in direction `d`, ALICE through an entry with TP/SL. She has every kind
/// of conditional, some twice at one price or callback, and he has one between hers in each place.
fn mixed(d: Dir) -> (W, Mixed) {
    let mut w = W::wide();
    w.rest(house(), d.close(), MARK, 200);
    let e = entry(d, 100).tp(d.p(1_600)).sl(d.p(-600));
    let c = w.ok(ALICE, &e.call());
    let (tp_leg, sl_leg) = leg_ids(c.id());
    w.take(BOB, d.open(), MARK, 100);
    let mut m = Mixed { bound: vec![tp_leg, sl_leg], fixed: vec![], bobs: vec![] };
    let (close, at) = (d.close(), |k| d.p(k));
    m.fixed.push(w.cond(ALICE, &algo(STOP_MARKET, close, at(-600), 0, 40, RO)));
    m.bound.push(w.close_stop(ALICE, d, -600));
    m.bobs.push(w.close_stop(BOB, d, -600));
    m.bound.push(w.close_stop(ALICE, d, -600));
    m.fixed.push(w.cond(ALICE, &algo(TAKE_PROFIT_MARKET, close, at(1_600), 0, 7, RO)));
    m.bound.push(w.close_tp(ALICE, d, 1_600));
    m.bobs.push(w.close_tp(BOB, d, 1_600));
    m.bound.push(w.waiting(ALICE, d, 1_500, 100, 10));
    m.bobs.push(w.waiting(BOB, d, 1_500, 100, 10));
    m.bound.push(w.waiting(ALICE, d, 1_500, 200, 10));
    m.fixed.push(w.cond(ALICE, &algo(STOP, close, at(-700), at(-710), 5, RO)));
    m.bound.push(w.active(ALICE, d, 1_000, 10));
    m.bobs.push(w.active(BOB, d, 1_000, 10));
    m.bound.push(w.active(ALICE, d, 1_000, 10));
    m.bound.push(w.active(ALICE, d, 900, 10));
    m.fixed.push(w.cond(ALICE, &algo(TAKE_PROFIT, close, at(1_700), at(1_690), 5, RO)));
    m.bound.push(w.waiting(ALICE, d, 1_400, 100, 10));
    (w, m)
}

/// Every bound one goes, in the order of her list; the four fixed-quantity types stay, whatever the
/// way; and BOB's, which share every level, bucket and queue with hers, stay and still work.
#[test]
fn all_bound_ones_go_and_only_they() {
    for d in DIRS {
        for way in WAYS {
            if way == Way::StrangersStop || way == Way::StrangersLiquidation {
                continue; // BOB and the price are taken here; §1 has them
            }
            let (mut w, m) = mixed(d);
            let maker = matches!(way, Way::ReduceOnlyMaker | Way::Maker | Way::MakerFlip);
            // BOB closes part of his own position as the taker, or stays out of it.
            let (c, left, fired) = if maker {
                w.rest(ALICE, d.close(), d.p(10), 100);
                (w.take(CAROL, d.open(), d.p(10), 100), 0, vec![])
            } else {
                w.end(d, way)
            };
            assert_eq!(w.s.amount(ALICE), left * d.sign());
            assert_eq!(c.algo_cancels(), eleven(&m.bound), "{d:?} {way:?}");
            assert_eq!(c.triggered(), fired);
            w.assert_gone(ALICE, &m.bound);
            let rest = w.without_legs(ALICE);
            assert_eq!(rest, m.fixed, "{way:?}");
            assert_eq!(w.s.algos(BOB), m.bobs);
        }
        // BOB's own ones work: 1 % back from the activation at 15 %, then the stop for the rest.
        let (mut w, m) = mixed(d);
        w.end(d, Way::Market);
        w.tick(d.p(1_500));
        assert_eq!(w.activated.iter().map(|a| a.0).collect::<Vec<_>>(), vec![m.bobs[2]]);
        w.bid(d, 1_300, 10);
        assert_eq!(w.tick(d.p(1_350)).triggered(), vec![m.bobs[2]]);
        w.bid(d, -610, 90);
        // His 10 % trail from the 15 % best and the stop are both due: the stop is served first.
        let c = w.tick(d.p(-600));
        assert!(c.triggered().contains(&m.bobs[0]));
        assert_eq!(w.s.amount(BOB), 0);
        assert_eq!(c.algo_cancels().iter().filter(|x| m.bobs.contains(&x.0)).count(), 2);
    }
}

/// The fixed-quantity ones protect the NEXT position: opened again the same way, the 40 at 6 %
/// fires and closes.
#[test]
fn a_fixed_quantity_conditional_works_on_the_next_position() {
    for d in DIRS {
        let (mut w, m) = mixed(d);
        w.end(d, Way::Market);
        w.open(d, ALICE, 30);
        w.ok(BOB, &cancel_all());
        w.bid(d, -610, 100);
        let c = w.tick(d.p(-600));
        assert_eq!((c.triggered(), c.filled(m.fixed[0])), (vec![m.fixed[0]], 30));
        assert_eq!((w.s.amount(ALICE), w.s.algos(ALICE)), (0, m.fixed[1..].to_vec()));
    }
}

/// The order of the rows when her own entry with TP/SL flips the position: the reduce-only order
/// that would now open (6), the bound conditionals (11), her own rows, the entry's resolution.
#[test]
fn the_rows_of_a_flip_by_an_entry() {
    for d in DIRS {
        let other = Dir(d.close());
        let (mut w, m) = mixed(d);
        let ro = w.ok(ALICE, &plain(d.close(), d.p(300), 4, LIMIT, GTC, RO)).id();
        w.bid(d, 0, 110);
        let e = entry(other, 110).tif(IOC);
        let c = w.ok(ALICE, &e.call());
        let mut want = vec![Ev::Cancelled { user: ALICE, id: ro, reason: 6 }];
        want.extend(
            m.bound.iter().map(|&id| Ev::AlgoCancelled { user: ALICE, id, reason: 11 }),
        );
        want.extend(moved(ALICE, 10 * other.sign(), 100));
        want.extend(resolved(ALICE, e, c.id(), 10, ARMED));
        assert_eq!(c.evs[c.at(want[0])..], want);
    }
}

/// The same as a maker: her resting entry flips the position in CAROL's call. Her position row, the
/// 11s, then the entry's resolution with the new pair, which belongs to the new position and stays,
/// then CAROL's rows.
#[test]
fn the_rows_of_a_flip_by_a_resting_entry() {
    for d in DIRS {
        let other = Dir(d.close());
        let (mut w, m) = mixed(d);
        let e = entry(other, 110).at(d.p(10)).tp(d.p(-800)).sl(d.p(800));
        let id = w.ok(ALICE, &e.call()).id();
        let c = w.take(CAROL, d.open(), d.p(10), 110);
        let own = c.at(Ev::Position { user: ALICE, amount: 10 * other.sign(), closed: 100 });
        let mut want: Vec<Ev> = m.bound.iter().map(|&id| cancelled(ALICE, id)).collect();
        want.extend(resolved(ALICE, e, id, 10, ARMED));
        want.extend(moved(CAROL, 110 * d.sign(), 0));
        assert_eq!(c.evs[own + 1..], want);
        let (tp, sl) = leg_ids(id);
        assert_eq!(w.s.algos(ALICE), [&m.fixed[..], &[tp, sl]].concat());
    }
}

/// A maker's conditionals go in the taker's call, after the maker's own position row; the taker's
/// go first, then the makers' in the order the match met them.
#[test]
fn the_taker_goes_first_then_the_makers_as_met() {
    for d in DIRS {
        let other = Dir(d.close());
        let mut w = W::wide();
        for u in [CAROL, BOB] {
            w.open(d, u, 5);
        }
        w.open(other, DAVE, 10);
        let c1 = w.close_stop(CAROL, d, -600);
        let b1 = w.waiting(BOB, d, 1_500, 100, 5);
        let b2 = w.active(BOB, d, 500, 5);
        let c2 = w.active(CAROL, d, 500, 5);
        let d1 = w.active(DAVE, other, 500, 10);
        let d2 = w.close_tp(DAVE, other, 900);
        w.rest(CAROL, d.close(), d.p(20), 5);
        w.rest(BOB, d.close(), d.p(10), 5); // the better price, met first
        let c = w.take(DAVE, d.open(), d.p(20), 10);
        assert_eq!(c.algo_cancels(), eleven(&[d1, d2, b1, b2, c1, c2]));
        let flat = |user, closed| Ev::Position { user, amount: 0, closed };
        assert!(c.at(flat(CAROL, 5)) < c.at(cancelled(DAVE, d1)));
        assert!(c.at(cancelled(CAROL, c2)) < c.at(flat(DAVE, 10)));
    }
}

fn cancelled(user: Address, id: Id) -> Ev {
    Ev::AlgoCancelled { user, id, reason: R_POSITION_CLOSED }
}

/// A position that changes and does not end keeps all of them: a reduction to one lot by a taker,
/// a maker fill and a fired stop, an addition, a new leverage.
#[test]
fn a_position_that_only_changes_keeps_them() {
    for d in DIRS {
        let (mut w, m) = mixed(d);
        let all = w.s.algos(ALICE);
        w.bid(d, 0, 50);
        assert!(w.take(ALICE, d.close(), MARK, 50).algo_cancels().is_empty());
        w.rest(ALICE, d.close(), d.p(10), 30);
        assert!(w.take(CAROL, d.open(), d.p(10), 30).algo_cancels().is_empty());
        let own = w.fixed_stop(ALICE, d, -50, 19);
        w.bid(d, -60, 19);
        let c = w.tick(d.p(-50));
        assert_eq!((c.triggered(), c.algo_cancels()), (vec![own], vec![]));
        assert_eq!(w.s.amount(ALICE), d.sign());
        w.open(d, ALICE, 9);
        w.ok(ALICE, &setLeverageCall { marketId: M, leverage: 2 }.abi_encode());
        assert_eq!((w.s.algos(ALICE), w.s.amount(ALICE)), (all, 10 * d.sign()));
        // … and the last lot takes them along.
        w.bid(d, 0, 10);
        assert_eq!(w.take(ALICE, d.close(), MARK, 10).algo_cancels(), eleven(&m.bound));
    }
}

/// Only the amounts before and after the match count. A FOK that meets nothing but its owner's own
/// order passes through zero on the way and ends nothing; one that nets the position to zero ends
/// it once.
#[test]
fn what_the_amount_did_inside_the_match_does_not_count() {
    for d in DIRS {
        let mut w = W::wide();
        w.open(d, ALICE, 5);
        let ids = [w.close_stop(ALICE, d, -600), w.active(ALICE, d, 500, 5)];
        w.rest(ALICE, d.open(), MARK, 10);
        let c = w.ok(ALICE, &plain(d.close(), MARK, 10, LIMIT, FOK, 0));
        assert_eq!((c.filled(c.id()), w.s.amount(ALICE)), (10, 5 * d.sign()));
        assert!(c.algo_cancels().is_empty());
        assert_eq!(w.s.algos(ALICE), ids);
        w.rest(ALICE, d.open(), MARK, 10);
        w.bid(d, 0, 5);
        let c = w.ok(ALICE, &plain(d.close(), MARK, 15, LIMIT, FOK, 0));
        assert_eq!((c.filled(c.id()), w.s.amount(ALICE)), (15, 0));
        assert_eq!(c.algo_cancels(), eleven(&ids));
    }
}

/// The places come back at once: 32 bound conditionals block the 33rd, the close frees all 32, and
/// `setMarginType` (which any open conditional refuses with -4047) goes through.
#[test]
fn the_places_come_back_with_the_close() {
    let d = Dir(BUY);
    let mut w = W::wide();
    for _ in 0..2 {
        w.open(d, ALICE, 5);
        for k in 0..ALGO_CAP as i64 {
            match k % 4 {
                0 => w.close_stop(ALICE, d, -600),
                1 => w.close_tp(ALICE, d, 600 + 10 * k),
                2 => w.waiting(ALICE, d, 700, 100, 5),
                _ => w.active(ALICE, d, 500, 5),
            };
        }
        w.refused(ALICE, &algo(STOP_MARKET, SELL, 9_000, 0, 0, CP), E_PLACE_ALGO_CAP);
        w.bid(d, 0, 5);
        let c = w.take(ALICE, d.close(), MARK, 5);
        assert_eq!(c.algo_cancels().len(), ALGO_CAP);
        assert!(w.s.algos(ALICE).is_empty());
    }
    w.ok(ALICE, &setMarginTypeCall { marketId: M, marginType: 0 }.abi_encode());
    let e = entry(d, 1);
    w.ok(ALICE, &e.at(d.p(-100)).call());
}

/// A batch closes, opens the same way and closes again: the bound ones go once, with the first.
#[test]
fn a_batch_that_opens_and_closes_twice_cancels_once() {
    for d in DIRS {
        let mut w = W::wide();
        w.open(d, ALICE, 10);
        let ids = [w.close_stop(ALICE, d, -600), w.waiting(ALICE, d, 900, 100, 10)];
        w.bid(d, -10, 30);
        w.rest(house(), d.close(), d.p(10), 30);
        let (close, open) = (item(d.close(), d.p(-10), 10, IOC), item(d.open(), d.p(10), 10, IOC));
        let orders = vec![close.clone(), open.clone(), close, open];
        let c = w.ok(ALICE, &batchPlaceOrdersCall { orders }.abi_encode());
        assert_eq!(c.algo_cancels(), eleven(&ids));
        assert_eq!(w.s.amount(ALICE), 10 * d.sign());
        // In the first item: before the second trade.
        let trades: Vec<usize> = (0..c.evs.len())
            .filter(|&i| matches!(c.evs[i], Ev::Trade { .. }))
            .collect();
        let at = c.at(cancelled(ALICE, ids[0]));
        assert!(trades[0] < at && at < trades[1]);
    }
}

/// A sub-account's position takes its own ones along, not its owner's.
#[test]
fn a_sub_account_has_its_own() {
    let d = Dir(BUY);
    let mut w = W::wide();
    let out = w.ok(ALICE, &createSubAccountCall { name: "s0".into() }.abi_encode());
    let sub = createSubAccountCall::abi_decode_returns(&out.ret).unwrap();
    w.s.enroll(sub);
    let as_sub =
        |data: Vec<u8>| asSubAccountCall { subAccount: sub, data: data.into() }.abi_encode();
    w.open(d, ALICE, 5);
    let hers = w.close_stop(ALICE, d, -600);
    w.rest(house(), SELL, MARK, 5);
    w.ok(ALICE, &as_sub(plain(BUY, MARK, 5, LIMIT, IOC, 0)));
    w.ok(ALICE, &as_sub(algo(STOP_MARKET, SELL, d.p(-600), 0, 0, CP)));
    w.ok(ALICE, &as_sub(algo(TRAILING, SELL, 0, 500, 5, RO)));
    let subs = w.s.algos(sub);
    assert_eq!(subs.len(), 2);
    w.bid(d, 0, 5);
    let c = w.ok(ALICE, &as_sub(plain(SELL, MARK, 5, LIMIT, IOC, 0)));
    assert_eq!(c.algo_cancels(), eleven(&subs));
    assert_eq!(w.s.algos(ALICE), vec![hers]);
}

/// The same account in two markets: only the market of the position that ended is touched.
#[test]
fn another_market_keeps_its_own() {
    let d = Dir(BUY);
    let mut s = Sim::new();
    let m2 = Market { market_id: 2, ..storage::load_market(&mut s.ctx, M).unwrap().unwrap() };
    crate::tests::save_live_market(&mut s.ctx, &m2).unwrap();
    storage::save_mark_price(&mut s.ctx, 2, MARK).unwrap();
    s.markets = vec![1, 2];
    let mut kept = Vec::new();
    for m in [1, 2] {
        s.m = m;
        s.ok(DAVE, &plain_in(m, SELL, MARK, 5, LIMIT, GTC, 0));
        s.take(ALICE, BUY, MARK, 5);
        for (kind, trigger, price, qty, flags) in [
            (STOP_MARKET, d.p(-600), 0, 0, CP),
            (TRAILING, 0, 500, 5, RO),
            (TRAILING, d.p(800), 500, 5, RO),
        ] {
            let mut call = placeAlgoOrderCall::abi_decode(&algo(
                kind, SELL, trigger, price, qty, flags,
            ))
            .unwrap();
            call.marketId = m;
            kept.push(s.ok(ALICE, &call.abi_encode()).id());
        }
    }
    s.m = 1;
    s.rest(DAVE, BUY, MARK, 5);
    let c = s.take(ALICE, SELL, MARK, 5);
    assert_eq!(c.algo_cancels(), eleven(&kept[..3]));
    s.m = 2;
    assert_eq!(s.algos(ALICE), kept[3..].to_vec());
    assert!(kept[3..].iter().all(|&id| s.algo(id).is_some()));
}

/// Liquidation and ADL clear the lists themselves, with their own reasons: no 11 for either side.
#[test]
fn liquidation_and_adl_keep_their_own_reasons() {
    for d in DIRS {
        let other = Dir(d.close());
        let mut w = W::wide();
        w.ok(ALICE, &setLeverageCall { marketId: M, leverage: 3 }.abi_encode());
        w.rest(ALICE, d.open(), MARK, 10);
        w.take(BOB, d.close(), MARK, 10);
        let a = [
            w.close_stop(ALICE, d, -4_800),
            w.waiting(ALICE, d, 900, 100, 5),
            w.fixed_stop(ALICE, d, -4_800, 5),
        ];
        let b = [
            w.close_tp(BOB, other, 4_800),
            w.active(BOB, other, 1_000, 5),
            w.fixed_stop(BOB, other, -4_800, 5),
        ];
        let c = w.tick(d.p(-2_200));
        assert_eq!((w.s.amount(ALICE), w.s.amount(BOB)), (0, 0), "ADL closed both");
        let mut want: Vec<(Id, u8)> = a.iter().map(|&id| (id, R_LIQUIDATION)).collect();
        want.extend(b.iter().map(|&id| (id, R_ADL)));
        let mut got = c.algo_cancels();
        got.sort();
        want.sort();
        assert_eq!(got, want);
    }
}

/// A trailing stop is not in the fixed index, but its record carries a price that can be a fixed
/// level's: its activation price, or the mark it activated at. BOB's `closePosition` orders at
/// exactly those prices and directions stay where they are when ALICE's stops go, and still fire.
#[test]
fn a_fixed_level_at_a_trailing_stops_price_is_left_alone() {
    for d in DIRS {
        let mut w = W::wide();
        w.open(d, ALICE, 10);
        w.open(d, BOB, 20);
        // Activated at $100, in the direction of a take-profit; then the mark falls below it.
        let active = w.active(ALICE, d, 1_000, 10);
        w.tick(d.p(-300));
        let at_mark = w.fixed_tp(BOB, d, 0, 5);
        let waiting = w.waiting(ALICE, d, 500, 100, 10);
        let at_price = w.close_tp(BOB, d, 500);
        w.bid(d, -300, 10);
        let c = w.take(ALICE, d.close(), d.p(-300), 10);
        assert_eq!(c.algo_cancels(), eleven(&[active, waiting]));
        assert_eq!(w.s.algos(BOB), vec![at_mark, at_price]);
        w.bid(d, -10, 30);
        assert_eq!(w.tick(MARK).triggered(), vec![at_mark]);
        w.bid(d, 490, 30);
        assert_eq!(w.tick(d.p(500)).triggered(), vec![at_price]);
        assert_eq!(w.s.amount(BOB), 0);
    }
}

/// The places a batch item frees by closing are free for the next item: 168 resting orders and 32
/// bound conditionals are 200; the first item closes the position, the second one rests.
#[test]
fn the_places_are_free_for_the_next_item_of_a_batch() {
    let d = Dir(BUY);
    let mut w = W::wide();
    w.open(d, ALICE, 5);
    for _ in 0..ALGO_CAP {
        w.close_stop(ALICE, d, -600);
    }
    for part in vec![item(BUY, d.p(-200), 1, GTC); OPEN_CAP - ALGO_CAP].chunks(64) {
        w.ok(ALICE, &batchPlaceOrdersCall { orders: part.to_vec() }.abi_encode());
    }
    assert_eq!(w.s.load(ALICE), (168, 32, 0));
    let more = item(BUY, d.p(-200), 1, GTC);
    w.refused(ALICE, &plain(BUY, d.p(-200), 1, LIMIT, GTC, 0), E_OPEN_CAP);
    w.bid(d, 0, 5);
    let orders = vec![item(SELL, MARK, 5, IOC), more];
    let c = w.ok(ALICE, &batchPlaceOrdersCall { orders }.abi_encode());
    assert_eq!(c.algo_cancels().len(), ALGO_CAP);
    assert_eq!(w.s.load(ALICE), (169, 0, 0));
}

/// A direct call that faults after its match has ended the position (the engine's test-only
/// failpoint) is reverted as a whole: the position, the lists, both indexes and the best marks are
/// what they were, and the same call then works.
#[test]
fn a_faulted_call_gives_everything_back() {
    let _lock = super::super::lock_tripwire_counter();
    for d in DIRS {
        let (mut w, m) = mixed(d);
        w.tick(d.p(200));
        w.bid(d, 0, 100);
        let before = (w.s.world(), w.s.algos(ALICE));
        let call = plain(d.close(), MARK, 100, LIMIT, IOC, 0);
        {
            let _allow = crate::call::allow_backstop();
            let _fault = crate::trading::post_flush_fault::arm(ALICE);
            assert!(w.s.raw(ALICE, &call).reverted);
        }
        assert!(take_logs(&mut w.s.ctx).is_empty());
        assert!((w.s.world(), w.s.algos(ALICE)) == before);
        // The model has not moved: every index, queue and peak is what it says.
        w.check(&[], false);
        assert_eq!(w.ok(ALICE, &call).algo_cancels(), eleven(&m.bound));
    }
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// §3 The budget and what it leaves behind
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// Accounts `0..lists.len()`, each holding 5 in direction `d` with two bound conditionals (which
/// kinds goes round) if the list has 2 places or more, else one, and fixed-quantity stops to the
/// list's length; then each offers its 5, in this order. Returns `(account, bound ids)`.
fn crowd5(w: &mut W, d: Dir, lists: &[usize]) -> Vec<(Address, Vec<Id>)> {
    let mut out = Vec::new();
    for (k, &n) in lists.iter().enumerate() {
        let u = extra(0xC000 + w.s.users.len() as u64);
        w.s.enroll(u);
        w.open(d, u, 5);
        let mut ids = Vec::new();
        for j in 0..n.min(2) {
            ids.push(match (k + j) % 4 {
                0 => w.close_stop(u, d, -600),
                1 => w.waiting(u, d, 900, 100, 5),
                2 => w.active(u, d, 1_000, 5),
                _ => w.close_tp(u, d, 950),
            });
        }
        w.stuff(u, d, n);
        out.push((u, ids));
    }
    for (u, _) in &out {
        w.rest(*u, d.close(), d.p(10), 5);
    }
    out
}

impl W {
    /// BOB takes everything the crowd offers.
    fn sweep_crowd(&mut self, d: Dir, n: usize) -> Call {
        let c = self.take(BOB, d.open(), d.p(10), 5 * n as u64);
        assert_eq!(c.filled(c.id()), 5 * n as u64);
        c
    }
}

/// 128 ids per match: a list that fits exactly is served, one that is one too long stops the pass,
/// and a shorter one behind it is not reached.
#[test]
fn the_budget_is_128_ids_and_stops_at_the_first_list_that_does_not_fit() {
    for d in DIRS {
        for (lists, served) in [
            (vec![32, 32, 32, 31, 1], 5),
            (vec![32, 32, 32, 31, 2, 1], 4),
            (vec![32, 32, 32, 32, 1], 4),
        ] {
            let mut w = W::wide();
            let crowd = crowd5(&mut w, d, &lists);
            let c = w.sweep_crowd(d, lists.len());
            let want: Vec<Id> =
                crowd[..served].iter().flat_map(|x| x.1.iter().copied()).collect();
            assert_eq!(c.algo_cancels(), eleven(&want), "{lists:?}");
            for (k, (u, ids)) in crowd.iter().enumerate() {
                assert_eq!(w.s.amount(*u), 0);
                let gone = if k < served { ids.len() } else { 0 };
                assert_eq!(w.s.algos(*u).len(), lists[k] - gone, "{lists:?}, account {k}");
            }
        }
    }
}

/// The taker is charged first: its 32 leave room for three makers of 32, and nothing for a list of
/// one. Accounts whose position does not end, and accounts without conditionals, cost nothing.
#[test]
fn the_taker_is_served_first_and_only_ended_positions_are_charged() {
    for d in DIRS {
        let other = Dir(d.close());
        let mut w = W::wide();
        // Met first, and free: DAVE only shrinks (with 32), CAROL has no conditional.
        w.open(d, DAVE, 6);
        let kept = w.close_stop(DAVE, d, -600);
        w.stuff(DAVE, d, 32);
        w.open(d, CAROL, 5);
        w.rest(DAVE, d.close(), d.p(0), 5);
        w.rest(CAROL, d.close(), d.p(0), 5);
        let crowd = crowd5(&mut w, d, &[32, 32, 32, 1]);
        // BOB's own position ends with the match.
        w.bid(d, -10, 30);
        w.take(BOB, d.close(), d.p(-10), 30);
        let own = [w.active(BOB, other, 1_000, 30), w.close_stop(BOB, other, -600)];
        w.stuff(BOB, other, 32);
        let c = w.sweep_crowd(d, 6);
        assert_eq!([BOB, CAROL, DAVE].map(|u| w.s.amount(u)), [0, 0, d.sign()]);
        let mut want = own.to_vec();
        want.extend(crowd[..3].iter().flat_map(|x| x.1.iter().copied()));
        assert_eq!(c.algo_cancels(), eleven(&want));
        assert!(w.s.algo(kept).is_some());
        assert!(w.missed.contains(&crowd[3].1[0]));
    }
}

/// `u` holds 5 in direction `d` and one missed conditional per kind: a match ended its earlier
/// position behind four lists of 32.
struct Left {
    w: W,
    u: Address,
    stop: Id,
    tp: Id,
    waiting: Id,
    active: Id,
    rearmed: Id,
}

fn left_behind(d: Dir) -> Left {
    let mut w = W::wide();
    // ALICE is the one left behind; her re-armed stop needs the marks for itself.
    w.open(d, ALICE, 100);
    let rearmed = w.arm(d, Kind::RearmedByTranche);
    let stop = w.close_stop(ALICE, d, -600);
    let tp = w.close_tp(ALICE, d, 1_600);
    let waiting = w.waiting(ALICE, d, 1_500, 100, 5);
    let active = w.active(ALICE, d, 1_000, 5);
    let crowd = crowd5(&mut w, d, &[32, 32, 32, 32]);
    w.rest(ALICE, d.close(), d.p(10), 70);
    let c = w.take(BOB, d.open(), d.p(10), 90);
    let served: Vec<Id> = crowd.iter().flat_map(|x| x.1.iter().copied()).collect();
    assert_eq!(c.algo_cancels(), eleven(&served));
    assert_eq!(w.s.amount(ALICE), 0);
    assert_eq!(w.s.algos(ALICE), vec![rearmed, stop, tp, waiting, active], "all five dead");
    for (u, _) in crowd {
        w.ok(u, &cancel_all());
    }
    w.open(d, ALICE, 20);
    Left { w, u: ALICE, stop, tp, waiting, active, rearmed }
}

/// What is left behind closes nothing, although the same position is open again, and it is spent
/// when its time comes: at its trigger (`AlgoOrderTriggered`, then 11, no order), a waiting stop at
/// its activation price (11 alone).
#[test]
fn what_the_budget_missed_is_spent_at_its_trigger_or_activation_price() {
    for d in DIRS {
        let Left { mut w, u, stop, tp, waiting, active, rearmed } = left_behind(d);
        w.bid(d, 1_300, 100);
        // Up: the take-profit and the activation price, in one push.
        let c = w.tick(d.p(1_600));
        assert_eq!(c.triggered(), vec![tp]);
        assert_eq!(c.algo_cancels(), eleven(&[tp, waiting]));
        assert!(w.activated.is_empty());
        // Down: 6 % below, all three others (the trail follows the 16 % best).
        let c = w.tick(d.p(-600));
        assert_eq!(c.triggered(), vec![rearmed, stop, active]);
        assert_eq!(c.algo_cancels(), eleven(&[rearmed, stop, active]));
        assert!(!c.evs.iter().any(|e| matches!(e, Ev::Placed { .. } | Ev::Trade { .. })));
        assert_eq!((w.s.amount(u), w.s.algos(u)), (20 * d.sign(), vec![]));
    }
}

/// Finding #63 with a dead order still in the level: a new `closePosition` at the same trigger is
/// accepted next to it, and at the trigger the old one is spent and the new closes the position.
#[test]
fn a_new_stop_works_next_to_a_dead_one_at_the_same_trigger() {
    for d in DIRS {
        let Left { mut w, u, stop, tp, .. } = left_behind(d);
        let new = w.close_stop(u, d, -600);
        let (new_tp, new_trail) = (w.close_tp(u, d, 1_600), w.active(u, d, 1_000, 20));
        assert!(w.s.algo(stop).is_some() && w.s.algo(tp).is_some());
        w.bid(d, -610, 20);
        let c = w.tick(d.p(-600));
        assert_eq!(c.filled(new), 20);
        assert_eq!(w.s.amount(u), 0);
        assert!(c.triggered().contains(&stop) && c.triggered().contains(&new));
        // The match that ended this position took everything else of the account with it, old and
        // new: the pass reads the generation, not the age.
        w.assert_gone(u, &[stop, tp, new, new_tp, new_trail]);
        assert!(w.s.algos(u).is_empty());
    }
}

/// … and the next match that ends a position of the account cancels all of them, in list order.
#[test]
fn what_the_budget_missed_goes_with_the_next_position() {
    for d in DIRS {
        for flips in [false, true] {
            let Left { mut w, u, stop, tp, waiting, active, rearmed } = left_behind(d);
            let new = w.waiting(u, d, 1_500, 100, 20);
            let qty = if flips { 25 } else { 20 };
            w.bid(d, 0, qty);
            let c = w.take(u, d.close(), MARK, qty);
            assert_eq!(c.algo_cancels(), eleven(&[rearmed, stop, tp, waiting, active, new]));
        }
    }
}

/// A dead one still lists and counts, blocks `setMarginType`, and goes by hand, one by one or with
/// `cancelAllOrders`.
#[test]
fn a_dead_one_counts_until_it_is_cancelled() {
    let d = Dir(BUY);
    let Left { mut w, u, stop, tp, waiting, active, rearmed } = left_behind(d);
    w.stuff(u, d, ALGO_CAP);
    w.refused(u, &algo(STOP_MARKET, SELL, d.p(-600), 0, 0, CP), E_PLACE_ALGO_CAP);
    for id in [waiting, active, rearmed] {
        let c = w.ok(u, &cancel_algo(id));
        assert_eq!(c.algo_cancels(), vec![(id, R_USER)]);
    }
    w.close_stop(u, d, -600);
    let c = w.ok(u, &cancel_all());
    assert!(c.algo_cancels().contains(&(stop, R_USER)) && c.algo_cancels().contains(&(tp, R_USER)));
    assert!(w.s.algos(u).is_empty() && w.missed.is_empty());

    let Left { mut w, u, .. } = left_behind(d);
    w.end(d, Way::Market);
    assert!(w.s.algos(u).is_empty());
    w.ok(u, &setMarginTypeCall { marketId: M, marginType: 0 }.abi_encode());
}

/// The budget is per match, not per call: two matches of one batch serve 128 each.
#[test]
fn each_match_has_its_own_budget() {
    let d = Dir(BUY);
    let mut w = W::wide();
    let lists = [32, 32, 32, 32];
    let first = crowd5(&mut w, d, &lists);
    let second = crowd5(&mut w, d, &lists);
    let orders = vec![item(BUY, d.p(10), 20, IOC); 2];
    let c = w.ok(BOB, &batchPlaceOrdersCall { orders }.abi_encode());
    let all: Vec<Id> =
        first.iter().chain(&second).flat_map(|x| x.1.iter().copied()).collect();
    assert_eq!(c.algo_cancels(), eleven(&all));
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// §4 The same tick: the three walks and what a fire takes from under them
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// The fixed walk. ALICE's `closePosition` stop fires first and closes the position; her others,
/// due in the same push, behind it in its level, alone in the next level and in a shared third one,
/// are cancelled and never fire. Her fixed-quantity stop fires and finds nothing (6), and BOB's
/// orders in the same levels fire as if hers had never been there.
#[test]
fn the_fixed_walk_passes_over_what_a_fire_cancelled() {
    for d in DIRS {
        let mut w = W::wide();
        w.open(d, ALICE, 10);
        w.open(d, BOB, 20);
        let first = w.close_stop(ALICE, d, -400);
        let same = w.close_stop(ALICE, d, -400);
        let bob = w.fixed_stop(BOB, d, -400, 5);
        let alone = w.close_stop(ALICE, d, -450);
        let third = w.close_stop(ALICE, d, -500);
        let plain_stop = w.fixed_stop(ALICE, d, -500, 10);
        let bob_too = w.close_stop(BOB, d, -500);
        let trail = w.active(ALICE, d, 100, 10);
        let bob_trail = w.active(BOB, d, 100, 5);
        let up = w.waiting(ALICE, d, 900, 100, 10);
        w.bid(d, -510, 40);
        let c = w.tick(d.p(-500));
        assert_eq!(c.triggered(), vec![first, bob, plain_stop, bob_too]);
        let mut want = eleven(&[same, alone, third, trail, up]);
        want.push((plain_stop, 6));
        want.push((bob_trail, R_POSITION_CLOSED));
        assert_eq!(c.algo_cancels(), want);
        assert_eq!((w.s.amount(ALICE), w.s.amount(BOB)), (0, 0));
        assert!(!w.deferred() && w.backlog.is_none());
        assert!(w.conds.is_empty());
    }
}

/// … and nobody is charged for them: ALICE's 31 cancelled ones lie between her fire and 29 others,
/// and the push still makes all 30 placing fires; three owners' 93 cancelled ones lie before 64
/// fires that place nothing, and all 64 are made. Nothing is deferred.
#[test]
fn a_cancelled_one_costs_no_fire() {
    let d = Dir(BUY);
    let mut w = W::wide();
    w.open(d, ALICE, 10);
    for _ in 0..ALGO_CAP {
        w.close_stop(ALICE, d, -500);
    }
    let mut others = Vec::new();
    for k in 0..PLACING as u64 - 1 {
        let u = extra(0x100 + k);
        w.s.enroll(u);
        w.open(d, u, 1);
        others.push(w.close_stop(u, d, -500));
    }
    w.bid(d, -510, 100);
    let c = w.tick(d.p(-500));
    assert_eq!((c.triggered().len(), c.triggered()[1..].to_vec()), (PLACING, others));
    assert_eq!(c.algo_cancels().len(), ALGO_CAP - 1);
    assert!(!w.deferred() && w.backlog.is_none());

    let mut w = W::wide();
    for u in [ALICE, BOB, CAROL] {
        w.open(d, u, 10);
        for _ in 0..ALGO_CAP {
            w.close_stop(u, d, -500);
        }
    }
    let mut idle = Vec::new();
    for k in 0..NOOP {
        let u = extra(0x200 + k as u64 / 32);
        if k % 32 == 0 {
            w.s.enroll(u);
        }
        idle.push(w.fixed_stop(u, d, -500, 1));
    }
    w.bid(d, -510, 100);
    let c = w.tick(d.p(-500));
    assert_eq!(c.triggered().len(), 3 + NOOP);
    assert_eq!(c.triggered()[3..], idle[..]);
    assert!(!w.deferred() && w.backlog.is_none());
}

/// The last fire the budget pays for cancels everything that is still due. No work is left, and
/// the push must not say there is: no deferred-work bit, no `SweepBacklog`. For the fixed walk and
/// for the trailing one; with one more account behind, the bit is set and the drain serves it.
#[test]
fn a_spent_budget_defers_only_what_is_still_there() {
    let d = Dir(BUY);
    for trailing in [false, true] {
        for behind in [false, true] {
            let mut w = W::wide();
            let place = |w: &mut W, u| {
                if trailing {
                    w.active(u, d, 500, 1)
                } else {
                    w.close_stop(u, d, -500)
                }
            };
            for k in 0..PLACING as u64 - 1 {
                let u = extra(0x100 + k);
                w.s.enroll(u);
                w.open(d, u, 1);
                place(&mut w, u);
            }
            w.open(d, ALICE, 1);
            let last = place(&mut w, ALICE);
            let hers = [place(&mut w, ALICE), place(&mut w, ALICE)];
            let far = w.close_stop(ALICE, d, -550);
            let bob = behind.then(|| {
                w.open(d, BOB, 1);
                place(&mut w, BOB)
            });
            w.bid(d, -610, 100);
            let c = w.tick(d.p(-500));
            assert_eq!(c.triggered().len(), PLACING);
            assert_eq!(c.triggered().last(), Some(&last));
            assert_eq!(c.algo_cancels(), eleven(&[hers[0], hers[1], far]));
            assert_eq!(w.deferred(), behind, "trailing: {trailing}");
            assert_eq!(w.backlog.is_some(), behind);
            let (more, c) = w.drain();
            assert!(!more);
            assert_eq!(c.triggered(), bob.into_iter().collect::<Vec<_>>());
        }
    }
}

/// The trailing walk. ALICE's first stop closes the position: her others in the same bucket and in
/// two other buckets, all due, are cancelled. BOB's and CAROL's behind them fire.
#[test]
fn the_trailing_walk_reads_its_queues_again() {
    for d in DIRS {
        let mut w = W::wide();
        for u in [ALICE, BOB, CAROL] {
            w.open(d, u, 10);
        }
        let first = w.active(ALICE, d, 100, 10);
        let second = w.active(ALICE, d, 100, 10);
        let bob = w.active(BOB, d, 100, 10);
        let third = w.active(ALICE, d, 100, 10);
        let front = w.active(ALICE, d, 200, 10);
        let carol = w.active(CAROL, d, 200, 10);
        let alone = w.active(ALICE, d, 300, 10);
        let not_due = w.active(ALICE, d, 1_000, 10);
        let up = w.waiting(ALICE, d, 900, 100, 10);
        w.bid(d, -510, 40);
        let c = w.tick(d.p(-500));
        assert_eq!(c.triggered(), vec![first, bob, carol]);
        assert_eq!(c.algo_cancels(), eleven(&[second, third, front, alone, not_due, up]));
        assert!(w.conds.is_empty() && !w.deferred());
        assert_eq!([ALICE, BOB, CAROL].map(|u| w.s.amount(u)), [0; 3]);
        assert!(w.blob(trail_dir_key(M, d.close())).is_empty());
    }
}

/// The same across the sides, which share one meta record. ALICE's trailing stop fires into BOB's
/// resting close, on the other side: his stops leave THEIR side's structure inside her side's walk.
/// One of them waits for an activation price this very push reached, next to CAROL's at the same
/// price: his is cancelled and does not activate, hers activates.
#[test]
fn a_fire_changes_the_other_side_under_the_walk() {
    for d in DIRS {
        let other = Dir(d.close());
        let mut w = W::wide();
        for u in [ALICE, DAVE] {
            w.open(d, u, 10);
        }
        w.open(other, BOB, 10);
        w.open(other, CAROL, 10);
        // Of BOB's: activated ones in a bucket of his own and in one shared with CAROL, a waiting
        // one that is due in this push and one that is not, a closePosition stop.
        let hers = w.active(CAROL, other, 700, 5);
        let his = [
            w.active(BOB, other, 700, 5),
            w.active(BOB, other, 800, 5),
            w.waiting(BOB, other, 500, 100, 5),
            w.waiting(BOB, other, 900, 100, 5),
            w.close_stop(BOB, other, -900),
        ];
        let carol = w.waiting(CAROL, other, 500, 100, 5);
        let fires = w.active(ALICE, d, 400, 10);
        let dave = w.active(DAVE, d, 400, 10);
        w.rest(BOB, d.open(), d.p(-510), 10);
        w.bid(d, -520, 10);
        let c = w.tick(d.p(-500));
        assert_eq!(c.triggered(), vec![fires, dave]);
        assert_eq!(c.algo_cancels(), eleven(&his));
        assert_eq!(w.activated.iter().map(|a| a.0).collect::<Vec<_>>(), vec![carol]);
        assert_eq!(w.s.algos(CAROL), vec![hers, carol]);
        assert!(!w.deferred());
        // CAROL's two still trail: 5 % down, 1 % back up for the new one, 7 % for the old one.
        w.rest(house(), d.close(), d.p(-300), 10);
        let c = w.tick(d.p(-390));
        assert_eq!((c.triggered(), c.filled(carol)), (vec![carol], 5));
    }
}

/// The same with nobody else on the other side: nothing in this push writes that side again after
/// the match has emptied it, so a copy of the meta written back would stay wrong, and name queues
/// that are gone. BOB's come from the directory, from the waiting prices, or from both; a second
/// fire on ALICE's side follows, or not; and every later push still works.
#[test]
fn a_fire_empties_the_other_side_under_the_walk() {
    for d in DIRS {
        let other = Dir(d.close());
        for (trails, waits) in [(true, false), (false, true), (true, true)] {
            for second in [false, true] {
                let mut w = W::wide();
                w.open(d, ALICE, 10);
                w.open(other, BOB, 10);
                let mut his = Vec::new();
                if trails {
                    his.push(w.active(BOB, other, 700, 5));
                    his.push(w.active(BOB, other, 900, 5));
                }
                if waits {
                    his.push(w.waiting(BOB, other, 500, 100, 5)); // reached by this push
                    his.push(w.waiting(BOB, other, 900, 100, 5));
                }
                let mut fires = vec![w.active(ALICE, d, 400, 10)];
                if second {
                    w.open(d, DAVE, 10);
                    fires.push(w.active(DAVE, d, 400, 10));
                }
                w.rest(BOB, d.open(), d.p(-510), 10);
                w.bid(d, -520, 10);
                let c = w.tick(d.p(-500));
                assert_eq!((c.triggered(), c.algo_cancels()), (fires, eleven(&his)));
                assert!(w.conds.is_empty() && w.activated.is_empty() && !w.deferred());
                for k in [-900, 900, 0] {
                    let c = w.tick(d.p(k));
                    assert!(c.triggered().is_empty() && c.algo_cancels().is_empty());
                }
            }
        }
    }
}

/// The activation walk. ALICE's take-profit closes the position in the push that reaches the
/// activation prices of her waiting stops: they are cancelled, not activated. BOB's between them,
/// at the same prices, activate.
#[test]
fn a_waiting_stop_of_a_position_that_just_ended_does_not_activate() {
    for d in DIRS {
        let mut w = W::wide();
        w.open(d, ALICE, 10);
        w.open(d, BOB, 10);
        let mut hers = vec![w.waiting(ALICE, d, 300, 100, 10)]; // alone at its price
        hers.push(w.waiting(ALICE, d, 500, 100, 10));
        let b1 = w.waiting(BOB, d, 500, 100, 10);
        hers.push(w.waiting(ALICE, d, 500, 200, 10));
        let b2 = w.waiting(BOB, d, 400, 100, 10);
        hers.push(w.waiting(ALICE, d, 400, 100, 10));
        hers.push(w.waiting(ALICE, d, 800, 100, 10)); // not reached
        let tp = w.close_tp(ALICE, d, 500);
        w.bid(d, 490, 10);
        let c = w.tick(d.p(500));
        assert_eq!((c.triggered(), c.algo_cancels()), (vec![tp], eleven(&hers)));
        let got: BTreeSet<Id> = w.activated.iter().map(|a| a.0).collect();
        assert_eq!(got, BTreeSet::from([b1, b2]));
        assert!(w.s.algos(ALICE).is_empty() && !w.deferred());
    }
}

/// … and they cost no activation: 93 cancelled ones lie before 64 others at one price, and all 64
/// activate in the same push.
#[test]
fn a_cancelled_one_costs_no_activation() {
    let d = Dir(BUY);
    let mut w = W::wide();
    for u in [ALICE, BOB, CAROL] {
        w.open(d, u, 10);
        w.close_tp(u, d, 500);
        for _ in 1..ALGO_CAP {
            w.waiting(u, d, 500, 100, 1);
        }
    }
    let mut others = Vec::new();
    for k in 0..ACTIVATIONS {
        let u = extra(0x200 + k as u64 / 32);
        if k % 32 == 0 {
            w.s.enroll(u);
            w.open(d, u, 10);
        }
        others.push(w.waiting(u, d, 500, 100, 1));
    }
    w.bid(d, 490, 30);
    let c = w.tick(d.p(500));
    assert_eq!((c.triggered().len(), c.algo_cancels().len()), (3, 3 * (ALGO_CAP - 1)));
    assert_eq!(w.activated.iter().map(|a| a.0).collect::<Vec<_>>(), others);
    assert!(!w.deferred() && w.backlog.is_none());
}

/// A stranger's fire, too: BOB's stop fills ALICE's resting close in the push in which her own
/// `closePosition` take-profit, one level further, is due.
#[test]
fn a_strangers_fire_takes_mine_from_the_next_level() {
    for d in DIRS {
        let other = Dir(d.close());
        let mut w = W::wide();
        w.open(d, ALICE, 10);
        w.open(other, BOB, 10);
        w.open(d, CAROL, 10);
        let bob = w.fixed_stop(BOB, other, -400, 10); // the same direction as her take-profit
        let hers = [
            w.close_tp(ALICE, d, 400),
            w.close_tp(ALICE, d, 450),
            w.close_tp(ALICE, d, 500),
            w.active(ALICE, d, 500, 10),
        ];
        let carol = w.close_tp(CAROL, d, 500);
        w.rest(ALICE, d.close(), d.p(390), 10);
        w.bid(d, 380, 10);
        let c = w.tick(d.p(500));
        assert_eq!(c.triggered(), vec![bob, carol]);
        assert_eq!(c.algo_cancels(), eleven(&hers));
        assert_eq!([ALICE, BOB, CAROL].map(|u| w.s.amount(u)), [0; 3]);
    }
}

/// The position ends inside `drainDeferredWork`: 30 other fires spend the push's budget, the drain
/// fires ALICE's stop and takes her others along.
#[test]
fn a_drain_ends_a_position_like_a_push() {
    let d = Dir(BUY);
    let mut w = W::wide();
    for k in 0..PLACING as u64 {
        let u = extra(0x100 + k);
        w.s.enroll(u);
        w.open(d, u, 1);
        w.close_stop(u, d, -400);
    }
    w.open(d, ALICE, 10);
    let hers = w.close_stop(ALICE, d, -500);
    let others = [
        w.close_stop(ALICE, d, -500),
        w.active(ALICE, d, 300, 10),
        w.active(ALICE, d, 1_000, 10),
        w.waiting(ALICE, d, 900, 100, 10),
        w.close_tp(ALICE, d, 900),
    ];
    w.bid(d, -510, 100);
    let c = w.tick(d.p(-500));
    assert_eq!((c.triggered().len(), c.algo_cancels()), (PLACING, vec![]));
    assert!(w.deferred());
    let (more, c) = w.drain();
    assert_eq!((more, c.triggered()), (false, vec![hers]));
    assert_eq!(c.algo_cancels(), eleven(&others));
}

/// A `closePosition` that closes in tranches keeps the others until its last one; that one takes
/// them along and is itself spent without an 11.
#[test]
fn the_last_tranche_takes_the_others() {
    for d in DIRS {
        let mut w = W::wide();
        w.open(d, ALICE, 100);
        w.set_max_quantity(40);
        let id = w.close_stop(ALICE, d, -100);
        let others = [
            w.close_stop(ALICE, d, -700),
            w.active(ALICE, d, 1_000, 10),
            w.waiting(ALICE, d, 900, 100, 10),
        ];
        for _ in 0..3 {
            w.bid(d, -110, 40);
        }
        let mut c = w.tick(d.p(-100));
        for left in [60, 20] {
            assert_eq!((c.filled(id), c.algo_cancels()), (40, vec![]));
            assert_eq!(w.s.amount(ALICE), left * d.sign());
            assert_eq!(w.s.algos(ALICE).len(), 4);
            c = w.drain().1;
        }
        assert_eq!((c.filled(id), c.algo_cancels()), (20, eleven(&others)));
        assert!(w.conds.is_empty());
    }
}

/// Re-armed and then dead in one push: the first fire closes a tranche and waits for the drain, the
/// second closes the rest. The first is cancelled with 11, not left for the drain, and nothing is
/// left to do. As a `closePosition` stop in the fixed walk and as a trailing stop in the other.
#[test]
fn a_re_armed_one_goes_with_the_position_in_the_same_push() {
    for d in DIRS {
        for trailing in [false, true] {
            let mut w = W::wide();
            w.open(d, ALICE, 100);
            let first = if trailing {
                w.active(ALICE, d, 100, 100)
            } else {
                w.close_stop(ALICE, d, -100)
            };
            let second = if trailing {
                w.active(ALICE, d, 200, 100)
            } else {
                w.fixed_stop(ALICE, d, -200, 40)
            };
            w.set_max_quantity(60);
            w.bid(d, -210, 60);
            w.bid(d, -210, 40);
            let c = w.tick(d.p(-200));
            assert_eq!(c.triggered(), vec![first, second]);
            assert_eq!((c.filled(first), c.filled(second)), (60, 40));
            assert_eq!(w.s.amount(ALICE), 0);
            assert_eq!(c.algo_cancels(), eleven(&[first]), "trailing: {trailing}");
            assert!(w.conds.is_empty());
            let (more, c) = w.drain();
            assert!(!more && c.triggered().is_empty());
        }
    }
}

/// The child faults after its match has closed the position and cancelled the others (the engine's
/// test-only failpoint). The whole fire is rolled back: position, lists, levels, both trailing
/// queues, their directory and meta. The ones that are due fire in turn (and fault), the ones that
/// are not stay armed, and they work later.
#[test]
fn a_faulted_fire_gives_everything_back() {
    let _lock = super::super::lock_tripwire_counter();
    let _allow = crate::sweep_skip::allow_sweep_skip();
    for d in DIRS {
        let mut w = W::wide();
        w.open(d, ALICE, 10);
        w.open(d, BOB, 10);
        let due = [w.close_stop(ALICE, d, -500), w.close_stop(ALICE, d, -500)];
        let trails = [w.active(ALICE, d, 300, 10), w.active(ALICE, d, 300, 10)];
        let bob = w.active(BOB, d, 300, 10);
        let kept = [
            w.active(ALICE, d, 1_000, 10),
            w.waiting(ALICE, d, 900, 100, 10),
            w.waiting(ALICE, d, 950, 100, 10),
            w.close_tp(ALICE, d, 900),
            w.close_stop(ALICE, d, -700),
        ];
        w.bid(d, -510, 100);
        let c = {
            let _fault = crate::trading::post_flush_fault::arm(ALICE);
            w.tick(d.p(-500))
        };
        assert_eq!(c.triggered(), vec![due[0], due[1], trails[0], trails[1], bob]);
        let faulted: Vec<(Id, u8)> =
            due.iter().chain(&trails).map(|&id| (id, R_FAULTED)).collect();
        assert_eq!(c.algo_cancels(), faulted);
        assert_eq!((w.s.amount(ALICE), w.s.amount(BOB)), (10 * d.sign(), 0));
        assert_eq!(w.s.algos(ALICE), kept);
        // The next fire goes through and takes the others.
        w.bid(d, 890, 10);
        let c = w.tick(d.p(900));
        assert_eq!(c.triggered(), vec![kept[3]]);
        assert_eq!(c.algo_cancels(), eleven(&[kept[0], kept[1], kept[2], kept[4]]));
    }
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// §5 Seeded random runs
// ═════════════════════════════════════════════════════════════════════════════════════════════

impl W {
    /// A call that may be refused, for one of `texts` only (`placeOrder`'s own market checks are
    /// always allowed). Counts what happened.
    fn try_call(&mut self, u: Address, input: &[u8], texts: &[&str]) -> Option<Call> {
        match self.attempt(u, input) {
            Ok(c) => Some(c),
            Err(text) => {
                assert!(
                    text.starts_with("placeOrder: ") || texts.contains(&text.as_str()),
                    "refused with `{text}`"
                );
                self.note(format!("refused: {text}"));
                None
            }
        }
    }

    /// A random conditional for `u`: bound kinds only with a position, on its closing side.
    fn random_conditional(&mut self, r: &mut Rng, u: Address) {
        let mark = self.s.mark() as i64;
        let held = self.s.amount(u);
        let side = if held == 0 { r.range(0, 1) as u8 } else { u8::from(held > 0) };
        let up = if r.one_in(3) { r.range(1, 6) * 100 } else { r.range(1, 60) * TICK as i64 };
        // Up or down from the mark, as the type wants it.
        let at = |favour: bool| {
            let rises = (side == SELL) == favour;
            (if rises { mark + up } else { mark - up }) as u64
        };
        let q = (r.range(1, 20) as u64).min(self.max_qty);
        let cb = [50, 100, 100, 200, 500][r.range(0, 4) as usize];
        let kinds = if held == 0 { 5 } else { 13 };
        let limit = |t: u64| if side == SELL { t - 20 } else { t + 20 };
        let input = match r.range(0, kinds) {
            0 | 1 => algo(STOP_MARKET, side, at(false), 0, q, RO),
            2 => algo(TAKE_PROFIT_MARKET, side, at(true), 0, q, RO),
            3 => algo(STOP, side, at(false), limit(at(false)), q, RO),
            4 | 5 => algo(TAKE_PROFIT, side, at(true), limit(at(true)), q, RO),
            6 | 7 => algo(STOP_MARKET, side, at(false), 0, 0, CP),
            8 => algo(TAKE_PROFIT_MARKET, side, at(true), 0, 0, CP),
            9 | 10 => algo(TRAILING, side, at(true), cb, q, RO),
            _ => algo(TRAILING, side, 0, cb, q, RO),
        };
        let (_, live, reserved) = self.s.load(u);
        if live + reserved >= ALGO_CAP {
            self.refused(u, &input, E_PLACE_ALGO_CAP);
            self.note("refused: 32 conditionals");
            return;
        }
        const RO_CAP: &str = "placeAlgoOrder: too many reduce-only orders (at most 10 resting per \
                              market); cancel one first";
        self.try_call(u, &input, &[RO_CAP]);
    }

    /// Everybody who holds the more common direction offers all of it (some offer more) at one
    /// price, and `taker` takes it: many positions end in one match.
    fn mass_close(&mut self, r: &mut Rng, users: &[Address], taker: Address) {
        let long = users.iter().filter(|u| self.amt(**u) > 0).count();
        let short = users.iter().filter(|u| self.amt(**u) < 0).count();
        let d = if long >= short { Dir(BUY) } else { Dir(SELL) };
        let mark = self.s.mark();
        let mut total = 0;
        for &u in users.iter().filter(|&&u| u != taker) {
            let held = self.amt(u) * d.sign();
            if held > 0 {
                let q = (held as u64 + if r.one_in(3) { 2 } else { 0 }).min(self.max_qty);
                if self.try_call(u, &plain(d.close(), mark, q, LIMIT, GTC, 0), &[]).is_some() {
                    total += q;
                }
            }
        }
        if total > 0 {
            let q = total.min(self.max_qty);
            self.try_call(taker, &plain(d.open(), mark, q, LIMIT, IOC, 0), &[]);
        }
    }

    /// `u` closes what it holds against the house: by market, reduce-only, or 3 too many.
    fn close_out(&mut self, r: &mut Rng, u: Address) {
        let held = self.amt(u);
        if held == 0 {
            return;
        }
        let side = u8::from(held > 0);
        let q = held.unsigned_abs();
        let q = (q + if r.one_in(3) { 3 } else { 0 }).min(self.max_qty);
        let mark = self.s.mark();
        self.try_call(house(), &plain(1 - side, mark, q, LIMIT, GTC, 0), &[]);
        let input = match r.range(0, 2) {
            0 => plain(side, 0, q, MKT, IOC, 0),
            1 => plain(side, 0, q, MKT, IOC, RO),
            _ => {
                let again = r.range(1, 9).min(self.max_qty as i64) as u64;
                let orders = vec![item(side, mark, q, IOC), item(1 - side, mark, again, IOC)];
                batchPlaceOrdersCall { orders }.abi_encode()
            }
        };
        self.try_call(u, &input, &[]);
    }
}

/// `steps` random calls by six accounts and the house. Everything [`W`] checks is checked after
/// each of them.
fn random_walk(seed: u64, steps: usize) -> W {
    let (mut w, mut r) = (W::wide(), Rng(0x9051_7104 ^ seed));
    let mut users = vec![ALICE, BOB, CAROL, DAVE];
    for k in 0..4 {
        let u = extra(0x500 + k);
        w.s.enroll(u);
        users.push(u);
    }
    w.ok(house(), &cancel_all());
    for u in [ALICE, CAROL] {
        w.ok(u, &setLeverageCall { marketId: M, leverage: 3 }.abi_encode());
    }
    if seed.is_multiple_of(2) {
        w.ok(BOB, &setMarginTypeCall { marketId: M, marginType: 0 }.abi_encode());
    }
    // Every second run is about the budget: long lists, many positions ending at once.
    let crowded = seed % 2 == 1;
    for _ in 0..steps {
        let u = r.pick(&users).unwrap();
        let mark = w.s.mark() as i64;
        let t = TICK as i64;
        let cap = w.max_qty as i64;
        match r.range(0, 99) {
            0..=9 => {
                let who = if r.one_in(3) { u } else { house() };
                let side = r.range(0, 1) as u8;
                let price = mark - Dir(side).sign() * t * r.range(0, 15);
                let q = r.range(1, 15).min(cap) as u64;
                w.try_call(who, &plain(side, price as u64, q, LIMIT, GTC, 0), &[]);
            }
            10..=17 => {
                let q = r.range(1, 20).min(cap) as u64;
                w.try_call(u, &plain(r.range(0, 1) as u8, 0, q, MKT, IOC, 0), &[]);
            }
            18..=24 => w.close_out(&mut r, u),
            25..=32 => {
                // A position for whoever has none; the crowd stands on one side.
                let d = Dir(if crowded { BUY } else { r.range(0, 1) as u8 });
                if w.amt(u) == 0 {
                    let q = r.range(3, 20).min(cap) as u64;
                    w.try_call(house(), &plain(d.close(), mark as u64, q, LIMIT, GTC, 0), &[]);
                    w.try_call(u, &plain(d.open(), mark as u64, q, LIMIT, IOC, 0), &[]);
                }
            }
            33..=54 => w.random_conditional(&mut r, u),
            55..=58 => {
                let mut e = random_entry(&mut w.s, &mut r, 20);
                e.qty = e.qty.min(w.max_qty);
                match predicted(&mut w.s, u, e) {
                    Some(text) => w.refused(u, &e.call(), &text),
                    None => {
                        w.try_call(u, &e.call(), &[]);
                    }
                }
            }
            59..=62 => {
                let ids = w.s.algos(u);
                if let Some(id) = r.pick(&ids) {
                    w.ok(u, &cancel_algo(id));
                }
            }
            63 => {
                w.ok(u, &cancel_all());
            }
            64 | 65 if crowded => {
                // Everybody long, with something bound, and stops that never fire: they fill the
                // lists the budget is charged for. Then most of them close in one match.
                for &u in &users {
                    let (price, more) = (mark as u64, 5 - w.amt(u));
                    if more > 0 {
                        w.ok(house(), &cancel_all());
                        let q = more as u64;
                        w.try_call(house(), &plain(SELL, price, q, LIMIT, GTC, 0), &[]);
                        w.try_call(u, &plain(BUY, price, q, LIMIT, IOC, 0), &[]);
                    }
                    for _ in 0..2 {
                        w.random_conditional(&mut r, u);
                    }
                    let n = r.range(20, 32) as usize;
                    while {
                        let (_, live, reserved) = w.s.load(u);
                        live + reserved < n
                    } {
                        let side = r.range(0, 1) as u8;
                        let far = if side == SELL { 1_000 } else { 60_000 };
                        w.cond(u, &algo(STOP_MARKET, side, far, 0, 1, RO));
                    }
                }
                w.mass_close(&mut r, &users, house());
            }
            64..=71 => {
                let taker = if r.one_in(2) { house() } else { u };
                w.mass_close(&mut r, &users, taker);
            }
            72..=74 => {
                // Back and forth: what was placed under the high limit fires in tranches later.
                let low = w.max_qty < 1_000_000;
                let q = if low { 1_000_000 } else { r.range(2, 6) as u64 };
                w.set_max_quantity(q);
            }
            75 if r.one_in(2) => {
                let side = Dir(r.range(0, 1) as u8);
                let price = (mark - side.sign() * t * 2) as u64;
                for part in vec![item(side.open(), price, 1, GTC); 70].chunks(64) {
                    let orders = part.to_vec();
                    w.ok(house(), &batchPlaceOrdersCall { orders }.abi_encode());
                }
            }
            75 | 76 => {
                w.ok(house(), &cancel_all());
            }
            _ => {
                let swing = if r.one_in(6) { 15 } else { 3 };
                let index = mark + mark * r.range(-swing, swing) / 100;
                let index = index.clamp(5_000, 20_000) / t * t;
                // Somebody for the fires to trade with: the house on both sides of the new mark, in
                // front of it an account that closes there.
                if !r.one_in(4) {
                    for side in [BUY, SELL] {
                        let price = (index - Dir(side).sign() * 2 * t) as u64;
                        for _ in 0..4 {
                            let q = 15.min(cap) as u64;
                            w.try_call(house(), &plain(side, price, q, LIMIT, GTC, 0), &[]);
                        }
                    }
                }
                let held = w.amt(u);
                if held != 0 && r.one_in(2) {
                    let side = u8::from(held > 0);
                    let price = (index - Dir(side).sign() * t) as u64;
                    let q = held.abs().min(cap) as u64;
                    w.try_call(u, &plain(side, price, q, LIMIT, GTC, 0), &[]);
                }
                w.tick(index as u64);
                // Two times in three a keeper drains to the end; else the work waits for the next
                // push, under a moved mark.
                if !r.one_in(3) {
                    for _ in 0..20 {
                        if !w.deferred() {
                            break;
                        }
                        let (_, c) = w.drain();
                        if c.triggered().is_empty() {
                            break; // what is left waits for a counterparty
                        }
                    }
                }
            }
        }
        if w.s.load(house()).0 > 120 {
            w.ok(house(), &cancel_all());
        }
    }
    // Everybody leaves: nothing may be left in any index.
    for u in users.into_iter().chain([house()]) {
        w.ok(u, &cancel_all());
    }
    assert!(w.conds.is_empty() && w.missed.is_empty() && w.s.open.is_empty());
    for side in [BUY, SELL] {
        assert!(w.blob(trail_dir_key(M, side)).is_empty());
        assert!(w.blob(trail_pending_prices_key(M, side)).is_empty());
    }
    w
}

/// 8 runs of 350 calls (`POSEND_FUZZ_SEEDS`, `POSEND_FUZZ_STEPS`, `POSEND_FUZZ_FROM` for more). The
/// coverage floor says that they reach every kind, on both sides of a match, in an order and in a
/// fire, with the budget running out.
#[test]
fn random_runs_obey_the_rule() {
    let var = |name: &str, default| {
        std::env::var(name).ok().map_or(default, |v| v.parse::<u64>().unwrap())
    };
    let (from, seeds) = (var("POSEND_FUZZ_FROM", 0), var("POSEND_FUZZ_SEEDS", 8));
    let steps = var("POSEND_FUZZ_STEPS", 350) as usize;
    let seen = merged((from..from + seeds).map(|seed| {
        let w = random_walk(seed, steps);
        w.seen
    }));
    println!("{seen:#?}");
    if (from, seeds, steps) != (0, 8, 350) {
        return; // the floor below is for the default runs
    }
    for kind in ["leg", "closePosition", "trailing, waiting", "trailing, activated"] {
        for how in ["of the taker, an order", "of the maker, an order", "of the taker, a fire"] {
            let what = format!("11: {kind} {how}");
            assert!(seen.contains_key(&what), "never happened: {what}\n{seen:#?}");
        }
    }
    for what in [
        "missed by the budget",
        "missed, then cancelled with a later position",
        "spent at its trigger: closePosition",
        "spent at its trigger: trailing, activated",
        "spent at its activation price",
        "re-armed: closePosition",
        "re-armed: trailing, re-armed",
    ] {
        assert!(seen.contains_key(what), "never happened: {what}\n{seen:#?}");
    }
    assert!(seen.keys().any(|k| k.ends_with("of the maker, a fire")), "{seen:#?}");
}

/// The same calls give the same rows in the same order: what two nodes need.
#[test]
fn the_same_random_run_twice_is_identical() {
    for seed in [1, 2] {
        let (mut a, mut b) = (random_walk(seed, 200), random_walk(seed, 200));
        assert!(a.log == b.log && a.s.world() == b.s.world(), "seed {seed}");
    }
}
