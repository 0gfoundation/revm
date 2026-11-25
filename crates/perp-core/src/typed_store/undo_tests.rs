//! Undo-log tests for [`TypedPerpStore`]: exact rollback of every write path from every residency,
//! the per-epoch dedup, the inverse records of the three big collections, the batch working set,
//! the call-scoped marks, the release points, and a randomized run against a store cloned at every
//! savepoint.

use super::*;
use crate::codec::encode;
use crate::types::{
    CrossLegState, MarginTiers, OrderStatus, OrderType, StpMode, TimeInForce,
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

// ── Fixtures ──────────────────────────────────────────────────────────────────

const M: u64 = 1;
const P: u64 = 100;
const OID: [u8; 32] = [7; 32];

fn addr(b: u8) -> Address {
    Address::from([b; 20])
}

fn u() -> Address {
    addr(0x11)
}

fn account(nonce: u64) -> UserAccount {
    UserAccount { nonce, ..UserAccount::default() }
}

fn market(mark: u64) -> Market {
    Market {
        market_id: M,
        base_decimals: 8,
        price_decimals: 2,
        tick_size: 1,
        step_size: 1,
        min_quantity: 1,
        max_quantity: 1_000_000_000,
        max_price: 1_000_000_000,
        price_update_interval: 5,
        active: true,
        funding_interval: 28_800,
        interest_rate: 100,
        liquidation_fee_rate_bps: 50,
        price_band_bps: 500,
        mark_price: mark,
        tiers: MarginTiers::default(),
        basis_mode: 0,
        deferred_work: 0,
        cumulative_funding_index: 0,
    }
}

fn position(amount: i64) -> PerpPosition {
    PerpPosition { amount, ..PerpPosition::default() }
}

fn hot(best_bid: u64) -> MarketHot {
    MarketHot { best_bid, ..MarketHot::default() }
}

fn entry(price: u64, tag: u8) -> OrderEntry {
    OrderEntry {
        order_id: [tag; 32],
        price,
        amount: 1,
        maker_fee_ppm: 0,
        assuming_price: price,
        reduce_only: false,
        stp: StpMode::default(),
    }
}

fn order(quantity: u64) -> Order {
    Order {
        owner: [7u8; 20],
        market_id: M,
        side: Side::Sell,
        price: P,
        quantity,
        filled: 0,
        order_type: OrderType::Limit,
        tif: TimeInForce::Gtc,
        status: OrderStatus::Open,
        reduce_only: false,
        trigger_price: 0,
        trigger_up: false,
        close_position: false,
        stp: StpMode::default(),
        position_generation: 0,
        trail_bps: 0,
    }
}

fn level(tags: &[u8]) -> LevelBlob {
    LevelBlob { count: tags.len() as u64, ids: tags.iter().map(|t| [*t; 32]).collect() }
}

fn leg(market_id: u64) -> CrossLegState {
    CrossLegState { market_id, amount: 1, v_quote_balance: -100, last_funding_index: 0 }
}

fn legs(markets: &[u64]) -> CrossLegs {
    CrossLegs(markets.iter().map(|m| leg(*m)).collect())
}

fn list(entries: &[OrderEntry]) -> VecDeque<OrderEntry> {
    entries.iter().copied().collect()
}

fn writes(s: &TypedPerpStore) -> u64 {
    PerpStore::write_count(s)
}

// ── Whole-store fingerprint ─────────────────────────────────────────────────────

/// Every resident sub-map entry, by canonical key: `None` = resident tombstone / cold-absent,
/// `Some(bytes)` = live value (canonical bytes; levels as count ++ every id, so a FIFO that
/// differs only past `count` still compares unequal).
type Resid = BTreeMap<B256, Option<Vec<u8>>>;

fn enc<T: serde::Serialize>(v: &T) -> Vec<u8> {
    encode(v).unwrap()
}

fn lvl(b: &LevelBlob) -> Vec<u8> {
    let mut v = b.count.to_be_bytes().to_vec();
    for id in &b.ids {
        v.extend_from_slice(id);
    }
    v
}

fn add<K: Copy, T>(
    out: &mut Resid,
    map: &HashMap<K, Slot<T>>,
    key: impl Fn(K) -> B256,
    bytes: impl Fn(&T) -> Vec<u8>,
) {
    for (k, v) in map {
        assert!(out.insert(key(*k), v.as_deref().map(&bytes)).is_none(), "key collision");
    }
}

fn resident(s: &TypedPerpStore) -> Resid {
    let mut out = Resid::new();
    add(&mut out, &s.accounts, keys::account_key, enc);
    add(&mut out, &s.markets, keys::market_key, enc);
    add(&mut out, &s.positions, |(u, m)| keys::position_key(u, m), enc);
    add(&mut out, &s.market_hots, keys::market_hot_key, enc);
    add(&mut out, &s.buy_orders, |(u, m)| keys::user_buy_orders_key(u, m), enc);
    add(&mut out, &s.sell_orders, |(u, m)| keys::user_sell_orders_key(u, m), enc);
    add(&mut out, &s.orders, |id| keys::order_key(&id), enc);
    add(&mut out, &s.bid_prices, keys::bid_prices_key, enc);
    add(&mut out, &s.ask_prices, keys::ask_prices_key, enc);
    add(&mut out, &s.bid_levels, |(m, p)| keys::bid_level_key(m, p), lvl);
    add(&mut out, &s.ask_levels, |(m, p)| keys::ask_level_key(m, p), lvl);
    add(&mut out, &s.user_markets, keys::user_markets_key, enc);
    add(&mut out, &s.cross_legs, keys::cross_legs_key, enc);
    out
}

/// The batch working set, minus its write count (a rollback keeps the count it reached).
#[derive(Debug, PartialEq)]
struct Ws {
    owner: Address,
    account: Option<Option<Vec<u8>>>,
    positions: BTreeMap<u64, Option<Vec<u8>>>,
    buy: BTreeMap<u64, Option<Vec<u8>>>,
    sell: BTreeMap<u64, Option<Vec<u8>>>,
    account_dirty: bool,
    pos_dirty: BTreeSet<u64>,
    buy_dirty: BTreeSet<u64>,
    sell_dirty: BTreeSet<u64>,
}

fn ws(b: &BatchWorkingSet) -> Ws {
    fn m<T: serde::Serialize>(map: &HashMap<u64, Slot<T>>) -> BTreeMap<u64, Option<Vec<u8>>> {
        map.iter().map(|(k, v)| (*k, v.as_deref().map(enc))).collect()
    }
    Ws {
        owner: b.owner,
        account: b.account.as_ref().map(|s| s.as_deref().map(enc)),
        positions: m(&b.positions),
        buy: m(&b.buy),
        sell: m(&b.sell),
        account_dirty: b.account_dirty,
        pos_dirty: b.pos_dirty.iter().copied().collect(),
        buy_dirty: b.buy_dirty.iter().copied().collect(),
        sell_dirty: b.sell_dirty.iter().copied().collect(),
    }
}

/// Everything a rollback must restore exactly.
#[derive(Debug, PartialEq)]
struct State {
    resident: Resid,
    dirty: BTreeMap<B256, DirtyEntry>,
    touched: Vec<(Address, AccountUpdateReason)>,
    settle: Vec<(Address, u64)>,
    ws: Option<Ws>,
}

fn state(s: &TypedPerpStore) -> State {
    State {
        resident: resident(s),
        dirty: s.log.dirty.iter().map(|(k, d)| (*k, *d)).collect(),
        touched: s.touched_accounts.iter().map(|(k, v)| (*k, *v)).collect(),
        settle: s.settle_accounts.iter().map(|(k, v)| (*k, *v)).collect(),
        ws: s.batch.as_ref().map(ws),
    }
}

/// The block delta the store would emit now (on a clone: the store itself is not drained).
fn delta(s: &TypedPerpStore) -> Vec<(B256, Vec<u8>)> {
    s.clone().take_delta().unwrap()
}

// ── Every write path × every start residency ─────────────────────────────────────

#[derive(Clone, Copy, Debug)]
enum Start {
    /// No entry anywhere (reads miss to the cold path).
    Absent,
    /// Every entry a cold-absent fill (`None`, not dirty).
    TombCold,
    /// Written then removed in an earlier tx (tombstone + dirty, old stamp); the namespaces with
    /// no remove are live + dirty.
    TombDirty,
    /// Every entry a live cold fill (not dirty).
    LiveCold,
    /// Every entry written in an earlier tx (live + dirty, old stamp).
    LiveDirty,
}

const STARTS: [Start; 5] =
    [Start::Absent, Start::TombCold, Start::TombDirty, Start::LiveCold, Start::LiveDirty];

fn world(start: Start) -> TypedPerpStore {
    let mut s = TypedPerpStore::default();
    let u = u();
    match start {
        Start::Absent => {}
        Start::TombCold => {
            s.fill_account(u, None);
            s.fill_market(M, None);
            s.fill_position(u, M, None);
            s.fill_market_hot(M, None);
            s.fill_buy_orders(u, M, None);
            s.fill_sell_orders(u, M, None);
            s.fill_order(&OID, None);
            s.fill_bid_prices(M, None);
            s.fill_ask_prices(M, None);
            s.fill_bid_level(M, P, None);
            s.fill_ask_level(M, P, None);
            s.fill_user_markets(u, None);
            s.fill_cross_legs(u, None);
        }
        Start::LiveCold => {
            s.fill_account(u, Some(Arc::new(account(1))));
            s.fill_market(M, Some(Arc::new(market(500))));
            s.fill_position(u, M, Some(Arc::new(position(5))));
            s.fill_market_hot(M, Some(Arc::new(hot(90))));
            s.fill_buy_orders(u, M, Some(Arc::new(list(&[entry(100, 1), entry(90, 2)]))));
            s.fill_sell_orders(u, M, Some(Arc::new(list(&[entry(110, 3)]))));
            s.fill_order(&OID, Some(Arc::new(order(5))));
            s.fill_bid_prices(M, Some(Arc::new(vec![90, 100])));
            s.fill_ask_prices(M, Some(Arc::new(vec![110, 120])));
            s.fill_bid_level(M, P, Some(Arc::new(level(&[1, 2]))));
            s.fill_ask_level(M, P, Some(Arc::new(level(&[3]))));
            s.fill_user_markets(u, Some(Arc::new(vec![M])));
            s.fill_cross_legs(u, Some(Arc::new(legs(&[M]))));
        }
        Start::TombDirty | Start::LiveDirty => {
            s.set_account(u, account(1));
            s.set_market(M, market(500));
            s.set_position(u, M, position(5));
            s.set_market_hot(M, hot(90));
            s.set_buy_orders(u, M, list(&[entry(100, 1), entry(90, 2)]));
            s.set_sell_orders(u, M, list(&[entry(110, 3)]));
            s.set_order(&OID, order(5));
            s.set_bid_prices(M, vec![90, 100]);
            s.set_ask_prices(M, vec![110, 120]);
            s.set_bid_level(M, P, level(&[1, 2]));
            s.set_ask_level(M, P, level(&[3]));
            s.set_user_markets(u, vec![M]);
            s.set_cross_legs(u, legs(&[M]));
            if matches!(start, Start::TombDirty) {
                s.remove_account(u);
                s.remove_position(u, M);
                s.remove_order(&OID);
                s.remove_user_markets(u);
                s.remove_cross_legs(u);
            }
        }
    }
    // Call-scoped marks already present when the savepoint opens.
    s.mark_account_touched(u, AccountUpdateReason::Order);
    s.note_account_to_settle(u, 9);
    // An earlier tx: its records are released and its stamps are of an old epoch.
    s.release_tx();
    s
}

type Op = (&'static str, fn(&mut TypedPerpStore));

/// Every mutating entry point, each on the fixture keys.
fn ops() -> Vec<Op> {
    vec![
        ("account_mut", |s| {
            if let Some(a) = s.account_mut(u()) {
                a.nonce += 10;
            }
        }),
        ("set_account", |s| s.set_account(u(), account(42))),
        ("remove_account", |s| s.remove_account(u())),
        ("market_mut", |s| {
            if let Some(m) = s.market_mut(M) {
                m.mark_price += 1;
            }
        }),
        ("set_market", |s| s.set_market(M, market(777))),
        ("position_mut", |s| {
            if let Some(p) = s.position_mut(u(), M) {
                p.amount -= 1;
            }
        }),
        ("set_position", |s| s.set_position(u(), M, position(-3))),
        ("remove_position", |s| s.remove_position(u(), M)),
        ("market_hot_mut", |s| {
            if let Some(h) = s.market_hot_mut(M) {
                h.best_bid += 1;
            }
        }),
        ("set_market_hot", |s| s.set_market_hot(M, hot(1))),
        ("set_buy_orders", |s| s.set_buy_orders(u(), M, list(&[entry(50, 9)]))),
        ("set_sell_orders", |s| s.set_sell_orders(u(), M, VecDeque::new())),
        ("orders_insert_front", |s| {
            s.orders_insert(Side::Buy, u(), M, &|_| 0, entry(105, 8));
        }),
        ("orders_insert_back", |s| {
            s.orders_insert(Side::Sell, u(), M, &|l| l.len(), entry(130, 8));
        }),
        ("orders_remove_last", |s| {
            s.orders_remove(Side::Buy, u(), M, &|l| l.len().checked_sub(1).ok_or(()));
        }),
        ("orders_remove_failed_locate", |s| {
            s.orders_remove(Side::Sell, u(), M, &|_| Err::<usize, ()>(()));
        }),
        ("set_order", |s| s.set_order(&OID, order(9))),
        ("remove_order", |s| s.remove_order(&OID)),
        ("set_bid_prices", |s| s.set_bid_prices(M, vec![1, 2, 3])),
        ("set_ask_prices", |s| s.set_ask_prices(M, Vec::new())),
        ("prices_insert_new", |s| {
            s.prices_insert(Side::Buy, M, 95);
        }),
        ("prices_insert_present", |s| {
            s.prices_insert(Side::Buy, M, 100);
        }),
        ("prices_remove_present", |s| {
            s.prices_remove(Side::Sell, M, 110);
        }),
        ("prices_remove_absent", |s| {
            s.prices_remove(Side::Sell, M, 115);
        }),
        ("set_bid_level", |s| s.set_bid_level(M, P, level(&[4, 5, 6]))),
        ("set_ask_level", |s| s.set_ask_level(M, P, LevelBlob::default())),
        ("level_push", |s| s.level_push(Side::Buy, M, P, [9; 32])),
        ("level_decr_partial", |s| {
            s.level_decr(Side::Buy, M, P, 1);
        }),
        ("level_decr_to_zero", |s| {
            s.level_decr(Side::Sell, M, P, 5);
        }),
        ("set_user_markets", |s| s.set_user_markets(u(), vec![1, 2])),
        ("remove_user_markets", |s| s.remove_user_markets(u())),
        ("cross_legs_mut", |s| {
            if let Some(l) = s.cross_legs_mut(u()) {
                l.set(3, Some(leg(3)));
            }
        }),
        ("set_cross_legs", |s| s.set_cross_legs(u(), legs(&[2, 4]))),
        ("remove_cross_legs", |s| s.remove_cross_legs(u())),
        ("mark_touched_new", |s| s.mark_account_touched(addr(0x22), AccountUpdateReason::Deposit)),
        ("mark_touched_merge", |s| s.mark_account_touched(u(), AccountUpdateReason::Withdraw)),
        ("mark_touched_same", |s| s.mark_account_touched(u(), AccountUpdateReason::Order)),
        ("unmark_touched", |s| s.unmark_account_touched(u())),
        ("settle_new", |s| s.note_account_to_settle(addr(0x22), 4)),
        ("settle_change", |s| s.note_account_to_settle(u(), 3)),
        ("settle_same", |s| s.note_account_to_settle(u(), 9)),
        ("batch_flush", |s| {
            s.begin_batch(u());
            s.set_account(u(), account(5));
            if let Some(p) = s.position_mut(u(), M) {
                p.amount += 7;
            }
            s.orders_insert(Side::Buy, u(), M, &|_| 0, entry(104, 6));
            s.remove_position(u(), 2);
            s.set_sell_orders(u(), 2, list(&[entry(111, 5)]));
            s.flush_batch();
        }),
    ]
}

/// Runs `body` inside a savepoint, rolls back, and requires the store to be exactly as before:
/// residency, values, dirty entries + stamps, call-scoped marks, working set, and the delta.
fn assert_rolls_back(s: &mut TypedPerpStore, what: &str, body: impl FnOnce(&mut TypedPerpStore)) {
    let before = state(s);
    let before_delta = delta(s);
    let (w0, epoch0) = (s.log.write_count, s.market_epoch);
    let pos = s.savepoint();
    body(s);
    let w1 = s.log.write_count;
    s.rollback_to(pos);
    assert_eq!(s.undo_len(), pos, "{what}: the records past the savepoint are consumed");
    assert_eq!(state(s), before, "{what}: state after rollback");
    assert_eq!(delta(s), before_delta, "{what}: delta after rollback");
    assert!(w1 >= w0 && s.log.write_count == w1, "{what}: the write count is never decremented");
    assert!(s.market_epoch >= epoch0, "{what}: market_epoch never moves back");
}

#[test]
fn every_write_path_rolls_back_exactly_from_every_start() {
    for start in STARTS {
        for (name, op) in ops() {
            let mut s = world(start);
            assert_rolls_back(&mut s, &format!("{start:?}/{name}"), op);
            // Twice in one epoch: the second write of a snapshotted key is covered, inverse ops
            // record again — either way the rollback is exact.
            let mut s = world(start);
            assert_rolls_back(&mut s, &format!("{start:?}/{name}×2"), |s| {
                op(s);
                op(s);
            });
        }
        // Every op in one savepoint, forwards and backwards: LIFO across many keys and kinds.
        let mut s = world(start);
        assert_rolls_back(&mut s, &format!("{start:?}/all"), |s| {
            for (_, op) in ops() {
                op(s);
            }
        });
        let mut s = world(start);
        assert_rolls_back(&mut s, &format!("{start:?}/all-rev"), |s| {
            for (_, op) in ops().into_iter().rev() {
                op(s);
            }
        });
    }
}

/// The same table, nested: an inner savepoint rolled back first, then the outer one, with writes
/// in between that the outer rollback must also undo.
#[test]
fn nested_rollbacks_restore_each_level() {
    for start in STARTS {
        for (name, op) in ops() {
            let mut s = world(start);
            let outer_state = state(&s);
            let outer_delta = delta(&s);
            let outer = s.savepoint();
            op(&mut s);
            assert_rolls_back(&mut s, &format!("{start:?}/{name} inner"), |s| {
                for (_, op) in ops() {
                    op(s);
                }
            });
            op(&mut s);
            s.rollback_to(outer);
            assert_eq!(state(&s), outer_state, "{start:?}/{name}: outer state");
            assert_eq!(delta(&s), outer_delta, "{start:?}/{name}: outer delta");
        }
    }
}

// ── Dedup ─────────────────────────────────────────────────────────────────────

#[test]
fn one_snapshot_per_epoch_and_key() {
    let mut s = world(Start::LiveCold);
    let pos = s.savepoint();
    for _ in 0..3 {
        s.account_mut(u()).unwrap().nonce += 1;
    }
    s.set_account(u(), account(9));
    assert_eq!(s.undo_len(), pos + 1, "four writes, one key, one epoch: one record");
    assert_eq!(writes(&s), 4, "… but four writes");

    // A new savepoint is a new epoch: the key records again.
    let inner = s.savepoint();
    s.account_mut(u()).unwrap().nonce += 1;
    assert_eq!(s.undo_len(), inner + 1);
    s.rollback_to(inner);
    assert_eq!(s.account(u()).hit().unwrap().nonce, 9);
    s.rollback_to(pos);
    assert_eq!(s.account(u()).hit().unwrap().nonce, 1);
}

#[test]
fn a_write_after_a_nested_commit_is_covered_by_the_inner_record() {
    let mut s = world(Start::LiveCold);
    let outer = s.savepoint();
    let _inner = s.savepoint();
    s.account_mut(u()).unwrap().nonce = 50; // recorded in the inner epoch
    let n = s.undo_len();
    // The inner savepoint is committed (closed without a rollback: nothing to do on the store);
    // the next write of the key is still covered by that epoch's record.
    s.account_mut(u()).unwrap().nonce = 60;
    assert_eq!(s.undo_len(), n, "no extra record after a nested commit");
    s.rollback_to(outer);
    assert_eq!(s.account(u()).hit().unwrap().nonce, 1, "the outer rollback still restores");
    assert!(s.log.dirty.is_empty(), "… and the key leaves the dirty set (it was a cold fill)");
}

#[test]
fn a_write_after_a_nested_rollback_records_again_harmlessly() {
    let mut s = world(Start::LiveCold);
    let outer = s.savepoint();
    let inner = s.savepoint();
    s.account_mut(u()).unwrap().nonce = 50;
    s.rollback_to(inner);
    assert_eq!(s.account(u()).hit().unwrap().nonce, 1);
    // Same epoch, but the rollback restored the key's old stamp: it records again.
    s.account_mut(u()).unwrap().nonce = 60;
    assert_eq!(s.undo_len(), inner + 1, "a duplicate record after the nested rollback");
    s.rollback_to(outer);
    assert_eq!(s.account(u()).hit().unwrap().nonce, 1);
    assert!(s.log.dirty.is_empty());
}

#[test]
fn snapshots_and_inverse_ops_on_one_key_in_one_epoch() {
    // Snapshot first: it covers the inverse ops that follow (no records for them).
    let mut s = world(Start::LiveDirty);
    let before = state(&s);
    let pos = s.savepoint();
    s.set_bid_prices(M, vec![10, 20]);
    let n = s.undo_len();
    s.prices_insert(Side::Buy, M, 15);
    s.prices_remove(Side::Buy, M, 10);
    assert_eq!(s.undo_len(), n, "inverse ops on a snapshotted key are covered");
    s.rollback_to(pos);
    assert_eq!(state(&s), before);

    // Inverse first, then a snapshot, then more inverse ops: LIFO puts the index back exactly.
    let pos = s.savepoint();
    s.prices_insert(Side::Buy, M, 95);
    s.set_bid_prices(M, vec![1]);
    s.prices_insert(Side::Buy, M, 2);
    s.level_push(Side::Buy, M, P, [8; 32]);
    s.set_bid_level(M, P, level(&[7]));
    s.level_decr(Side::Buy, M, P, 1);
    s.rollback_to(pos);
    assert_eq!(state(&s), before);
}

// ── Inverse records: edge cases ───────────────────────────────────────────────────

#[test]
fn an_unchanged_price_insert_records_and_counts_nothing() {
    let mut s = world(Start::LiveCold);
    let pos = s.savepoint();
    assert!(!s.prices_insert(Side::Buy, M, 100));
    assert_eq!((s.undo_len(), writes(&s), s.dirty_len()), (pos, 0, 0));
    // A remove of an absent price still writes: +1, marked, recorded (for the dirty entry).
    assert!(!s.prices_remove(Side::Buy, M, 55));
    assert_eq!((s.undo_len(), writes(&s), s.dirty_len()), (pos + 1, 1, 1));
    s.rollback_to(pos);
    assert_eq!(s.dirty_len(), 0, "the absent remove's mark is undone");
    assert_eq!(s.bid_prices(M).hit().unwrap(), &vec![90, 100]);
}

#[test]
fn an_emptying_level_decr_gives_its_fifo_back() {
    let mut s = world(Start::LiveDirty);
    let pos = s.savepoint();
    assert_eq!(s.level_decr(Side::Buy, M, P, 7), 0);
    assert!(s.bid_level(M, P).unwrap().ids.is_empty(), "the empty level packs to the delete");
    let d = delta(&s);
    assert!(d.iter().find(|(k, _)| *k == keys::bid_level_key(M, P)).unwrap().1.is_empty());
    s.rollback_to(pos);
    let b = s.bid_level(M, P).unwrap();
    assert_eq!((b.count, b.ids.clone()), (2, vec![[1; 32], [2; 32]]));

    // A push onto a tombstone (cold-absent fill) materializes a blob; rollback restores the
    // tombstone, not an empty blob.
    let mut s = world(Start::TombCold);
    let pos = s.savepoint();
    s.level_push(Side::Sell, M, P, [4; 32]);
    assert_eq!(s.ask_level(M, P).unwrap().count, 1);
    s.rollback_to(pos);
    assert!(matches!(s.ask_levels.get(&(M, P)), Some(None)), "resident tombstone again");
    assert!(!s.ask_level_resident(M, 101));
}

#[test]
fn a_failed_locate_is_recorded_as_a_touch() {
    let mut s = world(Start::LiveCold);
    let pos = s.savepoint();
    let (_, r, _) = s.orders_remove(Side::Buy, u(), M, &|_| Err::<usize, ()>(())).unwrap();
    assert!(r.is_err());
    assert_eq!((writes(&s), s.dirty_len(), s.undo_len()), (1, 1, pos + 1));
    s.rollback_to(pos);
    assert_eq!(s.dirty_len(), 0, "only the dirty entry had to be restored");
    assert_eq!(s.buy_orders(u(), M).hit().unwrap(), &list(&[entry(100, 1), entry(90, 2)]));
}

#[test]
fn set_records_the_moved_pre_image() {
    let mut s = TypedPerpStore::default();
    let held = Arc::new(account(3));
    s.fill_account(u(), Some(held.clone()));
    let pos = s.savepoint();
    s.set_account(u(), account(4));
    match &s.log.undo[pos] {
        Undo::Snap { prev: PrevSlot::Account(_, Some(Some(a))), prev_dirty: None } => {
            assert!(Arc::ptr_eq(a, &held), "the record holds the replaced Arc itself, not a copy")
        }
        other => panic!("unexpected record {other:?}"),
    }
    s.rollback_to(pos);
    assert!(Arc::ptr_eq(&s.account_arc(u()).unwrap(), &held), "the same allocation is back");

    // An in-place write keeps the original too: copy-on-write leaves it untouched.
    let pos = s.savepoint();
    s.account_mut(u()).unwrap().nonce = 99;
    assert_eq!(held.nonce, 3);
    s.rollback_to(pos);
    assert!(Arc::ptr_eq(&s.account_arc(u()).unwrap(), &held));
}

// ── Batch working set ─────────────────────────────────────────────────────────

#[test]
fn a_rollback_past_batch_begin_detaches_the_working_set() {
    // Without a flush (the Fatal early return of a batch call).
    let mut s = world(Start::LiveCold);
    let before = state(&s);
    let pos = s.savepoint();
    s.begin_batch(u());
    s.account_mut(u()).unwrap().nonce = 77;
    s.set_position(u(), M, position(1));
    s.set_market_hot(M, hot(3)); // a non-owner write, to main
    assert!(s.batch_attached());
    s.rollback_to(pos);
    assert!(!s.batch_attached(), "detached");
    assert_eq!(state(&s), before);
    assert_eq!(s.account(u()).hit().unwrap().nonce, 1, "reads see main again");

    // With a flush: the flushed entities are put back in main, then the set is detached.
    let mut s = world(Start::LiveDirty);
    let before = (state(&s), delta(&s));
    let pos = s.savepoint();
    s.begin_batch(u());
    s.account_mut(u()).unwrap().nonce = 77;
    s.orders_insert(Side::Sell, u(), M, &|l| l.len(), entry(150, 4));
    s.flush_batch();
    assert!(!s.batch_attached());
    assert_eq!(s.account(u()).hit().unwrap().nonce, 77);
    s.rollback_to(pos);
    assert_eq!((state(&s), delta(&s)), before);
}

#[test]
fn a_savepoint_inside_a_working_set_restores_it_and_keeps_its_count() {
    let mut s = world(Start::LiveCold);
    s.begin_batch(u());
    s.account_mut(u()).unwrap().nonce = 20;
    let at_savepoint = state(&s);
    let pos = s.savepoint();
    assert_eq!(s.undo_len(), pos + 1, "the working set was copied into the log");
    s.account_mut(u()).unwrap().nonce = 30;
    s.remove_position(u(), M);
    s.orders_insert(Side::Buy, u(), M, &|_| 0, entry(103, 5));
    s.set_market(M, market(1)); // non-owner, main
    let count = writes(&s);
    s.rollback_to(pos);
    assert_eq!(state(&s), at_savepoint, "the working set is back as the savepoint found it");
    assert_eq!(writes(&s), count, "the folded write count did not drop");
    assert_eq!(s.account(u()).hit().unwrap().nonce, 20);

    // Rolled back across a flush: the flush is undone and the set re-attached.
    let pos = s.savepoint();
    s.account_mut(u()).unwrap().nonce = 40;
    s.flush_batch();
    s.rollback_to(pos);
    assert!(s.batch_attached());
    assert_eq!(state(&s), at_savepoint);
    s.flush_batch();
    assert_eq!(s.account(u()).hit().unwrap().nonce, 20);
}

// ── Call-scoped fields ────────────────────────────────────────────────────────

#[test]
fn touched_and_settle_marks_come_back_lifo_and_the_memo_is_cleared() {
    let mut s = world(Start::LiveCold);
    let (v, w) = (addr(0x22), addr(0x33));
    s.mark_account_touched(v, AccountUpdateReason::Deposit);
    let before = state(&s);
    let epoch = s.market_epoch();
    s.memo_cross_health(
        u(),
        CrossHealthMemo {
            wallet: 0,
            legs: Arc::new(legs(&[M])),
            market_epoch: epoch,
            e: 0,
            cross_mm: 0,
            has_cross: true,
            faulted_legs: 0,
            leg_market: M,
            leg: None,
        },
    );

    // A rollback with nothing to undo is a no-op: memo kept, epoch unchanged.
    let pos = s.savepoint();
    s.rollback_to(pos);
    assert!(s.cross_health_memo(u()).is_some());
    assert_eq!(s.market_epoch(), epoch);

    let pos = s.savepoint();
    s.mark_account_touched(u(), AccountUpdateReason::Withdraw); // Order → Multiple
    s.mark_account_touched(u(), AccountUpdateReason::Deposit); // Multiple stays: no record
    s.unmark_account_touched(v);
    s.mark_account_touched(v, AccountUpdateReason::FundingFee);
    s.mark_account_touched(w, AccountUpdateReason::Order);
    s.unmark_account_touched(w);
    s.note_account_to_settle(u(), 2);
    s.note_account_to_settle(u(), 2);
    s.note_account_to_settle(w, 1);
    assert_eq!(s.undo_len() - pos, 7, "only the changes are recorded");
    s.rollback_to(pos);
    assert_eq!(state(&s), before);
    assert!(s.cross_health_memo(u()).is_none(), "the memo (a pure cache) is cleared");
    assert!(s.market_epoch() > epoch, "market_epoch moves on a real rollback");
}

// ── Release points and counters ───────────────────────────────────────────────

#[test]
fn release_tx_and_take_delta_drop_the_log_and_keep_the_values() {
    let mut s = world(Start::LiveCold);
    let e = s.log.epoch;
    s.account_mut(u()).unwrap().nonce = 5;
    s.level_push(Side::Buy, M, P, [6; 32]);
    assert_eq!(s.undo_len(), 2);
    s.release_tx();
    assert_eq!(s.undo_len(), 0);
    assert!(s.log.epoch > e, "a new epoch: the next write records again");
    s.rollback_to(0);
    assert_eq!(s.account(u()).hit().unwrap().nonce, 5, "nothing to roll back after a release");
    s.account_mut(u()).unwrap().nonce = 6;
    assert_eq!(s.undo_len(), 1, "the key records again after the release");

    let pos = s.savepoint();
    s.set_order(&OID, order(1));
    assert!(s.undo_len() > pos);
    let e = s.log.epoch;
    let d = s.take_delta().unwrap();
    assert_eq!(d.len(), 3);
    assert_eq!(s.undo_len(), 0, "the block boundary releases too");
    assert!(s.log.epoch > e);
    assert_eq!(s.order(&OID).hit().unwrap().quantity, 1, "the values stay");

    // The trait drain releases the same way.
    s.set_order(&OID, order(2));
    let _ = PerpStore::take_delta(&mut s);
    assert_eq!(s.undo_len(), 0);
}

#[test]
fn the_write_count_is_never_decremented_and_per_op_counts_are_unchanged() {
    let mut s = world(Start::LiveCold);
    let pos = s.savepoint();
    s.account_mut(u()).unwrap().nonce = 2; // +1
    s.account_mut(u()).unwrap().nonce = 3; // +1 (covered, still a write)
    s.prices_insert(Side::Buy, M, 100); // +0 (present)
    s.prices_insert(Side::Buy, M, 101); // +1
    s.prices_remove(Side::Buy, M, 7); // +1 (absent)
    s.level_push(Side::Buy, M, P, [1; 32]); // +1
    s.level_decr(Side::Buy, M, P, 9); // +1
    s.orders_remove(Side::Buy, u(), M, &|_| Err::<usize, ()>(())); // +1
    s.mark_account_touched(u(), AccountUpdateReason::Deposit); // +0 (not a storage write)
    assert_eq!(writes(&s), 7);
    s.rollback_to(pos);
    assert_eq!(writes(&s), 7, "a rollback never decrements the count");
}

#[test]
fn the_journal_seam_delegates_to_the_undo_log() {
    // The journal drives the store only through `Box<dyn PerpStore>`: checkpoint → savepoint,
    // checkpoint_revert → rollback_to, discard_tx → rollback_to(0) + release_tx, commit_tx /
    // finalize → release_tx.
    fn ts(b: &mut Box<dyn PerpStore>) -> &mut TypedPerpStore {
        b.as_any_mut().downcast_mut::<TypedPerpStore>().unwrap()
    }
    let mut b: Box<dyn PerpStore> = Box::new(world(Start::LiveCold));
    PerpStore::release_tx(b.as_mut());
    assert_eq!(b.undo_len(), 0);
    let e = ts(&mut b).log.epoch;
    let pos = b.savepoint();
    assert_eq!(pos, 0);
    assert!(ts(&mut b).log.epoch > e, "a savepoint starts a new epoch");
    assert!(!ts(&mut b).prices_insert(Side::Buy, M, 100), "an unchanged insert …");
    assert_eq!(b.undo_len(), 0, "… records nothing");
    ts(&mut b).account_mut(u()).unwrap().nonce = 2;
    assert_eq!(b.undo_len(), 1);
    let inner = b.savepoint();
    ts(&mut b).account_mut(u()).unwrap().nonce = 3;
    assert_eq!(b.undo_len(), 2, "a new epoch records the key again");
    b.rollback_to(inner);
    assert_eq!(ts(&mut b).account(u()).hit().unwrap().nonce, 2);
    b.rollback_to(pos);
    assert_eq!(ts(&mut b).account(u()).hit().unwrap().nonce, 1, "back to the cold value");
    assert_eq!(b.undo_len(), 0);
    ts(&mut b).account_mut(u()).unwrap().nonce = 4;
    PerpStore::release_tx(b.as_mut());
    assert_eq!(b.undo_len(), 0, "the tx boundary releases the undo log …");
    b.rollback_to(0);
    assert_eq!(ts(&mut b).account(u()).hit().unwrap().nonce, 4, "… and keeps the values");
    // A savepoint opened while a working set is attached snapshots it.
    ts(&mut b).begin_batch(u());
    let n = b.undo_len();
    let _ = b.savepoint();
    assert_eq!(b.undo_len(), n + 1, "WsSnapshot");
}

// ── Randomized: nested savepoints against a store cloned at every savepoint ─────────

/// Deterministic xorshift64.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn pick<T: Copy>(&mut self, xs: &[T]) -> T {
        xs[self.below(xs.len() as u64) as usize]
    }
}

const USERS: [u8; 3] = [0xA1, 0xB2, 0xC3];
const MARKETS: [u64; 2] = [1, 2];
const PRICES: [u64; 3] = [100, 101, 102];
const SIDES: [Side; 2] = [Side::Buy, Side::Sell];

/// The committed cross-block store the cold path fills from: a fully resident `TypedPerpStore`
/// (`None` entries = committed-absent). Every fill goes through it, so a resident non-dirty entry
/// must always equal it — which is how the check below tells a kept cache fill from a leak.
struct Cold(TypedPerpStore);

impl Cold {
    /// Cold-fills `slot`'s entity into `s` (a no-op when it is already resident).
    fn fill(&self, s: &mut TypedPerpStore, slot: StoreSlot) {
        let c = &self.0;
        fn get<K: Eq + Hash, T>(map: &HashMap<K, Slot<T>>, k: &K) -> Slot<T> {
            map.get(k).cloned().flatten()
        }
        match slot {
            StoreSlot::Account(u) => s.fill_account(u, get(&c.accounts, &u)),
            StoreSlot::Market(m) => s.fill_market(m, get(&c.markets, &m)),
            StoreSlot::Position(u, m) => s.fill_position(u, m, get(&c.positions, &(u, m))),
            StoreSlot::MarketHot(m) => s.fill_market_hot(m, get(&c.market_hots, &m)),
            StoreSlot::BuyOrders(u, m) => s.fill_buy_orders(u, m, get(&c.buy_orders, &(u, m))),
            StoreSlot::SellOrders(u, m) => s.fill_sell_orders(u, m, get(&c.sell_orders, &(u, m))),
            StoreSlot::Order(id) => s.fill_order(&id, get(&c.orders, &id)),
            StoreSlot::BidPrices(m) => s.fill_bid_prices(m, get(&c.bid_prices, &m)),
            StoreSlot::AskPrices(m) => s.fill_ask_prices(m, get(&c.ask_prices, &m)),
            StoreSlot::BidLevel(m, p) => s.fill_bid_level(m, p, get(&c.bid_levels, &(m, p))),
            StoreSlot::AskLevel(m, p) => s.fill_ask_level(m, p, get(&c.ask_levels, &(m, p))),
            StoreSlot::UserMarkets(u) => s.fill_user_markets(u, get(&c.user_markets, &u)),
            StoreSlot::CrossLegs(u) => s.fill_cross_legs(u, get(&c.cross_legs, &u)),
        }
    }

    /// Commits `s`'s block (as the host does at block end): every dirty entity's final value
    /// becomes the committed one (a delete — a tombstone, or a level at count 0 — committed-absent).
    fn commit_block(&mut self, s: &TypedPerpStore) {
        fn put<K: Eq + Hash + Copy, T>(to: &mut HashMap<K, Slot<T>>, from: &HashMap<K, Slot<T>>, k: K) {
            to.insert(k, from.get(&k).cloned().flatten());
        }
        let c = &mut self.0;
        for d in s.log.dirty.values() {
            match d.slot {
                StoreSlot::Account(u) => put(&mut c.accounts, &s.accounts, u),
                StoreSlot::Market(m) => put(&mut c.markets, &s.markets, m),
                StoreSlot::Position(u, m) => put(&mut c.positions, &s.positions, (u, m)),
                StoreSlot::MarketHot(m) => put(&mut c.market_hots, &s.market_hots, m),
                StoreSlot::BuyOrders(u, m) => put(&mut c.buy_orders, &s.buy_orders, (u, m)),
                StoreSlot::SellOrders(u, m) => put(&mut c.sell_orders, &s.sell_orders, (u, m)),
                StoreSlot::Order(id) => put(&mut c.orders, &s.orders, id),
                StoreSlot::BidPrices(m) => put(&mut c.bid_prices, &s.bid_prices, m),
                StoreSlot::AskPrices(m) => put(&mut c.ask_prices, &s.ask_prices, m),
                StoreSlot::BidLevel(m, p) => put(&mut c.bid_levels, &s.bid_levels, (m, p)),
                StoreSlot::AskLevel(m, p) => put(&mut c.ask_levels, &s.ask_levels, (m, p)),
                StoreSlot::UserMarkets(u) => put(&mut c.user_markets, &s.user_markets, u),
                StoreSlot::CrossLegs(u) => put(&mut c.cross_legs, &s.cross_legs, u),
            }
        }
        for lv in c.bid_levels.values_mut().chain(c.ask_levels.values_mut()) {
            if lv.as_ref().is_some_and(|b| b.count == 0) {
                *lv = None;
            }
        }
    }
}

/// Rolled back to a savepoint, `s` must equal the clone taken there — except that cache fills made
/// since may stay resident, as long as each one equals the committed store.
fn assert_matches_savepoint(s: &TypedPerpStore, snap: &TypedPerpStore, cold: &Cold, step: usize) {
    let (now, then) = (state(s), state(snap));
    assert_eq!(now.dirty, then.dirty, "step {step}: dirty entries + stamps");
    assert_eq!(now.touched, then.touched, "step {step}: touched marks");
    assert_eq!(now.settle, then.settle, "step {step}: settle marks");
    assert_eq!(now.ws, then.ws, "step {step}: batch working set");
    assert_eq!(delta(s), delta(snap), "step {step}: block delta");
    let committed = resident(&cold.0);
    let keys: BTreeSet<B256> = now.resident.keys().chain(then.resident.keys()).copied().collect();
    for k in keys {
        let (a, b) = (now.resident.get(&k), then.resident.get(&k));
        if now.dirty.contains_key(&k) {
            assert_eq!(a, b, "step {step}: dirty key {k} value");
        } else {
            let fill = Some(committed.get(&k).cloned().unwrap_or(None));
            for (which, v) in [("now", a), ("then", b)] {
                assert!(
                    v.is_none() || v.cloned() == fill,
                    "step {step}: non-dirty resident key {k} ({which}) is not a committed fill"
                );
            }
        }
    }
}

/// One random mutation (or fill) of `s`.
fn random_op(rng: &mut Rng, s: &mut TypedPerpStore, cold: &Cold) {
    let user = addr(rng.pick(&USERS));
    let m = rng.pick(&MARKETS);
    let p = rng.pick(&PRICES);
    let side = rng.pick(&SIDES);
    let id = [rng.below(4) as u8 + 1; 32];
    let x = rng.below(1_000);
    // Real callers make an entity resident before editing it in place; half the time do the same.
    let fill_first = rng.below(2) == 0;
    let fill = |s: &mut TypedPerpStore, slot: StoreSlot| {
        if fill_first {
            cold.fill(s, slot);
        }
    };
    match rng.below(30) {
        0 => cold.fill(s, StoreSlot::Account(user)),
        1 => {
            fill(s, StoreSlot::Account(user));
            if let Some(a) = s.account_mut(user) {
                a.nonce = x;
            }
        }
        2 => s.set_account(user, account(x)),
        3 => s.remove_account(user),
        4 => {
            fill(s, StoreSlot::Market(m));
            if let Some(mk) = s.market_mut(m) {
                mk.mark_price = x;
            }
        }
        5 => s.set_market(m, market(x)),
        6 => {
            fill(s, StoreSlot::Position(user, m));
            if let Some(pos) = s.position_mut(user, m) {
                pos.amount = x as i64 - 500;
            }
        }
        7 => s.set_position(user, m, position(x as i64)),
        8 => s.remove_position(user, m),
        9 => {
            fill(s, StoreSlot::MarketHot(m));
            if let Some(h) = s.market_hot_mut(m) {
                h.best_bid = x;
            }
        }
        10 => s.set_market_hot(m, hot(x)),
        11 => match side {
            Side::Buy => s.set_buy_orders(user, m, list(&[entry(x, 1), entry(x / 2, 2)])),
            Side::Sell => s.set_sell_orders(user, m, list(&[entry(x, 3)])),
        },
        12 => {
            fill(s, StoreSlot::orders(side, user, m));
            s.orders_insert(side, user, m, &|l| (x as usize) % (l.len() + 1), entry(x, x as u8));
        }
        13 => {
            fill(s, StoreSlot::orders(side, user, m));
            s.orders_remove(side, user, m, &|l| {
                if l.is_empty() || x.is_multiple_of(5) {
                    Err(())
                } else {
                    Ok((x as usize) % l.len())
                }
            });
        }
        14 => s.set_order(&id, order(x)),
        15 => s.remove_order(&id),
        16 => match side {
            Side::Buy => s.set_bid_prices(m, vec![p, p + 10]),
            Side::Sell => s.set_ask_prices(m, vec![p]),
        },
        17 => {
            fill(s, StoreSlot::prices(side, m));
            s.prices_insert(side, m, p);
        }
        18 => {
            fill(s, StoreSlot::prices(side, m));
            s.prices_remove(side, m, p);
        }
        19 => match side {
            Side::Buy => s.set_bid_level(m, p, level(&[x as u8, 9])),
            Side::Sell => s.set_ask_level(m, p, LevelBlob::default()),
        },
        20 => {
            fill(s, StoreSlot::level(side, m, p));
            s.level_push(side, m, p, [x as u8; 32]);
        }
        21 => {
            fill(s, StoreSlot::level(side, m, p));
            s.level_decr(side, m, p, x % 3);
        }
        22 => {
            if x.is_multiple_of(2) {
                s.set_user_markets(user, vec![1, m + 1]);
            } else {
                s.remove_user_markets(user);
            }
        }
        23 => {
            fill(s, StoreSlot::CrossLegs(user));
            match s.cross_legs_mut(user) {
                Some(l) => l.set(m, Some(leg(m))),
                None if x.is_multiple_of(2) => s.set_cross_legs(user, legs(&[m])),
                None => s.remove_cross_legs(user),
            }
        }
        24 => s.mark_account_touched(
            user,
            [AccountUpdateReason::Order, AccountUpdateReason::Deposit][(x % 2) as usize],
        ),
        25 => s.unmark_account_touched(user),
        26 => s.note_account_to_settle(user, m),
        27 => {
            if s.batch_attached() {
                s.flush_batch();
            } else {
                s.begin_batch(user);
            }
        }
        _ => {
            // A burst on one entity: dedup inside one epoch.
            fill(s, StoreSlot::Account(user));
            for k in 0..3 {
                if let Some(a) = s.account_mut(user) {
                    a.nonce = x + k;
                }
            }
            s.set_account(user, account(x));
        }
    }
}

#[test]
fn random_nested_savepoints_match_a_cloned_reference() {
    // A committed store with a bit of everything, some entries committed-absent.
    let mut cold = Cold(TypedPerpStore::default());
    {
        let c = &mut cold.0;
        for (i, b) in USERS.iter().enumerate() {
            let user = addr(*b);
            c.accounts.insert(user, (i != 2).then(|| Arc::new(account(i as u64))));
            c.user_markets.insert(user, Some(Arc::new(vec![1])));
            c.cross_legs.insert(user, (i == 0).then(|| Arc::new(legs(&[1]))));
            for m in MARKETS {
                c.positions.insert((user, m), Some(Arc::new(position(i as i64 + 1))));
                c.buy_orders.insert((user, m), Some(Arc::new(list(&[entry(100, 1)]))));
                c.sell_orders.insert((user, m), (i == 1).then(|| Arc::new(list(&[entry(102, 2)]))));
            }
        }
        for m in MARKETS {
            c.markets.insert(m, Some(Arc::new(market(m * 100))));
            c.market_hots.insert(m, Some(Arc::new(hot(m))));
            c.bid_prices.insert(m, Some(Arc::new(vec![100])));
            c.ask_prices.insert(m, None);
            for p in PRICES {
                c.bid_levels.insert((m, p), (p == 100).then(|| Arc::new(level(&[1]))));
                c.ask_levels.insert((m, p), None);
            }
        }
        for t in 1..=4u8 {
            c.orders.insert([t; 32], (t % 2 == 1).then(|| Arc::new(order(t as u64))));
        }
    }

    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut s = TypedPerpStore::default();
    let mut stack: Vec<(usize, TypedPerpStore)> = Vec::new();
    let (mut rollbacks, mut deepest) = (0usize, 0usize);
    for step in 0..40_000 {
        let mut w = s.log.write_count;
        match rng.below(20) {
            // Open a savepoint (the reference clones the store as it is).
            0..=1 => {
                if stack.len() < 8 {
                    let snap = s.clone();
                    stack.push((s.savepoint(), snap));
                    deepest = deepest.max(stack.len());
                }
            }
            // Close the innermost one without rolling back (nothing to do on the store).
            2 => {
                stack.pop();
            }
            // Roll back to the innermost one.
            3..=4 => {
                if let Some((pos, snap)) = stack.pop() {
                    s.rollback_to(pos);
                    assert_eq!(s.undo_len(), pos, "step {step}");
                    assert_matches_savepoint(&s, &snap, &cold, step);
                    rollbacks += 1;
                }
            }
            // A tx boundary (only with no savepoint open, as in the journal).
            5 => {
                if stack.is_empty() {
                    s.release_tx();
                    assert_eq!(s.undo_len(), 0);
                }
            }
            // A block boundary: commit the delta, start a fresh store (as the hosts do).
            6 => {
                if stack.is_empty() && rng.below(8) == 0 {
                    s.flush_batch();
                    cold.commit_block(&s);
                    let _ = s.take_delta().unwrap();
                    assert_eq!(s.undo_len(), 0);
                    s = TypedPerpStore::default();
                    w = 0;
                }
            }
            _ => random_op(&mut rng, &mut s, &cold),
        }
        assert!(s.log.write_count >= w, "step {step}: the main write count never drops");
    }
    assert!(rollbacks > 1_000 && deepest >= 6, "coverage: {rollbacks} rollbacks, depth {deepest}");
}

// ── The cache comparison the engine's fault sweeps use ───────────────────────────

/// `resident_disagreements` reports exactly the keys resident on BOTH sides with different values,
/// in every codec: an equal value in a fresh `Arc` agrees, an entry only one side holds is not
/// compared, and it is symmetric.
#[test]
fn resident_disagreements_compare_what_both_sides_hold() {
    let a = world(Start::LiveCold);
    let mut b = a.clone();
    assert!(a.resident_disagreements(&b).is_empty(), "a clone shares every Arc");
    b.set_account(u(), account(1));
    assert!(!Arc::ptr_eq(&a.account_arc(u()).unwrap(), &b.account_arc(u()).unwrap()));
    assert!(a.resident_disagreements(&b).is_empty(), "an equal value in a fresh Arc agrees");

    b.set_market(M, market(501));
    b.remove_order(&OID);
    b.level_push(Side::Buy, M, P, [9; 32]);
    b.fill_market_hot(M + 1, Some(Arc::new(hot(1))));
    b.fill_account(Address::repeat_byte(0x42), None);
    let mut want = vec![keys::market_key(M), keys::order_key(&OID), keys::bid_level_key(M, P)];
    want.sort();
    assert_eq!(a.resident_disagreements(&b), want);
    assert_eq!(b.resident_disagreements(&a), want);
}
