//! **A position that ends takes the conditional orders bound to it along** (v47,
//! `docs/perpdex-v47-attached-tpsl-spec.md` §7, `algo::cancel_dead_conditionals`): a closePosition
//! order and a trailing stop, in every state either can be in. (The third kind, the leg of an
//! entry's TP/SL, has its own suites, `trading::tests::attached_tpsl*`; here it only appears beside
//! the others.)
//!
//! It lives under the trailing tests for [`check_structure`]: after EVERY successful call here
//! ([`Sim::check`]) the trailing structure satisfies all its invariants, the fixed trigger index
//! holds exactly the other conditionals, every listed id has a record and the reverse, and no order
//! bound to an ended position is listed — except those a test expects past a match's budget.
//!
//! Every call goes through the full call shell on an [`InMemoryHost`]; only the budget tests of the
//! three walks call them directly, to read what they charged.

use super::*;
use crate::interface::IPerpDex::{
    batchPlaceOrdersCall, cancelAllOrdersCall, placeOrderCall, placeOrderSignedCall,
    placeOrderWithTpslCall, registerApiKeyCall, setMarginTypeCall, AccountBalanceChanged,
    PlaceItem, PositionChanged, SweepBacklog, Trade,
};
use crate::run_perp_dex_call;
use crate::trading::algo::{run_trigger_sweep, TriggerBudgets, MAX_ALGO_ORDERS_PER_MARKET};
use ed25519_dalek::{Signer, SigningKey};
use primitives::U256;

const MARK: u64 = MARK0;
/// The position under test, in contracts.
const HELD: i64 = 100;

const CAROL: usize = 2;
const DAVE: usize = 3;
const ERIN: usize = 4;

const STOP: u8 = AlgoOrderType::Stop as u8;
const STOP_MARKET: u8 = AlgoOrderType::StopMarket as u8;
const TAKE_PROFIT_MARKET: u8 = AlgoOrderType::TakeProfitMarket as u8;

const USER: u8 = CancelReason::User as u8;
const CLOSED: u8 = CancelReason::PositionClosed as u8;
const FAULTED: u8 = CancelReason::TriggerFaulted as u8;

// ── Directions, kinds, ends ───────────────────────────────────────────────────────────────────

/// The direction of the position under test; every price is mirrored around the mark by it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Dir {
    Long,
    Short,
}

const DIRS: [Dir; 2] = [Dir::Long, Dir::Short];

impl Dir {
    fn sign(self) -> i64 {
        match self {
            Dir::Long => 1,
            Dir::Short => -1,
        }
    }
    fn close(self) -> Side {
        match self {
            Dir::Long => Side::Sell,
            Dir::Short => Side::Buy,
        }
    }
    fn open(self) -> Side {
        self.close().opposite()
    }
    /// The price `k` away from the mark in the position's favour.
    fn p(self, k: i64) -> u64 {
        (MARK as i64 + self.sign() * k) as u64
    }
}

/// Every kind of position-bound conditional, in every state it can be listed in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// closePosition STOP_MARKET, trigger p(−1000).
    CloseStop,
    /// closePosition TAKE_PROFIT_MARKET, trigger p(+1000).
    CloseProfit,
    /// closePosition STOP_MARKET between two `maxQuantity` tranches, trigger p(−200).
    CloseTranche,
    /// Trailing, waiting for its activation price p(+800).
    Waiting,
    /// Trailing, activated at the mark; 5 %, so its stop is p(−1000).
    Trailing,
    /// Trailing, re-armed by the maker-touch cap (Q1) as a fixed stop at p(−200).
    TrailingCapped,
    /// Trailing, re-armed between two `maxQuantity` tranches (Q3) as a fixed stop at p(−200).
    TrailingTranche,
}

const KINDS: [Kind; 7] = [
    Kind::CloseTranche,
    Kind::TrailingTranche,
    Kind::TrailingCapped,
    Kind::CloseStop,
    Kind::CloseProfit,
    Kind::Waiting,
    Kind::Trailing,
];

/// Every way a position ends in a match.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum End {
    /// The owner's own order closes it.
    Taker,
    /// … or closes it and opens the other way.
    TakerFlip,
    /// The owner's resting order is hit in somebody else's call.
    Maker,
    MakerFlip,
    /// Another conditional of the owner's fires, in an oracle push.
    OwnFire,
    /// Somebody else's conditional fires and hits the owner's resting order, in an oracle push.
    OthersFire,
    /// The first item of a batch closes it; the second opens it again, the same way.
    Batch,
    /// A signed order, relayed by another account.
    Signed,
}

const ENDS: [End; 8] = [
    End::Taker,
    End::TakerFlip,
    End::Maker,
    End::MakerFlip,
    End::OwnFire,
    End::OthersFire,
    End::Batch,
    End::Signed,
];

// ── Reading a call ────────────────────────────────────────────────────────────────────────────

fn all<E: SolEvent>(logs: &[Log]) -> Vec<E> {
    logs.iter().filter_map(ev::<E>).collect()
}

/// `(algoId, reason)` of every `AlgoOrderCancelled`.
fn cancels(logs: &[Log]) -> Vec<(Id, u8)> {
    all::<AlgoOrderCancelled>(logs).into_iter().map(|e| (e.algoId.0, e.reason)).collect()
}

/// [`cancels`] when every one of `ids` ended with its position, in this order.
fn closed(ids: &[Id]) -> Vec<(Id, u8)> {
    ids.iter().map(|&id| (id, CLOSED)).collect()
}

fn triggered(logs: &[Log]) -> Vec<Id> {
    all::<AlgoOrderTriggered>(logs).into_iter().map(|e| e.algoId.0).collect()
}

fn activated(logs: &[Log]) -> Vec<Id> {
    all::<AlgoOrderActivated>(logs).into_iter().map(|e| e.algoId.0).collect()
}

fn traded(logs: &[Log]) -> u64 {
    all::<Trade>(logs).iter().map(|t| t.quantity).sum()
}

/// Does any event of the call name `id`?
fn names(logs: &[Log], id: &Id) -> bool {
    logs.iter().any(|l| l.data.topics().iter().any(|t| t.0 == *id))
}

// ── The simulation ────────────────────────────────────────────────────────────────────────────

struct Sim {
    h: InMemoryHost,
    users: Vec<Address>,
    seq: u64,
    /// Every conditional id an event ever named.
    ids: BTreeSet<Id>,
    /// Orders bound to an ended position that a match had no budget left for: the only dead ones
    /// that may be listed. An id leaves this set with its record.
    missed: BTreeSet<Id>,
}

/// What one direct pass of the three walks did, and what it left of their budgets.
struct Swept {
    logs: Vec<Log>,
    left: TriggerBudgets,
    cap: u32,
    /// Did the fixed walk, the trailing fire walk, the activation walk defer?
    deferred: [bool; 3],
}

impl Sim {
    /// [`base_market`] at [`MARK`]: tick 5, no band, no fee, no funding. Five funded accounts.
    fn new() -> Self {
        let h = new_host(MARK);
        let mut s =
            Sim { h, users: Vec::new(), seq: 0, ids: BTreeSet::new(), missed: BTreeSet::new() };
        for k in 0..5 {
            s.enroll(k);
        }
        s
    }

    fn enroll(&mut self, k: usize) -> Address {
        let u = user(k);
        storage::save_account(
            &mut self.h,
            u,
            UserAccount { perp_wallet_balance: 1_000_000_000_000_000, ..UserAccount::default() },
            AccountUpdateReason::Adjustment,
        )
        .unwrap();
        self.users.push(u);
        u
    }

    /// Gives account `k` a position off the book, at 1x.
    fn hold(&mut self, k: usize, amount: i64) -> Address {
        let u = user(k);
        seed_position(&mut self.h, u, amount, MARK);
        let mut p = storage::load_position(&mut self.h, u, MKT).unwrap();
        p.leverage = 1;
        storage::save_position_leverage_only(&mut self.h, u, MKT, p).unwrap();
        u
    }

    fn amount(&mut self, u: Address) -> i64 {
        storage::load_position(&mut self.h, u, MKT).unwrap().amount
    }

    fn record(&mut self, id: &Id) -> Option<Order> {
        storage::load_order(&mut self.h, id).unwrap()
    }

    /// `u`'s conditional orders, in its list's order.
    fn live(&mut self, u: Address) -> Vec<Id> {
        storage::load_user_algo_orders(&mut self.h, u, MKT).unwrap()
    }

    fn set_max_quantity(&mut self, q: u64) {
        let mut m = (*market(&mut self.h)).clone();
        m.max_quantity = q;
        storage::save_market(&mut self.h, &m).unwrap();
    }

    // ── Calls ────────────────────────────────────────────────────────────────────────────────

    /// A call that may be refused: its return data and logs, or the reason. Checked either way.
    fn send(&mut self, caller: Address, input: &[u8]) -> Result<(Vec<u8>, Vec<Log>), String> {
        use alloy_sol_types::SolError as _;
        let from = self.h.logs.len();
        let out =
            run_perp_dex_call(input, 30_000_000, caller, U256::ZERO, false, &mut self.h).unwrap();
        let logs = self.h.logs[from..].to_vec();
        self.book(&logs);
        if out.reverted {
            assert!(logs.is_empty(), "a refused call logged");
            return Err(alloy_sol_types::Revert::abi_decode(&out.bytes).unwrap().reason);
        }
        Ok((out.bytes.to_vec(), logs))
    }

    fn ok(&mut self, caller: Address, input: &[u8]) -> (Vec<u8>, Vec<Log>) {
        self.send(caller, input).unwrap_or_else(|why| panic!("refused: {why}"))
    }

    /// Books the ids a pass named and what became of the missed ones, then checks the state.
    fn book(&mut self, logs: &[Log]) {
        self.ids.extend(all::<AlgoOrderPlaced>(logs).iter().map(|e| e.algoId.0));
        for id in self.missed.clone() {
            if self.record(&id).is_none() {
                self.missed.remove(&id);
            }
        }
        self.check();
    }

    fn algo_call(kind: u8, side: Side, trigger: u64, price: u64, qty: u64, flags: u8) -> Vec<u8> {
        placeAlgoOrderCall {
            algoType: 0,
            marketId: MKT,
            side: side as u8,
            orderType: kind,
            triggerPrice: trigger,
            price,
            quantity: qty,
            tif: 0,
            workingType: 0,
            clientAlgoId: FixedBytes::default(),
            flags,
        }
        .abi_encode()
    }

    fn algo(&mut self, u: Address, kind: u8, side: Side, trigger: u64, qty: u64, flags: u8) -> Id {
        let (ret, _) = self.ok(u, &Self::algo_call(kind, side, trigger, 0, qty, flags));
        ret[..32].try_into().unwrap()
    }

    /// A closePosition STOP_MARKET.
    fn close_stop(&mut self, u: Address, side: Side, trigger: u64) -> Id {
        self.algo(u, STOP_MARKET, side, trigger, 0, CP)
    }

    /// A fixed-quantity reduce-only STOP_MARKET: bound to no position.
    fn fixed_stop(&mut self, u: Address, side: Side, trigger: u64, qty: u64) -> Id {
        self.algo(u, STOP_MARKET, side, trigger, qty, RO)
    }

    fn trail(&mut self, u: Address, side: Side, activation: u64, cb: u16, qty: u64) -> Id {
        let (ret, _) = self.ok(u, &trailing_call(side, activation, cb as u64, qty, RO));
        ret[..32].try_into().unwrap()
    }

    fn order_call(side: Side, price: u64, qty: u64, tif: u8) -> Vec<u8> {
        placeOrderCall {
            marketId: MKT,
            side: side as u8,
            price,
            quantity: qty,
            orderType: 0,
            tif,
            clientOrderId: FixedBytes::default(),
            flags: 0,
        }
        .abi_encode()
    }

    /// A GTC limit that must rest untouched.
    fn rest(&mut self, u: Address, side: Side, price: u64, qty: u64) {
        let (_, logs) = self.ok(u, &Self::order_call(side, price, qty, 0));
        assert_eq!(traded(&logs), 0, "a resting order traded");
    }

    /// An IOC limit that must fill in full.
    fn take(&mut self, u: Address, side: Side, price: u64, qty: u64) -> Vec<Log> {
        let (_, logs) = self.ok(u, &Self::order_call(side, price, qty, 1));
        assert_eq!(traded(&logs), qty, "the book did not fill the order");
        logs
    }

    /// `u` trades `qty` with BOB at the mark price, as the taker.
    fn trade(&mut self, u: Address, side: Side, qty: u64) -> Vec<Log> {
        self.rest(user(BOB), side.opposite(), MARK, qty);
        self.take(u, side, MARK, qty)
    }

    /// The oracle publishes `index`, one interval on; the mark is exactly the index.
    fn tick(&mut self, index: u64) -> Vec<Log> {
        storage::save_last_traded_price(&mut self.h, MKT, 0).unwrap();
        self.seq += 15;
        self.h.now = self.h.now.max(self.seq);
        let push =
            updateIndexPriceCall { marketId: MKT, indexPrice: index, timestamp: self.seq };
        let (_, logs) = self.ok(ADMIN, &push.abi_encode());
        assert_eq!(market(&mut self.h).mark_price, index, "fixture: the mark is the index");
        logs
    }

    fn drain(&mut self) -> (bool, Vec<Log>) {
        let input = drainDeferredWorkCall { marketId: MKT }.abi_encode();
        let (ret, logs) = self.ok(user(ERIN), &input);
        (drainDeferredWorkCall::abi_decode_returns(&ret).unwrap(), logs)
    }

    /// The trailing step 1 and the three walks at `mark`, called directly on these budgets.
    fn sweep(&mut self, mark: u64, placing: u32, noop: u32, cap: u32) -> Swept {
        self.seq += 15;
        set_mark(&mut self.h, self.seq, mark);
        on_mark(&mut self.h, MKT, self.seq, mark).unwrap();
        let m = market(&mut self.h);
        let from = self.h.logs.len();
        let mut left = TriggerBudgets { placing, noop };
        let mut cap = cap;
        let deferred = [
            run_trigger_sweep(&mut self.h, MKT, &m, mark, &mut left).unwrap(),
            run_fire_sweep(&mut self.h, MKT, &m, mark, &mut left).unwrap(),
            run_activation_sweep(&mut self.h, MKT, &m, self.seq, mark, &mut cap).unwrap(),
        ];
        let logs = self.h.logs[from..].to_vec();
        self.book(&logs);
        Swept { logs, left, cap, deferred }
    }

    // ── What holds after every call ──────────────────────────────────────────────────────────

    fn check(&mut self) {
        let w = check_structure(&mut self.h);
        let mut linked: BTreeSet<Id> = BTreeSet::new();
        for side in 0..2 {
            linked.extend(w.active[side].keys().chain(w.pending[side].keys()));
        }
        let mut levels: BTreeMap<(bool, u64), BTreeSet<Id>> = BTreeMap::new();
        let (mut listed, mut dead) = (BTreeSet::new(), BTreeSet::new());
        for u in self.users.clone() {
            let life = storage::load_position(&mut self.h, u, MKT).unwrap().generation;
            for id in self.live(u) {
                let o = self.record(&id).expect("a listed conditional without a record");
                assert_eq!((Address::from(o.owner), o.market_id), (u, MKT));
                assert_ne!(o.trigger_price, 0, "an ordinary order in the conditional list");
                assert!(listed.insert(id), "listed twice");
                if o.is_position_bound() && o.position_generation != life {
                    dead.insert(id);
                }
                if !linked.remove(&id) {
                    levels.entry((o.trigger_up, o.trigger_price)).or_default().insert(id);
                }
            }
        }
        assert!(linked.is_empty(), "the trailing structure holds an order nobody lists");
        for up in [true, false] {
            let mut want: Vec<u64> = levels.keys().filter(|k| k.0 == up).map(|k| k.1).collect();
            let got = if up {
                storage::load_algo_up_prices(&mut self.h, MKT).unwrap()
            } else {
                want.reverse();
                storage::load_algo_down_prices(&mut self.h, MKT).unwrap()
            };
            assert_eq!(got, want, "the fixed index's prices (up: {up})");
            for price in got {
                let ids = storage::load_algo_level(&mut self.h, MKT, up, price).unwrap();
                assert_eq!(ids.len(), levels[&(up, price)].len());
                assert_eq!(ids.into_iter().collect::<BTreeSet<_>>(), levels[&(up, price)]);
            }
        }
        let rows = stored(&self.h)
            .keys()
            .filter(|k| k.0.starts_with(b"aupl") || k.0.starts_with(b"adnl"))
            .count();
        assert_eq!(rows, levels.len(), "a trigger level that no price names");
        for id in self.ids.clone() {
            let armed = self.record(&id).is_some_and(|o| o.trigger_price != 0);
            assert_eq!(armed, listed.contains(&id), "a conditional outside its owner's list");
        }
        assert_eq!(dead, self.missed, "conditionals that outlived their position");
    }

    // ── Setting up ───────────────────────────────────────────────────────────────────────────

    /// Arms one `kind` for `u`, who holds [`HELD`] in direction `d`, and brings the mark back.
    fn arm(&mut self, d: Dir, u: Address, kind: Kind) -> Id {
        let bob = user(BOB);
        let id = match kind {
            Kind::CloseStop => self.close_stop(u, d.close(), d.p(-1000)),
            Kind::CloseProfit => {
                self.algo(u, TAKE_PROFIT_MARKET, d.close(), d.p(1000), 0, CP)
            }
            Kind::Waiting => self.trail(u, d.close(), d.p(800), 100, 10),
            Kind::Trailing => self.trail(u, d.close(), 0, 500, 10),
            Kind::CloseTranche | Kind::TrailingTranche => {
                let id = if kind == Kind::CloseTranche {
                    self.close_stop(u, d.close(), d.p(-200))
                } else {
                    self.trail(u, d.close(), 0, 100, 50)
                };
                self.set_max_quantity(40);
                self.rest(bob, d.open(), d.p(-200), 40);
                let logs = self.tick(d.p(-200));
                assert_eq!((triggered(&logs), traded(&logs)), (vec![id], 40));
                self.set_max_quantity(1_000_000);
                self.tick(MARK);
                id
            }
            Kind::TrailingCapped => {
                let id = self.trail(u, d.close(), 0, 100, 80);
                for _ in 0..65 {
                    self.rest(bob, d.open(), d.p(-200), 1);
                }
                let logs = self.tick(d.p(-200));
                assert_eq!((triggered(&logs), traded(&logs)), (vec![id], 64));
                self.ok(bob, &cancelAllOrdersCall { marketId: MKT }.abi_encode());
                self.tick(MARK);
                id
            }
        };
        self.assert_state(kind, &id);
        id
    }

    /// Arms one of every kind for account `k`, in [`KINDS`]' order. The three re-armed ones share
    /// one tick: 70 each for the tranches, 64 single lots for the touch cap.
    fn arm_all(&mut self, d: Dir, k: usize) -> (Address, Vec<Id>) {
        let (u, bob) = (self.hold(k, 3 * HELD * d.sign()), user(BOB));
        let mut ids = vec![self.close_stop(u, d.close(), d.p(-200))];
        ids.extend([(); 2].map(|()| self.trail(u, d.close(), 0, 100, 90)));
        self.set_max_quantity(70);
        for qty in [70, 70].into_iter().chain([1; 65]) {
            self.rest(bob, d.open(), d.p(-200), qty);
        }
        let logs = self.tick(d.p(-200));
        assert_eq!((triggered(&logs), traded(&logs)), (ids.clone(), 70 + 70 + 64));
        self.set_max_quantity(1_000_000);
        self.ok(bob, &cancelAllOrdersCall { marketId: MKT }.abi_encode());
        self.tick(MARK);
        ids.extend(KINDS[3..].iter().map(|&kind| self.arm(d, u, kind)));
        for (&kind, id) in KINDS.iter().zip(&ids) {
            self.assert_state(kind, id);
        }
        assert_eq!(self.live(u), ids);
        (u, ids)
    }

    /// Is the order where its state says: linked and waiting, linked and trailing, or in no queue?
    fn assert_state(&mut self, kind: Kind, id: &Id) {
        let linked = load_link(&mut self.h, id).unwrap().map(|l| l.active);
        let want = match kind {
            Kind::Waiting => Some(false),
            Kind::Trailing => Some(true),
            _ => None,
        };
        assert_eq!(linked, want, "{kind:?}");
        let o = self.record(id).unwrap();
        let trails = matches!(
            kind,
            Kind::Waiting | Kind::Trailing | Kind::TrailingCapped | Kind::TrailingTranche
        );
        assert_eq!((o.is_trailing(), o.close_position), (trails, !trails), "{kind:?}");
    }

    /// Ends the position of `u` (direction `d`) as `how` says; returns the logs of the one call
    /// that did it, and the position it left.
    fn end(&mut self, d: Dir, u: Address, how: End) -> (Vec<Log>, i64) {
        let q = self.amount(u).unsigned_abs();
        let (bob, carol, dave) = (user(BOB), user(CAROL), user(DAVE));
        let (close, open) = (d.close(), d.open());
        let flipped = -7 * d.sign();
        let (logs, left) = match how {
            End::Taker => (self.trade(u, close, q), 0),
            End::TakerFlip => (self.trade(u, close, q + 7), flipped),
            End::Maker => {
                self.rest(u, close, MARK, q);
                (self.take(carol, open, MARK, q), 0)
            }
            End::MakerFlip => {
                self.rest(u, close, MARK, q + 7);
                (self.take(carol, open, MARK, q + 7), flipped)
            }
            End::OwnFire => {
                let own = self.algo(u, TAKE_PROFIT_MARKET, close, d.p(600), q, RO);
                self.rest(bob, open, d.p(600), q);
                let logs = self.tick(d.p(600));
                assert_eq!(triggered(&logs), vec![own]);
                (logs, 0)
            }
            End::OthersFire => {
                self.hold(DAVE, -d.sign() * q as i64);
                let his = self.fixed_stop(dave, open, d.p(600), q);
                self.rest(u, close, d.p(600), q);
                let logs = self.tick(d.p(600));
                assert_eq!(triggered(&logs), vec![his]);
                (logs, 0)
            }
            End::Batch => {
                self.rest(bob, open, MARK, q);
                self.rest(bob, close, d.p(5), q);
                let item = |side: Side, price: u64| PlaceItem {
                    marketId: MKT,
                    side: side as u8,
                    price,
                    quantity: q,
                    orderType: 0,
                    tif: 1,
                    clientOrderId: FixedBytes::default(),
                    flags: 0,
                };
                let orders = vec![item(close, MARK), item(open, d.p(5))];
                let (_, logs) = self.ok(u, &batchPlaceOrdersCall { orders }.abi_encode());
                assert_eq!(traded(&logs), 2 * q);
                (logs, d.sign() * q as i64)
            }
            End::Signed => {
                self.rest(bob, open, MARK, q);
                let input = self.signed_ioc(u, close, MARK, q);
                let (_, logs) = self.ok(carol, &input);
                assert_eq!(traded(&logs), q);
                (logs, 0)
            }
        };
        assert_eq!(self.amount(u), left, "{how:?}");
        (logs, left)
    }

    /// `placeOrderSigned` of an IOC limit for `u`, whose key 1 it registers.
    fn signed_ioc(&mut self, u: Address, side: Side, price: u64, qty: u64) -> Vec<u8> {
        let sk = SigningKey::from_bytes(&[9u8; 32]);
        let pubkey = sk.verifying_key().to_bytes().into();
        self.ok(u, &registerApiKeyCall { keyId: 1, pubkey, expiry: 0 }.abi_encode());
        let ts = self.h.now;
        let mut msg = Vec::new();
        msg.extend_from_slice(b"perpdex_v1_order");
        msg.extend_from_slice(&crate::host::PerpHost::chain_id(&self.h).to_be_bytes());
        msg.extend_from_slice(u.as_slice());
        msg.extend_from_slice(&MKT.to_be_bytes());
        msg.push(side as u8);
        msg.extend_from_slice(&price.to_be_bytes());
        msg.extend_from_slice(&qty.to_be_bytes());
        msg.extend_from_slice(&[0, 1]);
        msg.extend_from_slice(&[0; 16]);
        msg.extend_from_slice(&ts.to_be_bytes());
        msg.extend_from_slice(&60u64.to_be_bytes());
        msg.extend_from_slice(&[1, 0]);
        placeOrderSignedCall {
            account: u,
            marketId: MKT,
            side: side as u8,
            price,
            quantity: qty,
            orderType: 0,
            tif: 1,
            clientOrderId: FixedBytes::default(),
            timestamp: ts,
            recvWindow: 60,
            keyId: 1,
            flags: 0,
            signature: sk.sign(&msg).to_bytes().to_vec().into(),
        }
        .abi_encode()
    }
}

// ── Every kind and state, every end ───────────────────────────────────────────────────────────

/// The match that ends the position cancels the order in the same call, with 11 and no
/// `AlgoOrderTriggered`, whatever its state and whoever's call it is. A fixed-quantity stop of the
/// same account at the same trigger stays. Then the position is opened again the same way and the
/// mark visits every trigger, with bids and asks for a wrong close to hit: only the fixed-quantity
/// stop fires, and no event ever names the cancelled order again.
#[test]
fn every_bound_order_ends_with_its_position_however_it_ends() {
    for d in DIRS {
        for kind in KINDS {
            for how in ENDS {
                let tag = format!("{d:?} {kind:?} {how:?}");
                let mut s = Sim::new();
                let u = s.hold(ALICE, HELD * d.sign());
                let id = s.arm(d, u, kind);
                let fixed = s.fixed_stop(u, d.close(), d.p(-1000), 1);
                assert_eq!(s.live(u), vec![id, fixed], "{tag}");

                let (logs, left) = s.end(d, u, how);
                assert_eq!(cancels(&logs), closed(&[id]), "{tag}");
                assert!(!triggered(&logs).contains(&id), "{tag}");
                assert!(activated(&logs).is_empty(), "{tag}");
                assert!(s.record(&id).is_none(), "{tag}");
                assert_eq!(s.live(u), vec![fixed], "{tag}: the fixed quantity stays");

                // The same position again, in a later call (the batch has opened it already).
                let again = HELD * d.sign();
                if left != again {
                    s.trade(u, d.open(), (again - left).unsigned_abs());
                }
                s.rest(user(BOB), d.open(), d.p(-1100), 300);
                for (index, fires) in
                    [(d.p(1000), vec![]), (d.p(-200), vec![]), (d.p(-1000), vec![fixed])]
                {
                    let logs = s.tick(index);
                    assert_eq!(triggered(&logs), fires, "{tag} at {index}");
                    assert!(cancels(&logs).is_empty(), "{tag} at {index}");
                    assert!(!names(&logs, &id), "{tag} at {index}");
                }
                assert_eq!(s.amount(u), again - d.sign(), "{tag}: only the fixed stop closed");
                assert!(s.live(u).is_empty(), "{tag}");
            }
        }
    }
}

/// The same for an account whose position is CROSSED.
#[test]
fn a_crossed_position_takes_its_orders_along_too() {
    for d in DIRS {
        for how in [End::Taker, End::MakerFlip, End::OwnFire] {
            let mut s = Sim::new();
            let u = user(ALICE);
            s.ok(u, &setMarginTypeCall { marketId: MKT, marginType: 0 }.abi_encode());
            s.trade(u, d.open(), HELD as u64);
            let ids = [Kind::CloseStop, Kind::Waiting, Kind::Trailing].map(|k| s.arm(d, u, k));
            let (logs, _) = s.end(d, u, how);
            assert_eq!(cancels(&logs), closed(&ids), "{d:?} {how:?}");
        }
    }
}

/// A position that only shrinks, or grows, keeps every order bound to it.
#[test]
fn a_resized_position_keeps_its_orders() {
    for d in DIRS {
        let mut s = Sim::new();
        let (u, ids) = s.arm_all(d, ALICE);
        for (side, qty) in [(d.close(), 5), (d.open(), 30)] {
            let logs = s.trade(u, side, qty);
            assert!(cancels(&logs).is_empty());
            assert_eq!(s.live(u), ids);
        }
    }
}

/// One account with every kind and state at once, a TP/SL pair, and two orders bound to nothing (a
/// STOP_MARKET and a limit STOP). They go in the order of the account's list; the two stay. As the
/// taker the 11s come before the account's own `PositionChanged`, as a maker after it and before
/// the taker's rows.
#[test]
fn everything_bound_goes_at_once_in_list_order() {
    for d in DIRS {
        for how in [End::Taker, End::Maker] {
            let mut s = Sim::new();
            let (u, _) = s.arm_all(d, ALICE);
            let fixed = s.fixed_stop(u, d.close(), d.p(-1000), 1);
            let input = Sim::algo_call(STOP, d.close(), d.p(-1200), d.p(-1300), 1, RO);
            let limit: Id = s.ok(u, &input).0[..32].try_into().unwrap();
            // An entry with TP/SL, filled at once: its two legs.
            s.rest(user(BOB), d.close(), MARK, 3);
            let entry = placeOrderWithTpslCall {
                marketId: MKT,
                side: d.open() as u8,
                price: MARK,
                quantity: 3,
                orderType: 0,
                tif: 1,
                clientOrderId: FixedBytes::default(),
                flags: 0,
                tpTriggerPrice: d.p(1500),
                slTriggerPrice: d.p(-1500),
            };
            s.ok(u, &entry.abi_encode());
            let list = s.live(u);
            assert_eq!(list.len(), KINDS.len() + 4);
            let bound: Vec<Id> =
                list.iter().copied().filter(|id| ![fixed, limit].contains(id)).collect();

            let (logs, _) = s.end(d, u, how);
            assert_eq!(cancels(&logs), closed(&bound), "{d:?} {how:?}");
            assert_eq!(s.live(u), vec![fixed, limit]);
            let at = |f: &dyn Fn(&Log) -> bool| logs.iter().position(f).unwrap();
            let first = at(&|l| ev::<AlgoOrderCancelled>(l).is_some());
            let own = at(&|l| ev::<PositionChanged>(l).is_some_and(|p| p.user == u));
            if how == End::Taker {
                assert!(first + bound.len() <= own, "before the taker's own row");
            } else {
                let taker =
                    at(&|l| ev::<AccountBalanceChanged>(l).is_some_and(|b| b.user == user(CAROL)));
                assert!(own < first && first + bound.len() <= taker);
            }
        }
    }
}

// ── What it costs ─────────────────────────────────────────────────────────────────────────────

/// The waiting stops of one match leave together. Each side's activation-price list holds the
/// prices of every user, so it may not be rewritten once per stop: a match that ends four
/// positions with 32 stops each, every stop alone at its price, writes each list and the meta once.
/// So does the owner's cancel-all, which a liquidation runs too.
#[test]
fn the_waiting_stops_of_one_match_leave_in_one_list_write() {
    const N: usize = MAX_ALGO_ORDERS_PER_MARKET;
    for d in DIRS {
        let other = if d == Dir::Long { Dir::Short } else { Dir::Long };
        let mut s = Sim::new();
        // `N` waiting stops for account `k`, which holds `amount` contracts in direction `d`. A
        // higher `k` waits closer to the mark, so the strangers' prices come last, and in both
        // calls the front of a list, which the meta holds, moves.
        let crowd = |s: &mut Sim, k: usize, d: Dir, amount: i64| {
            s.enroll(k);
            let u = s.hold(k, amount * d.sign());
            let at = |n: usize| 800 + TICK as i64 * ((20 - k) * N + n) as i64;
            let ids: Vec<Id> =
                (0..N).map(|n| s.trail(u, d.close(), d.p(at(n)), 100, 1)).collect();
            (u, ids)
        };
        let strangers = [crowd(&mut s, 10, d, 1), crowd(&mut s, 11, other, 1)];
        let (taker, mut gone) = crowd(&mut s, 12, other, 3);
        for k in 13..16 {
            let (u, ids) = crowd(&mut s, k, d, 1);
            s.rest(u, d.close(), MARK, 1);
            gone.extend(ids);
        }
        let (last, lasts) = crowd(&mut s, 16, d, 1);

        let before = ops::snapshot();
        let logs = s.take(taker, d.open(), MARK, 3);
        let o = ops::since(before);
        assert_eq!(cancels(&logs), closed(&gone));
        assert_eq!(o.writes, 3, "the two price lists and the meta: {o:?}");
        assert_eq!(o.deletes, 2 * 4 * N as u64, "a link and a level each: {o:?}");

        let before = ops::snapshot();
        let (_, logs) = s.ok(last, &cancelAllOrdersCall { marketId: MKT }.abi_encode());
        let o = ops::since(before);
        assert_eq!(cancels(&logs), lasts.iter().map(|&id| (id, USER)).collect::<Vec<_>>());
        assert_eq!(o.writes, 2, "one price list and the meta: {o:?}");
        for (u, ids) in strangers {
            assert_eq!(s.live(u), ids);
        }
    }
}

// ── The budget and its lazy remainder ─────────────────────────────────────────────────────────

/// Four accounts whose lists of 32 use up a match's budget of 128 — trailing stops that trail,
/// trailing stops that wait at one price, closePosition stops at one trigger, and a half of
/// fixed-quantity stops, which are charged like the others and stay — and ALICE behind them with
/// one order of each state. One taker closes all five positions. The four are served; ALICE's
/// bound orders stay listed, dead. Returns them: closePosition stop, waiting, trailing, re-armed.
fn past_the_budget(d: Dir) -> (Sim, [Id; 4]) {
    let mut s = Sim::new();
    let alice = s.hold(ALICE, HELD * d.sign());
    let ids = [Kind::CloseStop, Kind::Waiting, Kind::Trailing, Kind::TrailingTranche]
        .map(|k| s.arm(d, alice, k));
    let held = s.amount(alice);
    let mut served = Vec::new();
    let mut makers = Vec::new();
    for k in 0..4 {
        s.enroll(10 + k);
        let u = s.hold(10 + k, d.sign());
        for n in 0..MAX_ALGO_ORDERS_PER_MARKET {
            let id = match k {
                0 => s.trail(u, d.close(), 0, 500, 1),
                1 => s.trail(u, d.close(), d.p(800), 100, 1),
                2 => s.close_stop(u, d.close(), d.p(-1000)),
                _ if n % 2 == 0 => s.fixed_stop(u, d.close(), d.p(-1800), 1),
                _ => s.trail(u, d.close(), 0, 700, 1),
            };
            if k < 3 || n % 2 == 1 {
                served.push(id);
            }
        }
        s.rest(u, d.close(), MARK, 1);
        makers.push(u);
    }
    s.rest(alice, d.close(), MARK, held.unsigned_abs());
    // This call may leave dead orders behind: exactly these.
    s.missed = ids.into();
    let logs = s.take(user(CAROL), d.open(), MARK, 4 + held.unsigned_abs());
    assert_eq!(cancels(&logs), closed(&served));
    assert!(triggered(&logs).is_empty());
    for (k, u) in makers.into_iter().enumerate() {
        assert_eq!((s.amount(u), s.live(u).len()), (0, [0, 0, 0, 16][k]));
    }
    assert_eq!(s.amount(alice), 0);
    assert_eq!(s.live(alice).into_iter().collect::<BTreeSet<_>>(), ids.into());
    (s, ids)
}

/// Past the budget the lazy rule stays. The position is open again the same way when the orders
/// come to act, and each is spent with 11 then: the waiting one at its activation price, with
/// nothing before it, the others right after their `AlgoOrderTriggered`. Nothing is placed, and the
/// new position is untouched.
#[test]
fn a_missed_order_is_spent_when_it_would_act() {
    for d in DIRS {
        let (mut s, [stop, waiting, trailing, rearmed]) = past_the_budget(d);
        let alice = user(ALICE);
        s.trade(alice, d.open(), HELD as u64);
        s.rest(user(BOB), d.open(), d.p(-1100), 300);

        let logs = s.tick(d.p(-200));
        assert_eq!((triggered(&logs), cancels(&logs)), (vec![rearmed], closed(&[rearmed])));
        let logs = s.tick(d.p(800));
        assert_eq!(cancels(&logs), closed(&[waiting]), "{d:?}: when it would activate");
        assert!(triggered(&logs).is_empty() && activated(&logs).is_empty());
        // The trailing one has gone on trailing, and is due like the closePosition stop.
        let logs = s.tick(d.p(-1000));
        let gone = [stop, trailing];
        assert_eq!((triggered(&logs), cancels(&logs)), (gone.to_vec(), closed(&gone)), "{d:?}");
        assert_eq!(traded(&logs), 0);
        assert_eq!(s.amount(alice), HELD * d.sign());
        assert!(s.live(alice).is_empty() && s.missed.is_empty());
    }
}

/// … or the next match that ends a position of the account cancels them, with the orders of the
/// life it ended: whatever is bound to another life than the saved one.
#[test]
fn a_missed_order_goes_with_the_next_position_that_ends() {
    for d in DIRS {
        for how in [End::Taker, End::MakerFlip, End::OwnFire] {
            let (mut s, _) = past_the_budget(d);
            let alice = user(ALICE);
            s.trade(alice, d.open(), HELD as u64);
            s.arm(d, alice, Kind::Waiting);
            s.arm(d, alice, Kind::CloseProfit);
            let list = s.live(alice);
            assert_eq!(list.len(), 6);
            let (logs, _) = s.end(d, alice, how);
            assert_eq!(cancels(&logs), closed(&list), "{d:?} {how:?}");
            assert!(s.live(alice).is_empty());
        }
    }
}

/// A missed order still counts toward the caps and still blocks `setMarginType`, and its owner can
/// cancel it whatever its state is.
#[test]
fn a_missed_order_still_counts_until_it_is_cancelled() {
    for d in DIRS {
        let (mut s, ids) = past_the_budget(d);
        let alice = user(ALICE);
        let crossed = setMarginTypeCall { marketId: MKT, marginType: 0 }.abi_encode();
        let why = s.send(alice, &crossed).unwrap_err();
        assert!(why.contains("-4047"), "{why}");

        let more: Vec<Id> = (ids.len()..MAX_ALGO_ORDERS_PER_MARKET)
            .map(|_| s.fixed_stop(alice, d.close(), d.p(-1000), 1))
            .collect();
        let one_more = Sim::algo_call(STOP_MARKET, d.close(), d.p(-1000), 0, 1, RO);
        let why = s.send(alice, &one_more).unwrap_err();
        assert_eq!(why, "placeAlgoOrder: too many open conditional orders in this market");

        for id in ids {
            let input = cancelAlgoOrderCall { algoId: id.into(), marketId: MKT }.abi_encode();
            assert_eq!(cancels(&s.ok(alice, &input).1), vec![(id, USER)]);
        }
        s.ok(alice, &one_more);
        assert_eq!(s.live(alice).len(), more.len() + 1);
        s.ok(alice, &cancelAllOrdersCall { marketId: MKT }.abi_encode());
        s.ok(alice, &crossed);
    }
}

// ── The three walks of a tick ─────────────────────────────────────────────────────────────────

/// The fixed walk. ALICE's stop closes her position; behind it wait, all due at this mark: a
/// closePosition order in the same level, one alone in the next level, one that shares the level
/// after it with DAVE's, a re-armed trailing stop, and a trailing stop the next walk would fire.
/// DAVE's orders fire in their turn; none of ALICE's triggers, and only the three real fires are
/// charged.
#[test]
fn the_fixed_walk_passes_over_what_its_own_fire_cancelled() {
    for d in DIRS {
        let mut s = Sim::new();
        let (alice, dave) = (s.hold(ALICE, HELD * d.sign()), s.hold(DAVE, 30 * d.sign()));
        let rearmed = s.arm(d, alice, Kind::TrailingTranche);
        // Below the re-armed one's p(−200), so ahead of it nothing but this fires first.
        let own = s.fixed_stop(alice, d.close(), d.p(-150), HELD as u64);
        let same = s.close_stop(alice, d.close(), d.p(-150));
        let his_same = s.fixed_stop(dave, d.close(), d.p(-150), 10);
        let alone = s.close_stop(alice, d.close(), d.p(-600));
        let shared = s.close_stop(alice, d.close(), d.p(-700));
        let his_shared = s.fixed_stop(dave, d.close(), d.p(-700), 10);
        let trailing = s.trail(alice, d.close(), 0, 100, 10);
        s.rest(user(ERIN), d.open(), d.p(-900), 200);

        let c = s.sweep(d.p(-800), 30, 64, 64);
        assert_eq!(triggered(&c.logs), vec![own, his_same, his_shared], "{d:?}");
        // Her list's order: the re-armed one took its place again when it was re-armed.
        assert_eq!(cancels(&c.logs), closed(&[rearmed, same, alone, shared, trailing]));
        assert_eq!((c.left.placing, c.left.noop, c.cap), (27, 64, 64), "{d:?}: three fires");
        assert_eq!(c.deferred, [false; 3]);
        assert_eq!((s.amount(alice), s.amount(dave)), (0, 10 * d.sign()));
    }
}

/// The trailing fire walk. Its first fire (callback 3 %) closes ALICE's position and takes her
/// other trailing stops out of the structure the walk is on: the head of the 5 % bucket, one in the
/// middle of it, and the whole 8 % bucket. DAVE's, placed at a lower mark, become the heads and
/// fire on their own tags.
#[test]
fn the_fire_walk_goes_on_from_the_structure_its_fire_left() {
    for d in DIRS {
        let mut s = Sim::new();
        let (alice, dave) = (s.hold(ALICE, HELD * d.sign()), s.hold(DAVE, 30 * d.sign()));
        let first = s.trail(alice, d.close(), 0, 300, HELD as u64);
        let head = s.trail(alice, d.close(), 0, 500, 10);
        s.tick(d.p(-50));
        let his = s.trail(dave, d.close(), 0, 500, 10);
        let middle = s.trail(alice, d.close(), 0, 500, 10);
        s.tick(d.p(-100));
        let his_last = s.trail(dave, d.close(), 0, 500, 10);
        let bucket = s.trail(alice, d.close(), 0, 800, 10);
        let waiting = s.trail(alice, d.close(), d.p(400), 500, 10);
        s.rest(user(ERIN), d.open(), d.p(-2500), 200);

        let c = s.sweep(d.p(-2000), 30, 64, 64);
        assert_eq!(triggered(&c.logs), vec![first, his, his_last], "{d:?}");
        assert_eq!(cancels(&c.logs), closed(&[head, middle, bucket, waiting]));
        assert_eq!((c.left.placing, c.left.noop, c.cap), (27, 64, 64), "{d:?}: three fires");
        assert_eq!(c.deferred, [false; 3]);
        assert_eq!((s.amount(alice), s.amount(dave)), (0, 10 * d.sign()));
    }
}

/// … also across its two sides: ALICE's SELL fires into CAROL's resting BUY, which closes CAROL's
/// short, and CAROL's trailing BUY, due at this mark and next in the walk, is gone. (Both sides are
/// due at one mark only after a tick whose fires were deferred: here one without budget.)
#[test]
fn a_fire_of_one_side_takes_the_front_of_the_other() {
    let mut s = Sim::new();
    let (alice, carol) = (s.hold(ALICE, HELD), s.hold(CAROL, -HELD));
    let sell = s.trail(alice, Side::Sell, 0, 1000, HELD as u64); // stop 18_000
    let buy = s.trail(carol, Side::Buy, 0, 10, HELD as u64);
    let c = s.sweep(17_900, 0, 64, 64);
    assert_eq!((c.deferred, c.logs.len()), ([false, true, false], 0));
    // CAROL's low is 17_900, so she stops at 17_920.
    assert_eq!(view(&mut s.h, &buy).currentStop, 17_920);
    s.rest(carol, Side::Buy, 18_000, HELD as u64);
    let c = s.sweep(18_000, 30, 64, 64);
    assert_eq!(triggered(&c.logs), vec![sell]);
    assert_eq!(cancels(&c.logs), closed(&[buy]));
    assert_eq!((c.left.placing, c.left.noop), (29, 64));
    assert_eq!((s.amount(alice), s.amount(carol)), (0, 0));
}

/// The activation walk. A fire of the same tick ends ALICE's position: her waiting stops, one ahead
/// of DAVE's at the same activation price and one alone at the price before it, do not activate and
/// take nothing of the activation cap, which has just enough left for DAVE's.
#[test]
fn a_stop_whose_position_a_fire_ended_is_not_activated_nor_charged() {
    for d in DIRS {
        let mut s = Sim::new();
        let (alice, dave) = (s.hold(ALICE, HELD * d.sign()), s.hold(DAVE, 30 * d.sign()));
        let own = s.algo(alice, TAKE_PROFIT_MARKET, d.close(), d.p(300), HELD as u64, RO);
        let ahead = s.trail(alice, d.close(), d.p(300), 100, 10);
        let his = s.trail(dave, d.close(), d.p(300), 100, 10);
        let alone = s.trail(alice, d.close(), d.p(200), 100, 10);
        s.rest(user(ERIN), d.open(), d.p(100), 200);

        let c = s.sweep(d.p(300), 30, 64, 1);
        assert_eq!(triggered(&c.logs), vec![own], "{d:?}");
        assert_eq!(cancels(&c.logs), closed(&[ahead, alone]));
        assert_eq!(activated(&c.logs), vec![his], "{d:?}");
        assert_eq!((c.left.placing, c.left.noop, c.cap), (29, 64, 0));
        assert_eq!(c.deferred, [false; 3], "{d:?}: nothing is left to activate");
    }
}

/// A push whose 30 placing fires are used up reports deferred work only for an order that is still
/// there: 30 accounts, each with a stop and, behind all of them in the level, a closePosition order
/// the stop's fire cancels. With one live stop more, the push does report it, and the drain fires
/// it.
#[test]
fn a_spent_budget_defers_only_what_the_fires_left() {
    const FIRES: usize = PLACING as usize;
    for one_more in [false, true] {
        let d = Dir::Long;
        let mut s = Sim::new();
        let accounts: Vec<Address> = (0..FIRES)
            .map(|k| {
                s.enroll(10 + k);
                s.hold(10 + k, 1)
            })
            .collect();
        let stops: Vec<Id> =
            accounts.iter().map(|&u| s.fixed_stop(u, d.close(), d.p(-500), 1)).collect();
        let whole: Vec<Id> =
            accounts.iter().map(|&u| s.close_stop(u, d.close(), d.p(-500))).collect();
        let dave = s.hold(DAVE, 5);
        let last = one_more.then(|| s.fixed_stop(dave, d.close(), d.p(-500), 5));
        s.rest(user(ERIN), d.open(), d.p(-600), 100);

        let logs = s.tick(d.p(-500));
        assert_eq!(triggered(&logs), stops);
        assert_eq!(cancels(&logs), closed(&whole));
        assert_eq!(all::<SweepBacklog>(&logs).len(), usize::from(one_more));
        assert_eq!(market(&mut s.h).deferred_work != 0, one_more);
        let (more, logs) = s.drain();
        assert!(!more);
        assert_eq!(triggered(&logs), last.into_iter().collect::<Vec<_>>());
    }
}

/// A fire that faults after its match had closed the position is rolled back with everything that
/// match cancelled: every bound order is back in its place, in its state, and only the fired one is
/// spent (12). The next fire then closes the position and takes them along.
#[test]
fn a_faulted_fire_brings_the_cancelled_orders_back() {
    for d in DIRS {
        let _lock = crate::trading::tests::lock_tripwire_counter();
        let _allow = crate::sweep_skip::allow_sweep_skip();
        let mut s = Sim::new();
        let (u, bound) = s.arm_all(d, ALICE);
        let q = s.amount(u).unsigned_abs();
        let [faults, closes] = [-50, -60].map(|k| s.fixed_stop(u, d.close(), d.p(k), q));
        s.rest(user(ERIN), d.open(), d.p(-100), 200);
        let before = structural(&s.h);
        let list: Vec<Id> = s.live(u).into_iter().filter(|id| *id != faults).collect();

        let fault = crate::trading::post_flush_fault::arm(u);
        let logs = s.tick(d.p(-50));
        drop(fault);
        assert_eq!((triggered(&logs), cancels(&logs)), (vec![faults], vec![(faults, FAULTED)]));
        assert_eq!(s.live(u), list, "{d:?}");
        assert_eq!(structural(&s.h), before, "{d:?}: no queue, link or front moved");
        assert_eq!(s.amount(u).unsigned_abs(), q);

        let logs = s.tick(d.p(-60));
        assert_eq!((triggered(&logs), cancels(&logs)), (vec![closes], closed(&bound)), "{d:?}");
        assert!(s.live(u).is_empty());
    }
}

// ── Random runs ───────────────────────────────────────────────────────────────────────────────

/// What a random run reached, asserted at the end of all of them.
#[derive(Debug, Default)]
struct Reached {
    /// Cancelled with 11, by kind, and by the call that ended the position.
    close_position: u64,
    waiting: u64,
    trailing: u64,
    rearmed: u64,
    legs: u64,
    own_call: u64,
    others_call: u64,
    sweep: u64,
    /// Fixed-quantity conditionals that outlived a position of their owner.
    outlived: u64,
    fired: u64,
    activated: u64,
}

/// A conditional order as a call finds it.
struct Held {
    id: Id,
    owner: Address,
    order: Order,
    linked: Option<bool>,
    life: u64,
}

impl Sim {
    /// `u`'s conditionals, live or reserved by an open entry's TP/SL.
    fn counted(&mut self, u: Address) -> usize {
        self.live(u).len() + storage::reserved_tpsl_legs(&mut self.h, u, MKT).unwrap()
    }

    fn held(&mut self) -> Vec<Held> {
        let mut out = Vec::new();
        for owner in self.users.clone() {
            let life = storage::load_position(&mut self.h, owner, MKT).unwrap().generation;
            for id in self.live(owner) {
                let order = self.record(&id).unwrap();
                let linked = load_link(&mut self.h, &id).unwrap().map(|l| l.active);
                out.push(Held { id, owner, order, linked, life });
            }
        }
        out
    }

    /// Judges one call against what it found: a bound order is cancelled with 11 exactly when its
    /// owner's position life ended and it did not fire; nothing else ever carries 11.
    fn judge(&mut self, caller: Address, before: &[Held], logs: &[Log], r: &mut Reached) {
        let fired: BTreeSet<Id> = triggered(logs).into_iter().collect();
        let ended: BTreeMap<Id, u8> = cancels(logs).into_iter().collect();
        r.fired += fired.len() as u64;
        r.activated += activated(logs).len() as u64;
        let known: BTreeSet<Id> = before.iter().map(|b| b.id).collect();
        for (id, reason) in &ended {
            // An order placed inside the call (a TP/SL leg) may end inside it as well.
            assert!(known.contains(id) || *reason != CLOSED || self.ids.contains(id));
        }
        for b in before {
            let life = storage::load_position(&mut self.h, b.owner, MKT).unwrap().generation;
            let reason = ended.get(&b.id).copied();
            if !b.order.is_position_bound() {
                assert_ne!(reason, Some(CLOSED), "11 on an order bound to no position");
                r.outlived += u64::from(life != b.life && self.record(&b.id).is_some());
                continue;
            }
            if life == b.life {
                assert_ne!(reason, Some(CLOSED), "11 while the position is open");
                continue;
            }
            assert!(self.record(&b.id).is_none(), "a bound order outlived its position");
            if fired.contains(&b.id) {
                continue; // it is what closed the position, or fired before it was closed
            }
            assert!(reason.is_some(), "gone without a word");
            if reason != Some(CLOSED) {
                continue; // a cancel-all of a liquidation, or the owner's
            }
            assert!(!activated(logs).contains(&b.id), "activated on a position about to end");
            let kind = match (b.order.close_position, b.linked) {
                (true, _) => &mut r.close_position,
                (_, Some(false)) => &mut r.waiting,
                (_, Some(true)) => &mut r.trailing,
                _ if b.order.is_trailing() => &mut r.rearmed,
                _ => &mut r.legs,
            };
            *kind += 1;
            if caller == ADMIN {
                r.sweep += 1;
            } else if caller == b.owner {
                r.own_call += 1;
            } else {
                r.others_call += 1;
            }
        }
    }
}

fn random_run(seed: u64, r: &mut Reached) {
    let mut s = Sim::new();
    let mut g = Rng(seed);
    let people: Vec<Address> = (0..5).map(user).collect();
    // Two of the five are CROSSED.
    for &u in &people[3..] {
        s.ok(u, &setMarginTypeCall { marketId: MKT, marginType: 0 }.abi_encode());
    }
    let mut mark = MARK;
    let mut max_quantity = 1_000_000;
    for _ in 0..260 {
        let before = s.held();
        let u = g.pick(&people);
        let held = s.amount(u);
        let near = |g: &mut Rng, ticks: u64| {
            (mark + TICK * g.below(2 * ticks + 1)).saturating_sub(TICK * ticks)
        };
        let side = if g.chance(50) { Side::Buy } else { Side::Sell };
        // Closing more often than not, so that lives end.
        let side = if held != 0 && g.chance(65) {
            if held > 0 { Side::Sell } else { Side::Buy }
        } else {
            side
        };
        let qty = match g.below(4) {
            0 if held != 0 => held.unsigned_abs(),
            1 if held != 0 => held.unsigned_abs() + 3,
            _ => 1 + g.below(12),
        };
        let (caller, input) = match g.below(100) {
            0..=24 => {
                let qty = if g.chance(60) { 1 + g.below(60) } else { qty };
                (u, Sim::order_call(side, near(&mut g, 20), qty.min(max_quantity), 0))
            }
            25..=42 => {
                let price = if side == Side::Buy { mark + 200 } else { mark - 200 };
                (u, Sim::order_call(side, price, qty.min(max_quantity), 1))
            }
            // At most 20 a head, reserved legs included: five such lists always fit a match's
            // budget of 128.
            43..=70 if held != 0 && s.counted(u) < 20 => {
                let close = if held > 0 { Side::Sell } else { Side::Buy };
                let away = TICK * g.range(4, 60);
                let (up, down) = (mark + away, mark - away);
                let (worse, better) = if held > 0 { (down, up) } else { (up, down) };
                let input = match g.below(6) {
                    0 => Sim::algo_call(STOP_MARKET, close, worse, 0, 0, CP),
                    1 => Sim::algo_call(TAKE_PROFIT_MARKET, close, better, 0, 0, CP),
                    2 => Sim::algo_call(STOP_MARKET, close, worse, 0, 1 + g.below(15), RO),
                    3 => trailing_call(close, better, g.pick(&CBS) as u64, 1 + g.below(15), RO),
                    _ => trailing_call(close, 0, g.pick(&CBS) as u64, 1 + g.below(60), RO),
                };
                (u, input)
            }
            71..=78 if s.counted(u) < 19 => {
                let (below, above) = (mark - TICK * g.range(5, 60), mark + TICK * g.range(5, 60));
                let (tp, sl) = if side == Side::Buy { (above, below) } else { (below, above) };
                let entry = placeOrderWithTpslCall {
                    marketId: MKT,
                    side: side as u8,
                    price: mark,
                    quantity: qty,
                    orderType: 0,
                    tif: g.below(2) as u8,
                    clientOrderId: FixedBytes::default(),
                    flags: 0,
                    tpTriggerPrice: tp,
                    slTriggerPrice: sl,
                };
                (u, entry.abi_encode())
            }
            79..=81 if !before.is_empty() => {
                let b = &before[g.below(before.len() as u64) as usize];
                let c = cancelAlgoOrderCall { algoId: b.id.into(), marketId: MKT };
                (b.owner, c.abi_encode())
            }
            82 => (u, cancelAllOrdersCall { marketId: MKT }.abi_encode()),
            83..=85 => (user(ERIN), drainDeferredWorkCall { marketId: MKT }.abi_encode()),
            86..=87 => {
                // A small `maxQuantity` cuts fires into tranches, which re-arms what fired.
                max_quantity = if max_quantity == 6 { 1_000_000 } else { 6 };
                s.set_max_quantity(max_quantity);
                continue;
            }
            _ => {
                let step = TICK * if g.chance(20) { g.range(30, 120) } else { g.below(25) };
                let up = if mark > 26_000 { false } else { mark < 14_000 || g.chance(50) };
                mark = if up { mark + step } else { mark - step };
                let logs = s.tick(mark);
                s.judge(ADMIN, &before, &logs, r);
                if g.chance(30) {
                    s.h.end_block();
                }
                continue;
            }
        };
        if let Ok((_, logs)) = s.send(caller, &input) {
            // A drain runs the sweeps, whoever sends it.
            let is_drain = input[..4] == drainDeferredWorkCall::SELECTOR;
            s.judge(if is_drain { ADMIN } else { caller }, &before, &logs, r);
        }
    }
}

/// Seeded random calls of five accounts — orders, conditionals of every kind, entries with TP/SL,
/// cancels, ticks that fire, drains, tranches — over real matches. After every call the structures
/// are consistent and nothing bound to an ended position is left ([`Sim::check`]); and a bound
/// order is cancelled with 11 exactly when a life of its owner's position ended ([`Sim::judge`]).
#[test]
fn random_runs_leave_no_order_behind_its_position() {
    let seeds: u64 = std::env::var("TRAIL_SEEDS").ok().and_then(|s| s.parse().ok()).unwrap_or(40);
    let mut r = Reached::default();
    for seed in 0..seeds {
        random_run(0xE4D + seed, &mut r);
    }
    println!("{r:#?}");
    for (what, n, floor) in [
        ("closePosition", r.close_position, 40),
        ("waiting", r.waiting, 20),
        ("trailing", r.trailing, 40),
        // Rare: a tranche has to fill in full, and the mark to leave its stop, before that.
        ("re-armed", r.rearmed, 1),
        ("legs", r.legs, 20),
        ("in the owner's call", r.own_call, 40),
        ("in another's call", r.others_call, 40),
        ("in a push or drain", r.sweep, 20),
        ("a fixed quantity outlived", r.outlived, 20),
        ("fired", r.fired, 100),
        ("activated", r.activated, 20),
    ] {
        assert!(n >= floor, "coverage: {what} {n} < {floor}");
    }
}
