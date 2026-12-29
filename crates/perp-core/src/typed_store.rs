//! Stage A of the live-struct + dirty-set co-design
//! (see `docs/perpstate-livestruct-codesign-shadow-plan.md`).
//!
//! A strongly-typed, per-execution off-trie store — the replacement for the type-erased `dyn Any`
//! overlay that used to live in `revm-context`'s `PerpSection` (now a byte overlay for the cold
//! namespaces). Reads/writes hit a typed
//! sub-map directly (no per-blob `downcast`, no 4-probe overlay dance), and block-end
//! [`TypedPerpStore::take_delta`] re-derives the canonical `(B256 key, bytes)` pairs from a dirty
//! set using the SAME [`encode`](crate::codec::encode) the current `save_*` path uses —
//! so the pairs are byte-identical to the overlay drain and the block commitment
//! (`compute_block_commitment`) is unchanged.
//!
//! ## Where it lives
//!
//! Wired: it is the journal's live tier (`revm-context`'s `JournalInner`, installed on a block's
//! first perp touch through the `PerpStore` trait, harvested by `take_delta` at block end) and the
//! standalone host's (`perp-engine`'s `InMemoryHost::live`). The hot namespaces — accounts,
//! positions, markets and their hot scalars, orders, the per-user order lists, the price indexes
//! and levels, the per-user market sets and cross legs — are typed sub-maps here; the colder ones
//! go through the byte overlay beside it. (The staging history — Stage A.1 with three
//! representative namespaces, then Stage B — is in the design doc above.)
//!
//! The design invariant that makes the cutover golden-neutral: a mutable/set/remove touch marks the
//! entity's canonical key dirty (conservative — any `&mut` is a potential write, matching the
//! current `get_struct_mut` write-count semantics), and `take_delta` reads each dirty entity's FINAL
//! value straight from its sub-map (absent = removed = empty bytes = the delete convention).
//!
//! ## Undo log
//!
//! Every write to the main sub-maps also records how to take it back, in a TRANSACTION-scoped undo
//! log. [`TypedPerpStore::savepoint`] returns a position in it and opens a dedup scope (an
//! "epoch"); [`TypedPerpStore::rollback_to`] undoes every record from that position on, newest
//! first, restoring each touched entity exactly: its value, its residency (absent / resident
//! tombstone / live) and its dirty-set entry. [`TypedPerpStore::release_tx`] (the tx boundary) and
//! `take_delta` (the block boundary) drop the log and keep the values.
//!
//! Two record shapes, chosen per write by cost:
//!
//! * a whole-value write of a small struct (`&mut` accessors, every `set_*`/`remove_*`, the batch
//!   flush) records a SNAPSHOT — the previous `Arc` (a `set` moves it out of the map, so nothing is
//!   copied; a `&mut` keeps it, so `Arc::make_mut`'s copy-on-write makes the one clone), or for
//!   `MarketHot` (five `Copy` `u64`s) the previous value itself. At most one snapshot per
//!   (epoch, key): a key whose dirty-set stamp is the current epoch is already covered, and later
//!   writes in that epoch record nothing. The level whose last order leaves is one too
//!   ([`TypedPerpStore::level_remove`]): its blob moves into the record;
//! * every write that names its exact edit records the INVERSE of that edit, never a copy of the
//!   value: the three big collections — order lists (≤ 200 entries), price indexes (up to ~20k
//!   levels) and level FIFOs (thousands of ids): insert at `i` ↔ remove at `i` — and the order
//!   path's field writes on small structs (the nonce, the resting-order aggregates, the position
//!   totals, one cross leg: the previous values of exactly the fields the mutator can reach), which
//!   therefore mutate in place.
//!
//! Why the dedup is exact: a savepoint opens a new epoch, so every record of the current epoch sits
//! at or after the position of every open savepoint; rolling back to the innermost one undoes them
//! all and restores each key's stamp to a value that is not the current epoch. A write skipped
//! because its key was covered is therefore always undone by that covering snapshot, which LIFO
//! applies after every newer record. Inverse records never set the stamp, so one is never skipped in
//! favour of another (nor a snapshot in favour of one) and always runs on its op's exact
//! post-state: any later unrecorded change of the key follows a newer snapshot, which LIFO undoes
//! first.

use context_interface::journaled_state::{PerpBlob, PerpDelta, PerpDeltaEntry, PerpStore};
use core::hash::Hash;
use primitives::{hash_map::Entry, Address, HashMap, HashSet, B256};
use std::boxed::Box;
use std::collections::VecDeque;
use std::sync::Arc;
use std::vec::Vec;

use crate::codec::{encode, pack_level, LevelBlob};
use crate::keys;
use crate::types::{
    AccountTotals, AccountUpdateReason, CrossLegState, CrossLegs, Market, MarketHot, Order,
    OrderEntry, PerpPosition, Side, SideAggregates, UserAccount,
};
use crate::error::PerpError;

/// One cross HEALTH check priced in the current call (`perp_engine::margin::view::cross_health`,
/// through ADL's memoized read of it, `cross_health_for_adl`): the inputs it is a function of, and
/// its answer — `E`, `Σ_C MM`, and the terms of the one leg last asked for. The store only keeps
/// it; the engine decides when it still holds.
///
/// The health of an account is a pure function of its stored `perp_wallet_balance`, its stored
/// [`CrossLegs`] and the `Market` blob of each leg (mark, funding index, tier table, decimals) — so
/// an entry answers again exactly when all three are unchanged:
///
/// * the wallet, compared by VALUE;
/// * the legs, by IDENTITY (`Arc::ptr_eq`): this entry holds the `Arc` it priced, so the store
///   cannot mutate that allocation in place (`Arc::make_mut` clones a shared value) — any write
///   of the legs leaves a different `Arc` behind, and the held one keeps its address from being
///   reused;
/// * the markets, by the store's [`TypedPerpStore::market_epoch`], which every change to the
///   market sub-map moves.
#[derive(Clone, Debug)]
pub struct CrossHealthMemo {
    /// The `perp_wallet_balance` it was priced with.
    pub wallet: i128,
    /// The legs it was priced from (held — see the type doc).
    pub legs: Arc<CrossLegs>,
    /// [`TypedPerpStore::market_epoch`] when it was priced.
    pub market_epoch: u64,
    /// The answer: `E`.
    pub e: i128,
    /// The answer: `Σ_C MM`.
    pub cross_mm: i128,
    /// The answer: at least one leg was evaluated.
    pub has_cross: bool,
    /// The answer: legs left out of every sum.
    pub faulted_legs: u8,
    /// The market whose leg was last asked for.
    pub leg_market: u64,
    /// That leg's `(uPnL, MM, PF)`; `None` when the account holds no cross leg there or the check
    /// leaves it out.
    pub leg: Option<(i128, i128, i128)>,
}

/// Identifies which typed sub-map + identity a dirty `B256` key refers to, so [`TypedPerpStore::take_delta`]
/// can read the entity's current value back out (or detect its removal → tombstone) without
/// re-parsing the packed key. One variant per namespace this store holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StoreSlot {
    Account(Address),
    Market(u64),
    Position(Address, u64),
    MarketHot(u64),
    BuyOrders(Address, u64),
    SellOrders(Address, u64),
    Order([u8; 32]),
    BidPrices(u64),
    AskPrices(u64),
    BidLevel(u64, u64),
    AskLevel(u64, u64),
    UserMarkets(Address),
    CrossLegs(Address),
}

/// Three-state read result from a typed sub-map.
///
/// The distinction between `Deleted` and `Miss` is a CORRECTNESS requirement, not an optimization:
/// a key removed THIS block must read as definitively-absent (`Deleted`), never fall through to the
/// committed cross-block store — which still holds the pre-delete value until the block-end delta
/// lands. (The overlay encodes the same thing today as a resident `Bytes(empty)` entry.) `Miss`
/// alone sends the reader to the cold path.
#[derive(Debug, PartialEq, Eq)]
pub enum Resident<'a, T> {
    /// Not resident this block — the caller falls through to the cold/cross-block path.
    Miss,
    /// Removed this block — definitively absent; do NOT fall through.
    Deleted,
    /// Resident value.
    Hit(&'a T),
}

impl<'a, T> Resident<'a, T> {
    /// `Hit` payload as an `Option` (test/diagnostic convenience; production readers must match
    /// all three states — collapsing `Deleted` into `None` is exactly the fall-through bug).
    #[inline]
    pub fn hit(self) -> Option<&'a T> {
        match self {
            Resident::Hit(v) => Some(v),
            _ => None,
        }
    }
}

/// Sub-map entry: `None` = removed THIS block (a resident tombstone — reads report
/// [`Resident::Deleted`] instead of falling through to the stale committed store; the block delta
/// emits empty bytes). `Some` = live value.
type Slot<T> = Option<Arc<T>>;

impl StoreSlot {
    /// The canonical off-trie key of this entity (the dirty-set key).
    #[inline]
    fn key(self) -> B256 {
        match self {
            StoreSlot::Account(u) => keys::account_key(u),
            StoreSlot::Market(m) => keys::market_key(m),
            StoreSlot::Position(u, m) => keys::position_key(u, m),
            StoreSlot::MarketHot(m) => keys::market_hot_key(m),
            StoreSlot::BuyOrders(u, m) => keys::user_buy_orders_key(u, m),
            StoreSlot::SellOrders(u, m) => keys::user_sell_orders_key(u, m),
            StoreSlot::Order(id) => keys::order_key(&id),
            StoreSlot::BidPrices(m) => keys::bid_prices_key(m),
            StoreSlot::AskPrices(m) => keys::ask_prices_key(m),
            StoreSlot::BidLevel(m, p) => keys::bid_level_key(m, p),
            StoreSlot::AskLevel(m, p) => keys::ask_level_key(m, p),
            StoreSlot::UserMarkets(u) => keys::user_markets_key(u),
            StoreSlot::CrossLegs(u) => keys::cross_legs_key(u),
        }
    }

    /// The slot of `user`'s `side` order list in `market_id`.
    #[inline]
    fn orders(side: Side, user: Address, market_id: u64) -> Self {
        match side {
            Side::Buy => StoreSlot::BuyOrders(user, market_id),
            Side::Sell => StoreSlot::SellOrders(user, market_id),
        }
    }

    /// The slot of the `side` price index of `market_id`.
    #[inline]
    fn prices(side: Side, market_id: u64) -> Self {
        match side {
            Side::Buy => StoreSlot::BidPrices(market_id),
            Side::Sell => StoreSlot::AskPrices(market_id),
        }
    }

    /// The slot of the `side` level at (`market_id`, `price`).
    #[inline]
    fn level(side: Side, market_id: u64, price: u64) -> Self {
        match side {
            Side::Buy => StoreSlot::BidLevel(market_id, price),
            Side::Sell => StoreSlot::AskLevel(market_id, price),
        }
    }
}

// ── Undo log (see the module docs) ──────────────────────────────────────────────

/// [`DirtyEntry::stamp`] of a key no snapshot record of any epoch covers.
const NO_SNAP: u64 = u64::MAX;

/// One key written this block: the sub-map slot its final value is read from at block end, and the
/// undo log's dedup stamp — the epoch of the snapshot record that covers the key, or [`NO_SNAP`].
/// A write to a key stamped with the CURRENT epoch records nothing (the snapshot restores it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DirtyEntry {
    slot: StoreSlot,
    stamp: u64,
}

/// Residency of an entry before an inverse-recorded op materialized it: no entry (reads miss to
/// the cold path), a resident `None` (tombstone or cold-absent fill: reads report `Deleted`), or a
/// live value. Rolling back restores the first two outright; only `Live` needs the inverse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shape {
    Absent,
    Tombstone,
    Live,
}

/// The entry for `k` with its [`Shape`] before this call. An absent key is left as a resident
/// `None` — every caller materializes the entry right after, so the map never keeps it.
#[inline]
fn resident_entry<K: Eq + Hash, T>(
    map: &mut HashMap<K, Slot<T>>,
    k: K,
) -> (Shape, &mut Slot<T>) {
    match map.entry(k) {
        Entry::Vacant(v) => (Shape::Absent, v.insert(None)),
        Entry::Occupied(o) => {
            let s = o.into_mut();
            let shape = if s.is_some() { Shape::Live } else { Shape::Tombstone };
            (shape, s)
        }
    }
}

/// Puts a snapshot's previous entry back: `None` = the key had no entry (removed again, so reads
/// miss to the committed store), `Some(slot)` = that exact entry (a tombstone or the old `Arc`).
#[inline]
fn put_back<K: Eq + Hash, T>(map: &mut HashMap<K, Slot<T>>, k: K, prev: Option<Slot<T>>) {
    match prev {
        None => {
            map.remove(&k);
        }
        Some(s) => {
            map.insert(k, s);
        }
    }
}

/// A snapshot record's previous entry, with the entity's identity. The inner value is the map's
/// `Option<Slot<T>>` as it was: `None` = no entry, `Some(None)` = resident tombstone or cold-absent
/// fill, `Some(Some(arc))` = live — a rollback needs all three.
#[derive(Clone, Debug)]
enum PrevSlot {
    Account(Address, Option<Slot<UserAccount>>),
    Market(u64, Option<Slot<Market>>),
    Position(Address, u64, Option<Slot<PerpPosition>>),
    MarketHot(u64, Option<Slot<MarketHot>>),
    BuyOrders(Address, u64, Option<Slot<std::collections::VecDeque<OrderEntry>>>),
    SellOrders(Address, u64, Option<Slot<std::collections::VecDeque<OrderEntry>>>),
    Order([u8; 32], Option<Slot<Order>>),
    BidPrices(u64, Option<Slot<Vec<u64>>>),
    AskPrices(u64, Option<Slot<Vec<u64>>>),
    BidLevel(u64, u64, Option<Slot<LevelBlob>>),
    AskLevel(u64, u64, Option<Slot<LevelBlob>>),
    UserMarkets(Address, Option<Slot<Vec<u64>>>),
    CrossLegs(Address, Option<Slot<CrossLegs>>),
}

impl PrevSlot {
    /// The dirty-set slot of the entity this record restores.
    fn store_slot(&self) -> StoreSlot {
        match self {
            PrevSlot::Account(u, _) => StoreSlot::Account(*u),
            PrevSlot::Market(m, _) => StoreSlot::Market(*m),
            PrevSlot::Position(u, m, _) => StoreSlot::Position(*u, *m),
            PrevSlot::MarketHot(m, _) => StoreSlot::MarketHot(*m),
            PrevSlot::BuyOrders(u, m, _) => StoreSlot::BuyOrders(*u, *m),
            PrevSlot::SellOrders(u, m, _) => StoreSlot::SellOrders(*u, *m),
            PrevSlot::Order(id, _) => StoreSlot::Order(*id),
            PrevSlot::BidPrices(m, _) => StoreSlot::BidPrices(*m),
            PrevSlot::AskPrices(m, _) => StoreSlot::AskPrices(*m),
            PrevSlot::BidLevel(m, p, _) => StoreSlot::BidLevel(*m, *p),
            PrevSlot::AskLevel(m, p, _) => StoreSlot::AskLevel(*m, *p),
            PrevSlot::UserMarkets(u, _) => StoreSlot::UserMarkets(*u),
            PrevSlot::CrossLegs(u, _) => StoreSlot::CrossLegs(*u),
        }
    }

    /// The record of the `side` level at (`market_id`, `price`).
    #[inline]
    fn level(side: Side, market_id: u64, price: u64, prev: Option<Slot<LevelBlob>>) -> Self {
        match side {
            Side::Buy => PrevSlot::BidLevel(market_id, price, prev),
            Side::Sell => PrevSlot::AskLevel(market_id, price, prev),
        }
    }
}

/// The edit a price-index op made, inverted on rollback.
#[derive(Clone, Copy, Debug)]
enum PriceOp {
    /// `price` was newly inserted (an unchanged insert records nothing).
    Inserted(u64),
    /// `price` was removed, or was absent (`was_present: false` — nothing to put back, but the key
    /// was still marked, so the record restores its dirty entry).
    Removed { price: u64, was_present: bool },
}

/// The edit an order-list op made, inverted on rollback.
#[derive(Clone, Copy, Debug)]
enum ListOp {
    /// An entry was inserted at this index.
    Inserted(usize),
    /// `entry` was removed from this index.
    Removed { idx: usize, entry: OrderEntry },
    /// The list was marked but not edited (a failed locate): only the dirty entry is restored.
    Touched,
}

/// The edit of a level FIFO, inverted on rollback.
#[derive(Clone, Debug)]
enum LevelOp {
    /// An order came to rest: its id is the last one.
    Pushed,
    /// One order left: `id` was at `at`.
    Took { at: usize, id: [u8; 32] },
    /// Several left ([`take_ids`]): the ids the level listed, each with its place, front first.
    TookSeveral(Vec<(usize, [u8; 32])>),
}

/// An `i128` held as two `u64` halves, so an undo record carrying one stays 8-byte aligned (an
/// `i128` field would raise the whole [`Undo`] enum to 16-byte alignment and grow every record).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Wide([u64; 2]);

impl Wide {
    #[inline]
    fn of(v: i128) -> Self {
        let u = v as u128;
        Self([u as u64, (u >> 64) as u64])
    }

    #[inline]
    fn get(self) -> i128 {
        ((u128::from(self.0[1]) << 64) | u128::from(self.0[0])) as i128
    }
}

/// The account fields a field write changed, with their previous values ([`Undo::Account`]).
#[derive(Clone, Copy, Debug)]
enum AccountField {
    /// [`UserAccount::nonce`] ([`TypedPerpStore::account_set_nonce`]).
    Nonce(u64),
    /// [`UserAccount::total_position_margin`] and [`UserAccount::open_position_count`]
    /// ([`TypedPerpStore::account_totals_mut`]).
    Totals { margin: Wide, count: u8 },
}

/// A cross leg as it was before [`TypedPerpStore::cross_legs_set`] (its market is the record's),
/// packed like [`Wide`].
#[derive(Clone, Copy, Debug)]
struct LegPrev {
    amount: i64,
    v_quote_balance: i64,
    last_funding_index: Wide,
}

impl LegPrev {
    #[inline]
    fn of(l: &CrossLegState) -> Self {
        Self {
            amount: l.amount,
            v_quote_balance: l.v_quote_balance,
            last_funding_index: Wide::of(l.last_funding_index),
        }
    }

    #[inline]
    fn leg(self, market_id: u64) -> CrossLegState {
        CrossLegState {
            market_id,
            amount: self.amount,
            v_quote_balance: self.v_quote_balance,
            last_funding_index: self.last_funding_index.get(),
        }
    }
}

/// One undo record. `prev_dirty` is the key's dirty entry before the write: `None` = not in the
/// dirty set, `Some(stamp)` = present with that stamp (the slot is implied by the identity).
#[derive(Clone, Debug)]
enum Undo {
    /// Whole-value snapshot of a small struct (or of a collection replaced whole by `set_*`, or of
    /// a level whose last order leaves).
    Snap { prev_dirty: Option<u64>, prev: PrevSlot },
    /// Whole-value snapshot of a [`MarketHot`], BY VALUE (five `u64`s — the `u128` open interest is
    /// two halves, so the record stays 8-byte aligned): a snapshot like `Snap`
    /// (it stamps the key; the restore is absolute), without holding a second `Arc`.
    HotValue { prev_dirty: Option<u64>, market: u64, prev: MarketHot },
    /// Inverse of a field write on a live account: the named fields' previous values.
    Account { prev_dirty: Option<u64>, user: Address, prev: AccountField },
    /// Inverse of [`TypedPerpStore::position_set_sides`]: the four aggregates' previous values.
    Sides { prev_dirty: Option<u64>, user: Address, market: u64, prev: SideAggregates },
    /// Inverse of [`TypedPerpStore::cross_legs_set`]: the market's previous leg (`None` = none).
    Leg { prev_dirty: Option<u64>, user: Address, market: u64, prev: Option<LegPrev> },
    /// Inverse of a price-index op.
    Prices { prev_dirty: Option<u64>, side: Side, market: u64, prev_shape: Shape, op: PriceOp },
    /// Inverse of a level op, with the previous live count.
    Level {
        prev_dirty: Option<u64>,
        side: Side,
        market: u64,
        price: u64,
        prev_shape: Shape,
        prev_count: u64,
        op: LevelOp,
    },
    /// Inverse of an order-list op on a live main-store list.
    List { prev_dirty: Option<u64>, side: Side, user: Address, market: u64, op: ListOp },
    /// `touched_accounts[user]` before a mark / unmark (`None` = absent).
    Touched { user: Address, prev: Option<AccountUpdateReason> },
    /// `settle_accounts[user]` before a note (`None` = absent).
    Settle { user: Address, prev: Option<u64> },
    /// The batch working set was attached here: rolling back past it detaches it.
    BatchBegin,
    /// The batch working set as a savepoint opened inside it found it (working-set writes are
    /// never recorded, so a rollback to that savepoint restores the whole set).
    WsSnapshot(Box<BatchWorkingSet>),
}

/// The write bookkeeping of the main sub-maps: the block's dirty set, the tx's undo log, the dedup
/// epoch and the write counter. A separate struct so a write can book itself while a sub-map
/// value is still mutably borrowed (disjoint fields).
#[derive(Clone, Debug, Default)]
struct WriteLog {
    /// Keys written this block → the slot to read their final value from at block end, plus the
    /// dedup stamp (see [`DirtyEntry`]). Deduplicated by `B256`; drained by `take_delta`.
    dirty: HashMap<B256, DirtyEntry>,
    /// Transaction-scoped undo records, oldest first (see the module docs).
    undo: Vec<Undo>,
    /// Dedup scope: bumped by every savepoint and at every tx / block release; never by a
    /// rollback. Starts at 0 and never reaches [`NO_SNAP`].
    epoch: u64,
    /// Monotonic main-store write counter — the typed-store half of the perp write witness (summed
    /// with the overlay's counter by the journal; the call shell's backstop diagnostic and the
    /// batch driver diff it). Never decremented, not even by a rollback.
    write_count: u64,
}

impl WriteLog {
    /// The bookkeeping every main-store write does, at exactly the sites that used to `mark`: +1
    /// write, `slot`'s key enters the dirty set, and whether the write must be recorded. `None` =
    /// a snapshot of this epoch already covers the key (record nothing); `Some(prev_dirty)` =
    /// record, with the key's dirty entry as it was. A `snapshot` write stamps the key with the
    /// current epoch; an inverse write leaves its stamp alone. One hash probe, like the old insert.
    #[inline]
    fn touch(&mut self, slot: StoreSlot, snapshot: bool) -> Option<Option<u64>> {
        self.write_count += 1;
        match self.dirty.entry(slot.key()) {
            Entry::Occupied(mut o) => {
                let d = o.get_mut();
                if d.stamp == self.epoch {
                    return None;
                }
                let prev = d.stamp;
                if snapshot {
                    d.stamp = self.epoch;
                }
                Some(Some(prev))
            }
            Entry::Vacant(v) => {
                v.insert(DirtyEntry { slot, stamp: if snapshot { self.epoch } else { NO_SNAP } });
                Some(None)
            }
        }
    }

    /// A whole-value write ("moved snapshot"): books it, moves `v` into `map`, and records the
    /// entry it replaced — moved out of the map, so nothing is cloned.
    #[inline]
    fn put<K: Eq + Hash, T>(
        &mut self,
        map: &mut HashMap<K, Slot<T>>,
        k: K,
        slot: StoreSlot,
        v: Slot<T>,
        wrap: impl FnOnce(Option<Slot<T>>) -> PrevSlot,
    ) {
        let rec = self.touch(slot, true);
        let prev = map.insert(k, v);
        if let Some(prev_dirty) = rec {
            self.undo.push(Undo::Snap { prev_dirty, prev: wrap(prev) });
        }
    }

    /// An in-place write of the live value `cur` ("Arc snapshot"): books it and, when it must be
    /// recorded, keeps a second reference to `cur` — so the caller's `Arc::make_mut` copies the
    /// value once (copy-on-write) and the record holds the untouched original. Call BEFORE
    /// `make_mut`.
    #[inline]
    fn snap<T>(
        &mut self,
        slot: StoreSlot,
        cur: &Arc<T>,
        wrap: impl FnOnce(Option<Slot<T>>) -> PrevSlot,
    ) {
        if let Some(prev_dirty) = self.touch(slot, true) {
            self.undo.push(Undo::Snap { prev_dirty, prev: wrap(Some(Some(Arc::clone(cur)))) });
        }
    }

    /// Restores `slot`'s dirty entry as a record found it.
    #[inline]
    fn restore_dirty(&mut self, slot: StoreSlot, prev_dirty: Option<u64>) {
        match prev_dirty {
            None => {
                self.dirty.remove(&slot.key());
            }
            Some(stamp) => {
                self.dirty.insert(slot.key(), DirtyEntry { slot, stamp });
            }
        }
    }
}

// ── Sorted-`Vec<u64>` set helpers (the per-market price indexes) ─────────────────
// Ascending `Vec<u64>` + `binary_search`: O(log n) search, O(n) memmove of contiguous u64 — the
// representation `perp_engine::storage` documents (catalog #22 revert: it beats `BTreeSet` at every
// depth, and an ascending Vec serializes to the same msgpack bytes as the BTreeSet did).

/// Inserts `x` into a sorted (ascending) `Vec` if absent; returns `true` if newly inserted.
/// O(log n) `binary_search` + O(n) memmove — the sorted-Vec analogue of `BTreeSet::insert`.
#[inline]
pub fn sorted_insert(v: &mut Vec<u64>, x: u64) -> bool {
    match v.binary_search(&x) {
        Ok(_) => false,
        Err(i) => {
            v.insert(i, x);
            true
        }
    }
}

/// Removes `x` from a sorted `Vec` if present; returns `true` if it was present. O(log n) search +
/// O(n) memmove.
#[inline]
pub fn sorted_remove(v: &mut Vec<u64>, x: u64) -> bool {
    match v.binary_search(&x) {
        Ok(i) => {
            v.remove(i);
            true
        }
        Err(_) => false,
    }
}

// ── The ids of a level's FIFO ────────────────────────────────────────────────────

/// Where `id` stands in `ids`, which can be thousands. Ids are hashes, so their first 8 bytes tell
/// them apart. Eight ids are compared at a time, without a branch for each, which is several times
/// faster than one whole id after the other.
fn find_id(ids: &[[u8; 32]], id: &[u8; 32]) -> Option<usize> {
    let head = |id: &[u8; 32]| u64::from_ne_bytes(*id.first_chunk().unwrap());
    let want = head(id);
    let (eights, rest) = ids.as_chunks::<8>();
    for (k, eight) in eights.iter().enumerate() {
        if eight.iter().fold(false, |hit, listed| hit | (head(listed) == want)) {
            if let Some(at) = eight.iter().position(|listed| listed == id) {
                return Some(8 * k + at);
            }
        }
    }
    rest.iter().position(|listed| listed == id).map(|at| 8 * eights.len() + at)
}

// Several at once: what stays moves once, however many go. In place: a copy of the list in the undo
// record would live as long as the transaction, once per edit.

/// Takes `leaving` out of `ids`, the rest keep their order. Returns those that were listed, each
/// with its place, front first. One pass when `leaving` is in the order of the FIFO, as an account's
/// own list of its orders gives it; else up to one pass for each.
fn take_ids(ids: &mut VecDeque<[u8; 32]>, leaving: &[[u8; 32]]) -> Vec<(usize, [u8; 32])> {
    let list = ids.make_contiguous();
    let mut taken = Vec::with_capacity(leaving.len());
    let mut from = 0;
    for id in leaving {
        let behind = find_id(&list[from..], id).map(|at| from + at);
        if let Some(at) = behind.or_else(|| find_id(&list[..from], id)) {
            taken.push((at, *id));
            from = at + 1;
        }
    }
    // In order already, unless `leaving` was not.
    taken.sort_unstable();
    taken.dedup();
    let mut len = taken.first().map_or(list.len(), |first| first.0);
    for (k, (at, _)) in taken.iter().enumerate() {
        let next = taken.get(k + 1).map_or(list.len(), |next| next.0);
        list.copy_within(at + 1..next, len);
        len += next - at - 1;
    }
    ids.truncate(len);
    taken
}

/// Inverse of [`take_ids`].
fn put_ids_back(ids: &mut VecDeque<[u8; 32]>, taken: &[(usize, [u8; 32])]) {
    let mut end = ids.len();
    ids.resize(end + taken.len(), [0; 32]);
    let list = ids.make_contiguous();
    for (k, (at, id)) in taken.iter().enumerate().rev() {
        list.copy_within(at - k..end, at + 1);
        list[*at] = *id;
        end = at - k;
    }
}

/// Batch-scoped single-initiator working-set (the "batch single-user working-set" optimization).
///
/// A batch (`batchPlaceOrders`/`batchCancelOrders` + signed) acts for exactly ONE initiator. While
/// a batch runs, the initiator's `UserAccount`, per-market `PerpPosition`, and per-market buy/sell
/// `OrderEntry` lists are held HERE — a small, cache-hot local — instead of forcing every per-item
/// read/write through the main store's large sub-maps. The lists carry the #A reservation
/// aggregates on the `PerpPosition` for free. Everything NON-initiator (makers, admin, insurance
/// fund) and the orderbook (levels / price indexes / order structs) is NOT hoisted — those keep
/// hitting the main store directly through the un-owned accessor path.
///
/// The seam is entirely inside the account/position/buy/sell accessors: when a batch is attached
/// and the accessor's subject address is the `owner`, the accessor routes to this local; otherwise
/// it falls straight through to the main sub-map. [`TypedPerpStore::flush_batch`] moves every DIRTY
/// entity's final `Slot` into the main store ONCE at end-of-batch and marks its key (→ block delta),
/// so the net write-set — and therefore the block commitment — is byte-identical to running the
/// items without the working-set.
#[derive(Clone, Debug, Default)]
struct BatchWorkingSet {
    /// The single subject address this working-set stands in for.
    owner: Address,
    /// `None` = untouched (reads fall through to main); `Some(None)` = deleted tombstone;
    /// `Some(Some(arc))` = live value.
    account: Option<Slot<UserAccount>>,
    /// Per-market positions/lists: key present = resident in the ws (cache fill OR write); absent =
    /// untouched (reads fall through to main). Carries the #A reservation aggregates on the position.
    positions: HashMap<u64, Slot<PerpPosition>>,
    buy: HashMap<u64, Slot<std::collections::VecDeque<OrderEntry>>>,
    sell: HashMap<u64, Slot<std::collections::VecDeque<OrderEntry>>>,
    /// Per-entity dirty flags: only DIRTY entities are flushed (a loaded-but-unwritten entity must
    /// not enter the block delta — that would be a spurious key = a commitment fork).
    account_dirty: bool,
    pos_dirty: HashSet<u64>,
    buy_dirty: HashSet<u64>,
    sell_dirty: HashSet<u64>,
    /// Monotonic count of ws WRITES — the working-set half of the perp write witness.
    /// Folded into [`PerpStore::write_count`] so `drive_batch`'s per-item witness sees initiator
    /// writes with no change to its logic.
    write_count: u64,
}

/// Strongly-typed off-trie store (Stage A). See the module docs.
///
/// Sub-maps hold `Arc<T>`, not owned `T` — this is what keeps every current perf property when the
/// cold path is wired (Stage B): a cross-block fill from the committed decoded store
/// (`Database::perp_load_arc` hands an `Arc`) stores the SAME Arc (zero clone); `load_*_ref`
/// zero-clone reads stay a refcount bump; and mutation goes through [`std::sync::Arc::make_mut`] —
/// clone IF shared (exactly the first-touch CoW lift), in-place thereafter. `take_delta` hands the
/// Arc back to the cross-block store without cloning.
#[derive(Clone, Debug, Default)]
pub struct TypedPerpStore {
    accounts: HashMap<Address, Slot<UserAccount>>,
    markets: HashMap<u64, Slot<Market>>,
    positions: HashMap<(Address, u64), Slot<PerpPosition>>,
    market_hots: HashMap<u64, Slot<MarketHot>>,
    buy_orders: HashMap<(Address, u64), Slot<std::collections::VecDeque<OrderEntry>>>,
    sell_orders: HashMap<(Address, u64), Slot<std::collections::VecDeque<OrderEntry>>>,
    orders: HashMap<[u8; 32], Slot<Order>>,
    bid_prices: HashMap<u64, Slot<Vec<u64>>>,
    ask_prices: HashMap<u64, Slot<Vec<u64>>>,
    bid_levels: HashMap<(u64, u64), Slot<LevelBlob>>,
    ask_levels: HashMap<(u64, u64), Slot<LevelBlob>>,
    /// Per-user set of market ids the user is active in (ascending, `<= MAX_USER_MARKETS` long).
    /// NOT hoisted into the batch working-set: it is written only on a market ENTER/LEAVE
    /// transition (rare even inside a batch), so the ws's amortization has nothing to amortize —
    /// and keeping one copy removes any chance of the ws and the main map disagreeing about
    /// membership while the batch's per-item hooks read it back.
    user_markets: HashMap<Address, Slot<Vec<u64>>>,
    /// Per-user cross legs (cross margin P4, [`CrossLegs`]): the state of every position CROSSED
    /// in force, sorted by market. NOT hoisted into the batch working-set, for `user_markets`'
    /// reasons: it is written only when a cross position moves, and one copy means the ws and the
    /// main map can never disagree while a batch's per-item hooks read it back.
    cross_legs: HashMap<Address, Slot<CrossLegs>>,
    // Stage B extends with the remaining namespaces, same patterns:
    //   bid_levels / ask_levels / bid_prices / ask_prices /
    //   market_fee_total / trade_count / position_registry / api_keys / api_key_ids /
    //   index_price / index_history / basis_window / funding_state / premium_accumulator /
    //   roles (admin/oracle/market_manager) / insurance_fund / seen_sig / seen_log
    /// The main sub-maps' write bookkeeping ([`WriteLog`]): the block's dirty set — keys written
    /// this block → the slot to read their final value from at block end, deduplicated by `B256`
    /// (a key written N times keeps one entry; the value read at block end is the last-written
    /// one), drained by [`TypedPerpStore::take_delta`] — plus the tx's undo log, its dedup epoch,
    /// and the monotonic write counter.
    log: WriteLog,
    /// Batch single-initiator working-set — `Some` only between [`Self::begin_batch`] and
    /// [`Self::flush_batch`] (i.e. for the duration of one batch call). See [`BatchWorkingSet`].
    batch: Option<BatchWorkingSet>,
    /// Users whose wallet or position state a write moved during the CURRENT perp call — the
    /// coalescing set behind the one-`AccountBalanceChanged`-per-user-per-transaction rule. Drained
    /// by the call shell on its success path (`perp_engine::storage::flush_account_snapshots`).
    ///
    /// ⚠️ **CALL-scoped, in a struct whose every OTHER field is BLOCK-scoped.** This store lives in
    /// `JournalInner.perp_live` for the whole block: `commit_tx` / `finalize` only release the undo
    /// log (`discard_tx` rolls the tx back first); the sub-maps and the dirty set survive to the
    /// end-of-block [`Self::take_delta`] harvest. A set left behind here would therefore be re-drained by the NEXT
    /// transaction and publish snapshots for a different transaction's users. Its call scope comes
    /// from [`Self::begin_call`], which the shell runs before every dispatch — NOT from the journal's
    /// tx/block boundaries, which never touch it. The precedent is `batch` above: also call-scoped,
    /// also lifecycle-managed by an explicit begin/flush pair rather than by the journal.
    ///
    /// A `BTreeMap` rather than a `HashMap` so the drain order is ascending ADDRESS order
    /// structurally — hash-map iteration order would make the log stream (and therefore every
    /// node's receipts) non-deterministic.
    ///
    /// The VALUE is the `AccountBalanceChanged.reason` the drained row will carry. It has to be
    /// recorded HERE, at marking time, because the drain itself cannot know it: by the time it runs,
    /// all it has is "this user moved". Two marks for one user in one call are joined by
    /// [`AccountUpdateReason::merge`] — see [`Self::mark_account_touched`].
    ///
    /// Deliberately NOT booked like a storage write: it is not a storage key. It enters no dirty
    /// entry and bumps no `write_count`, so it cannot reach the block delta or the commitment. Its
    /// marks ARE undo-recorded (`Undo::Touched`), so a rollback restores the set exactly.
    touched_accounts: std::collections::BTreeMap<Address, AccountUpdateReason>,
    /// Users who, during the CURRENT perp call, closed a position to flat in a way the end of the
    /// call has to SETTLE — their last position (`open_position_count` reached 0: a negative wallet
    /// is then cleared by the insurance fund, cross report Q8) or a CROSSED position while their
    /// account is in liquidation (the flag must not outlive the last cross position). The value is
    /// the market of the latest such close. Drained, with [`Self::touched_accounts`], by
    /// `perp_engine::storage::flush_account_snapshots`.
    ///
    /// CALL-scoped exactly like [`Self::touched_accounts`] (same [`Self::begin_call`] reset, same
    /// reason: a reverted call settles nothing), a `BTreeMap` for the same deterministic ascending
    /// order, and likewise NOT a storage key — no dirty entry, no `write_count`, no commitment.
    /// Undo-recorded like it (`Undo::Settle`).
    settle_accounts: std::collections::BTreeMap<Address, u64>,
    /// Moves on every change to the `markets` sub-map — a write (`market_mut`, `set_market`), a
    /// cold fill, or a rollback (which may restore any resident market) — and on nothing else;
    /// never reset. Equal values bracket a span in which no resident `Market` changed, which is how
    /// a [`CrossHealthMemo`] knows its markets still hold. Not a storage key: no dirty entry, no
    /// `write_count`, no commitment.
    market_epoch: u64,
    /// The cross health checks priced so far in the CURRENT perp call, per user
    /// ([`CrossHealthMemo`]). CALL-scoped like [`Self::touched_accounts`] (the same
    /// [`Self::begin_call`] reset), so the `Arc`s it holds — which make the next write of those
    /// legs clone them — never outlive the call that took them. Not a storage key: no dirty entry,
    /// no `write_count`, no commitment; iteration order never matters (lookups only). A pure cache,
    /// so a rollback simply clears it.
    cross_health_memo: HashMap<Address, CrossHealthMemo>,
    /// ADL rankings run so far in the CURRENT perp call — the memo above is kept only from the
    /// second one on (`perp_engine::risk::adl`), so a call that ranks once pays nothing
    /// for it. CALL-scoped (the same [`Self::begin_call`] reset); not a storage key.
    adl_rankings: u32,
    /// v46 B (`docs/perpdex-v46-spec.md` Q33): while `Some`, a best-quote change only NOTES its
    /// market here instead of recording a mid-price sample, and the call that opened the scope
    /// (`modifyOrders(+Signed)`, `modifyOrder(+Signed)`) records one sample per noted market,
    /// ascending, from the final book. `None` = no scope open, the normal case. CALL-scoped (the
    /// same [`Self::begin_call`] reset), so a reverted call leaves nothing behind; a `BTreeSet` so
    /// the order is deterministic. Not a storage key: no dirty entry, no `write_count`, no
    /// commitment.
    deferred_mid_samples: Option<std::collections::BTreeSet<u64>>,
    /// v46 C (`docs/perpdex-v46-spec.md` Q47, C4): the accounts the stale-price guard's
    /// account-wide walk (`perp_engine::margin::view::stale_cross_market`) found WITHOUT a stale
    /// cross market in the CURRENT perp call, each with the block time it was judged at. Only the
    /// NEGATIVE verdict is kept: within a call no member becomes stale (the block time is fixed and
    /// no user call writes a mark), and a member added by the call is a market an order just passed
    /// the own-market check on — fresh. A positive verdict is never cached: an earlier item (a
    /// close, a modify's cancel) can take the stale member out. CALL-scoped (the same
    /// [`Self::begin_call`] reset) and cleared by a rollback too (a pure cache, like the
    /// cross-health memo); a handful of entries (one per account a call places for), searched
    /// linearly. Not a storage key: no dirty entry, no `write_count`, no commitment.
    stale_cross_none: Vec<(Address, u64)>,
    /// Writes of the CURRENT perp call that its handler expects the call shell to roll back with
    /// the call ([`Self::declare_rollback`]). CALL-scoped (the same [`Self::begin_call`] reset).
    /// Not a storage key: no dirty entry, no `write_count`, no commitment.
    declared_rollback: u64,
}

impl TypedPerpStore {
    // Every state-changing accessor books its write through [`WriteLog`] (`touch`, or `put` /
    // `snap` around it): dirty-set entry (delta membership) + write counter + undo record — the
    // typed-store analogue of the overlay's `store_bytes` bookkeeping.

    // ── per-user account ───────────────────────────────────────────────────────
    /// Three-state read of a user's account (see [`Resident`]).
    #[inline]
    pub fn account(&self, user: Address) -> Resident<'_, UserAccount> {
        // Batch working-set guard: the initiator reads its own account from the ws first. A ws-miss
        // (untouched) falls through to main — reads never seed (they are `&self`); the first WRITE
        // seeds the ws, and every read then checks the ws first, so the two copies never diverge.
        if let Some(b) = self.batch.as_ref() {
            if b.owner == user {
                if let Some(slot) = b.account.as_ref() {
                    return match slot {
                        Some(a) => Resident::Hit(a.as_ref()),
                        None => Resident::Deleted,
                    };
                }
            }
        }
        match self.accounts.get(&user) {
            None => Resident::Miss,
            Some(None) => Resident::Deleted,
            Some(Some(a)) => Resident::Hit(a.as_ref()),
        }
    }

    /// `&mut` access marks the key dirty (conservative: any mutable borrow is a potential write,
    /// matching the current `get_struct_mut` write-count semantics). CoW: clones the value iff
    /// the Arc is shared (first write after a cold fill), in-place thereafter. `None` for a
    /// missing OR deleted entry (mutating either is a caller bug; callers materialize first).
    #[inline]
    pub fn account_mut(&mut self, user: Address) -> Option<&mut UserAccount> {
        // Batch working-set guard: route the initiator's mutation to the ws. Seed from main if the
        // ws slot is still untouched (defensive — every write is preceded by a read, but the read
        // does not seed). A ws write bumps the ws write_count + dirty flag, NOT `self.*`.
        if self.batch.as_ref().is_some_and(|b| b.owner == user) {
            // Seed from main ONLY when the ws slot is still untouched — guarding the clone behind
            // `is_none` avoids an Arc bump on every repeat initiator write (the exact cost this
            // working-set exists to remove). `self.accounts` / `self.batch` are disjoint fields.
            let main = self.accounts.get(&user);
            let b = self.batch.as_mut().unwrap();
            if b.account.is_none() {
                if let Some(slot) = main {
                    b.account = Some(slot.clone());
                }
            }
            return match b.account.as_mut() {
                Some(Some(a)) => {
                    b.write_count += 1;
                    b.account_dirty = true;
                    Some(Arc::make_mut(a))
                }
                _ => None,
            };
        }
        match self.accounts.get_mut(&user) {
            Some(Some(a)) => {
                // Disjoint-field borrows: `a` holds `accounts`, the booking `log`.
                self.log.snap(StoreSlot::Account(user), a, |p| PrevSlot::Account(user, p));
                Some(Arc::make_mut(a))
            }
            _ => None,
        }
    }

    /// Zero-clone shared read for the `load_*_ref` path: hands back the sub-map's Arc (refcount
    /// bump). Same three states as [`Self::account`], flattened: `Some(arc)` = hit; `None` covers
    /// BOTH deleted and miss — callers needing the distinction use [`Self::account`] first.
    #[inline]
    pub fn account_arc(&self, user: Address) -> Option<Arc<UserAccount>> {
        if let Some(b) = self.batch.as_ref() {
            if b.owner == user {
                if let Some(slot) = b.account.as_ref() {
                    return slot.clone();
                }
            }
        }
        self.accounts.get(&user).and_then(|s| s.clone())
    }

    /// Cold-fill from the cross-block committed store: stores the SAME Arc (zero clone) WITHOUT
    /// marking dirty — a fill is a cache event, not a write (exactly `cache_put` semantics; a
    /// dirty mark here would inject a spurious key into the block delta = commitment fork).
    /// `None` caches ABSENCE (repeated missing-key loads stop re-probing the DB; not a tombstone —
    /// no dirty mark, so nothing is emitted at block end). Never overwrites an existing entry
    /// (write-wins, mirroring `cache_put`).
    #[inline]
    pub fn fill_account(&mut self, user: Address, value: Option<Arc<UserAccount>>) {
        // Batch working-set guard: cache the initiator's cold fill in the ws (no dirty, no
        // write_count — a fill is a cache event). Never overwrite (write-wins, like the main path).
        if let Some(b) = self.batch.as_mut() {
            if b.owner == user {
                if b.account.is_none() {
                    b.account = Some(value);
                }
                return;
            }
        }
        self.accounts.entry(user).or_insert(value);
    }

    /// Inserts/overwrites a user's account and marks its key dirty.
    #[inline]
    pub fn set_account(&mut self, user: Address, value: UserAccount) {
        if let Some(b) = self.batch.as_mut() {
            if b.owner == user {
                b.account = Some(Some(Arc::new(value)));
                b.account_dirty = true;
                b.write_count += 1;
                return;
            }
        }
        self.log.put(
            &mut self.accounts,
            user,
            StoreSlot::Account(user),
            Some(Arc::new(value)),
            |p| PrevSlot::Account(user, p),
        );
    }

    /// Removes a user's account: leaves a resident tombstone (reads → [`Resident::Deleted`]) and
    /// marks the key dirty (block-end delta emits empty bytes).
    #[inline]
    pub fn remove_account(&mut self, user: Address) {
        if let Some(b) = self.batch.as_mut() {
            if b.owner == user {
                b.account = Some(None);
                b.account_dirty = true;
                b.write_count += 1;
                return;
            }
        }
        self.log.put(&mut self.accounts, user, StoreSlot::Account(user), None, |p| {
            PrevSlot::Account(user, p)
        });
    }

    // ── per-market config ────────────────────────────────────────────────────
    /// Three-state read of a market's config (see [`Resident`]).
    #[inline]
    pub fn market(&self, market_id: u64) -> Resident<'_, Market> {
        match self.markets.get(&market_id) {
            None => Resident::Miss,
            Some(None) => Resident::Deleted,
            Some(Some(m)) => Resident::Hit(m.as_ref()),
        }
    }

    /// Mutable market access; marks its key dirty (see [`Self::account_mut`]).
    #[inline]
    pub fn market_mut(&mut self, market_id: u64) -> Option<&mut Market> {
        match self.markets.get_mut(&market_id) {
            Some(Some(m)) => {
                // Disjoint-field borrows: `m` holds `markets`, the booking `log`.
                self.log
                    .snap(StoreSlot::Market(market_id), m, |p| PrevSlot::Market(market_id, p));
                self.market_epoch += 1;
                Some(Arc::make_mut(m))
            }
            _ => None,
        }
    }

    /// Zero-clone shared read (Arc bump); `None` covers deleted AND miss (see [`Self::account_arc`]).
    #[inline]
    pub fn market_arc(&self, market_id: u64) -> Option<Arc<Market>> {
        self.markets.get(&market_id).and_then(|s| s.clone())
    }

    /// Cold-fill (cache semantics, no dirty mark; see [`Self::fill_account`]).
    #[inline]
    pub fn fill_market(&mut self, market_id: u64, value: Option<Arc<Market>>) {
        self.market_epoch += 1;
        self.markets.entry(market_id).or_insert(value);
    }

    /// Inserts/overwrites a market and marks its key dirty.
    #[inline]
    pub fn set_market(&mut self, market_id: u64, value: Market) {
        self.market_epoch += 1;
        self.log.put(
            &mut self.markets,
            market_id,
            StoreSlot::Market(market_id),
            Some(Arc::new(value)),
            |p| PrevSlot::Market(market_id, p),
        );
    }

    /// The market sub-map's change counter (see [`CrossHealthMemo`]).
    #[inline]
    pub fn market_epoch(&self) -> u64 {
        self.market_epoch
    }

    // ── per-(user, market) position ──────────────────────────────────────────
    /// Three-state read of a user's position in a market (see [`Resident`]).
    #[inline]
    pub fn position(&self, user: Address, market_id: u64) -> Resident<'_, PerpPosition> {
        if let Some(b) = self.batch.as_ref() {
            if b.owner == user {
                if let Some(slot) = b.positions.get(&market_id) {
                    return match slot {
                        Some(p) => Resident::Hit(p.as_ref()),
                        None => Resident::Deleted,
                    };
                }
            }
        }
        match self.positions.get(&(user, market_id)) {
            None => Resident::Miss,
            Some(None) => Resident::Deleted,
            Some(Some(p)) => Resident::Hit(p.as_ref()),
        }
    }

    /// Mutable position access; marks its key dirty (see [`Self::account_mut`]).
    #[inline]
    pub fn position_mut(&mut self, user: Address, market_id: u64) -> Option<&mut PerpPosition> {
        if self.batch.as_ref().is_some_and(|b| b.owner == user) {
            // Read the main seed FIRST (owned clone = Arc bump) so the disjoint `self.positions` and
            // `self.batch` field borrows never overlap; then a single short-chain ws borrow. Seed
            // only when main is RESIDENT (`Some(_)`) — an absent main must leave the ws non-resident
            // so a later read still Misses to the cold path (not a spurious Deleted tombstone).
            let main = self.positions.get(&(user, market_id));
            let b = self.batch.as_mut().unwrap();
            if !b.positions.contains_key(&market_id) {
                // Clone (Arc bump) ONLY when seeding — not on every repeat initiator write.
                if let Some(slot) = main {
                    b.positions.insert(market_id, slot.clone());
                }
            }
            return match b.positions.get_mut(&market_id) {
                Some(Some(p)) => {
                    b.pos_dirty.insert(market_id);
                    b.write_count += 1;
                    Some(Arc::make_mut(p))
                }
                _ => None,
            };
        }
        match self.positions.get_mut(&(user, market_id)) {
            Some(Some(p)) => {
                // Disjoint-field borrows: `p` holds `positions`, the booking `log`.
                self.log.snap(StoreSlot::Position(user, market_id), p, |prev| {
                    PrevSlot::Position(user, market_id, prev)
                });
                Some(Arc::make_mut(p))
            }
            _ => None,
        }
    }

    /// Zero-clone shared read (Arc bump); `None` covers deleted AND miss (see [`Self::account_arc`]).
    #[inline]
    pub fn position_arc(&self, user: Address, market_id: u64) -> Option<Arc<PerpPosition>> {
        if let Some(b) = self.batch.as_ref() {
            if b.owner == user {
                if let Some(slot) = b.positions.get(&market_id) {
                    return slot.clone();
                }
            }
        }
        self.positions.get(&(user, market_id)).and_then(|s| s.clone())
    }

    /// Cold-fill (cache semantics, no dirty mark; see [`Self::fill_account`]).
    #[inline]
    pub fn fill_position(
        &mut self,
        user: Address,
        market_id: u64,
        value: Option<Arc<PerpPosition>>,
    ) {
        if let Some(b) = self.batch.as_mut() {
            if b.owner == user {
                b.positions.entry(market_id).or_insert(value);
                return;
            }
        }
        self.positions.entry((user, market_id)).or_insert(value);
    }

    /// Inserts/overwrites a position and marks its key dirty.
    #[inline]
    pub fn set_position(&mut self, user: Address, market_id: u64, value: PerpPosition) {
        if let Some(b) = self.batch.as_mut() {
            if b.owner == user {
                b.positions.insert(market_id, Some(Arc::new(value)));
                b.pos_dirty.insert(market_id);
                b.write_count += 1;
                return;
            }
        }
        self.log.put(
            &mut self.positions,
            (user, market_id),
            StoreSlot::Position(user, market_id),
            Some(Arc::new(value)),
            |p| PrevSlot::Position(user, market_id, p),
        );
    }

    /// Removes a position: resident tombstone + dirty mark (delta emits empty bytes).
    #[inline]
    pub fn remove_position(&mut self, user: Address, market_id: u64) {
        if let Some(b) = self.batch.as_mut() {
            if b.owner == user {
                b.positions.insert(market_id, None);
                b.pos_dirty.insert(market_id);
                b.write_count += 1;
                return;
            }
        }
        self.log.put(
            &mut self.positions,
            (user, market_id),
            StoreSlot::Position(user, market_id),
            None,
            |p| PrevSlot::Position(user, market_id, p),
        );
    }

    // ── per-market hot scalars (MarketHot) ──────────────────────────────────
    /// Three-state read (see [`Resident`]).
    #[inline]
    pub fn market_hot(&self, market_id: u64) -> Resident<'_, MarketHot> {
        match self.market_hots.get(&market_id) {
            None => Resident::Miss,
            Some(None) => Resident::Deleted,
            Some(Some(h)) => Resident::Hit(h.as_ref()),
        }
    }

    /// Mutable access; marks dirty (see [`Self::account_mut`]).
    ///
    /// Booked as a snapshot like every `&mut` accessor (one per epoch and key), but the record
    /// holds the previous value BY VALUE ([`Undo::HotValue`]: `MarketHot` is five `Copy` `u64`s)
    /// rather than a second `Arc` — so `Arc::make_mut` mutates in place and copies only a shared
    /// value (a cold fill), as before the undo log existed.
    #[inline]
    pub fn market_hot_mut(&mut self, market_id: u64) -> Option<&mut MarketHot> {
        match self.market_hots.get_mut(&market_id) {
            Some(Some(h)) => {
                // Disjoint-field borrows: `h` holds `market_hots`, the booking `log`.
                if let Some(prev_dirty) = self.log.touch(StoreSlot::MarketHot(market_id), true) {
                    let prev = **h;
                    self.log.undo.push(Undo::HotValue { prev_dirty, market: market_id, prev });
                }
                Some(Arc::make_mut(h))
            }
            _ => None,
        }
    }

    /// Inserts/overwrites and marks dirty.
    #[inline]
    pub fn set_market_hot(&mut self, market_id: u64, value: MarketHot) {
        self.log.put(
            &mut self.market_hots,
            market_id,
            StoreSlot::MarketHot(market_id),
            Some(Arc::new(value)),
            |p| PrevSlot::MarketHot(market_id, p),
        );
    }

    /// Cold-fill (cache semantics, no dirty mark; see [`Self::fill_account`]).
    #[inline]
    pub fn fill_market_hot(&mut self, market_id: u64, value: Option<Arc<MarketHot>>) {
        self.market_hots.entry(market_id).or_insert(value);
    }

    // ── per-(user, market) order-entry lists (bord / sord) ──────────────────
    /// Three-state read of the buy-order list (see [`Resident`]).
    #[inline]
    pub fn buy_orders(&self, user: Address, market_id: u64) -> Resident<'_, std::collections::VecDeque<OrderEntry>> {
        if let Some(b) = self.batch.as_ref() {
            if b.owner == user {
                if let Some(slot) = b.buy.get(&market_id) {
                    return match slot {
                        Some(v) => Resident::Hit(v.as_ref()),
                        None => Resident::Deleted,
                    };
                }
            }
        }
        match self.buy_orders.get(&(user, market_id)) {
            None => Resident::Miss,
            Some(None) => Resident::Deleted,
            Some(Some(v)) => Resident::Hit(v.as_ref()),
        }
    }

    /// Zero-clone shared read (Arc bump); `None` covers deleted AND miss.
    #[inline]
    pub fn buy_orders_arc(&self, user: Address, market_id: u64) -> Option<Arc<std::collections::VecDeque<OrderEntry>>> {
        if let Some(b) = self.batch.as_ref() {
            if b.owner == user {
                if let Some(slot) = b.buy.get(&market_id) {
                    return slot.clone();
                }
            }
        }
        self.buy_orders.get(&(user, market_id)).and_then(|s| s.clone())
    }

    /// Inserts/overwrites and marks dirty. NOTE: an EMPTY list is a legitimate stored value
    /// (encodes to msgpack `0x90`, key stays present) — never converted to a delete.
    #[inline]
    pub fn set_buy_orders(&mut self, user: Address, market_id: u64, value: std::collections::VecDeque<OrderEntry>) {
        if let Some(b) = self.batch.as_mut() {
            if b.owner == user {
                b.buy.insert(market_id, Some(Arc::new(value)));
                b.buy_dirty.insert(market_id);
                b.write_count += 1;
                return;
            }
        }
        self.log.put(
            &mut self.buy_orders,
            (user, market_id),
            StoreSlot::BuyOrders(user, market_id),
            Some(Arc::new(value)),
            |p| PrevSlot::BuyOrders(user, market_id, p),
        );
    }

    /// Cold-fill (cache semantics, no dirty mark).
    #[inline]
    pub fn fill_buy_orders(
        &mut self,
        user: Address,
        market_id: u64,
        value: Option<Arc<std::collections::VecDeque<OrderEntry>>>,
    ) {
        if let Some(b) = self.batch.as_mut() {
            if b.owner == user {
                b.buy.entry(market_id).or_insert(value);
                return;
            }
        }
        self.buy_orders.entry((user, market_id)).or_insert(value);
    }

    /// Three-state read of the sell-order list (see [`Resident`]).
    #[inline]
    pub fn sell_orders(&self, user: Address, market_id: u64) -> Resident<'_, std::collections::VecDeque<OrderEntry>> {
        if let Some(b) = self.batch.as_ref() {
            if b.owner == user {
                if let Some(slot) = b.sell.get(&market_id) {
                    return match slot {
                        Some(v) => Resident::Hit(v.as_ref()),
                        None => Resident::Deleted,
                    };
                }
            }
        }
        match self.sell_orders.get(&(user, market_id)) {
            None => Resident::Miss,
            Some(None) => Resident::Deleted,
            Some(Some(v)) => Resident::Hit(v.as_ref()),
        }
    }

    /// Zero-clone shared read (Arc bump); `None` covers deleted AND miss.
    #[inline]
    pub fn sell_orders_arc(&self, user: Address, market_id: u64) -> Option<Arc<std::collections::VecDeque<OrderEntry>>> {
        if let Some(b) = self.batch.as_ref() {
            if b.owner == user {
                if let Some(slot) = b.sell.get(&market_id) {
                    return slot.clone();
                }
            }
        }
        self.sell_orders.get(&(user, market_id)).and_then(|s| s.clone())
    }

    /// Inserts/overwrites and marks dirty (empty list stays a stored `0x90`, see buy side).
    #[inline]
    pub fn set_sell_orders(&mut self, user: Address, market_id: u64, value: std::collections::VecDeque<OrderEntry>) {
        if let Some(b) = self.batch.as_mut() {
            if b.owner == user {
                b.sell.insert(market_id, Some(Arc::new(value)));
                b.sell_dirty.insert(market_id);
                b.write_count += 1;
                return;
            }
        }
        self.log.put(
            &mut self.sell_orders,
            (user, market_id),
            StoreSlot::SellOrders(user, market_id),
            Some(Arc::new(value)),
            |p| PrevSlot::SellOrders(user, market_id, p),
        );
    }

    /// Cold-fill (cache semantics, no dirty mark).
    #[inline]
    pub fn fill_sell_orders(
        &mut self,
        user: Address,
        market_id: u64,
        value: Option<Arc<std::collections::VecDeque<OrderEntry>>>,
    ) {
        if let Some(b) = self.batch.as_mut() {
            if b.owner == user {
                b.sell.entry(market_id).or_insert(value);
                return;
            }
        }
        self.sell_orders.entry((user, market_id)).or_insert(value);
    }

    // ── Order-list ops (op-specific mutators) ───────────────────────────────────
    // A per-(user, market, side) `OrderEntry` list (≤ 200 entries) is edited ONLY through these ops
    // (or replaced whole by `set_*_orders`), never through a raw `&mut VecDeque`: each op names its
    // exact edit — insert at, remove at — so the undo log records the inverse of the edit
    // (`Undo::List`) instead of a snapshot of the list. They do exactly what the former
    // `buy_orders_mut`/`sell_orders_mut` plus a closure did:
    //
    // * the batch working-set's owner is routed to the ws (seeded from main only while the ws slot
    //   is untouched and main is resident; ws dirty flag + ws write count; never undo-recorded),
    //   everyone else to a LIVE resident main list (dirty mark + write count + inverse record);
    // * the mark and the count land BEFORE the edit, so a failed locate still leaves the key marked
    //   (+1 write) — the side effect the `[INVARIANT] … not found during cancel` path has always had
    //   (recorded as `ListOp::Touched`, whose undo restores only the dirty entry);
    // * `None` = the list is not live-resident (miss, tombstone, cold-absent): nothing is marked
    //   and the caller takes the load → edit → `set_*_orders` path.

    /// The batch working-set half: the owner's live ws list, seeded from main only when the ws slot
    /// is untouched and main is RESIDENT (a resident tombstone seeds a tombstone; an absent main
    /// leaves the ws non-resident so a later read still Misses to the cold path). Bumps the ws
    /// dirty flag + write count iff the list is live. Clones (an Arc bump) only when seeding.
    #[inline]
    fn ws_orders_mut(
        &mut self,
        side: Side,
        user: Address,
        market_id: u64,
    ) -> Option<&mut std::collections::VecDeque<OrderEntry>> {
        let main = match side {
            Side::Buy => self.buy_orders.get(&(user, market_id)),
            Side::Sell => self.sell_orders.get(&(user, market_id)),
        };
        let b = self.batch.as_mut()?;
        let (lists, dirty) = match side {
            Side::Buy => (&mut b.buy, &mut b.buy_dirty),
            Side::Sell => (&mut b.sell, &mut b.sell_dirty),
        };
        if !lists.contains_key(&market_id) {
            if let Some(slot) = main {
                lists.insert(market_id, slot.clone());
            }
        }
        match lists.get_mut(&market_id) {
            Some(Some(v)) => {
                dirty.insert(market_id);
                b.write_count += 1;
                Some(Arc::make_mut(v))
            }
            _ => None,
        }
    }

    /// Runs `edit` on `user`'s `side` list in `market_id`: the ws list for the batch owner (not
    /// recorded), else the LIVE resident main list — booked BEFORE the edit (dirty mark + write
    /// count; CoW: clones iff the Arc is shared, in place after) and undo-recorded with the
    /// [`ListOp`] `edit` reports. `None` (nothing booked) when that list is not live-resident.
    #[inline]
    fn orders_op<R>(
        &mut self,
        side: Side,
        user: Address,
        market_id: u64,
        edit: impl FnOnce(&mut std::collections::VecDeque<OrderEntry>) -> (R, ListOp),
    ) -> Option<R> {
        if self.batch.as_ref().is_some_and(|b| b.owner == user) {
            return self.ws_orders_mut(side, user, market_id).map(|list| edit(list).0);
        }
        let map = match side {
            Side::Buy => &mut self.buy_orders,
            Side::Sell => &mut self.sell_orders,
        };
        match map.get_mut(&(user, market_id)) {
            Some(Some(v)) => {
                // Disjoint-field borrows: `v` holds the order-list map, the booking `log`.
                let rec = self.log.touch(StoreSlot::orders(side, user, market_id), false);
                let (r, op) = edit(Arc::make_mut(v));
                if let Some(prev_dirty) = rec {
                    self.log.undo.push(Undo::List { prev_dirty, side, user, market: market_id, op });
                }
                Some(r)
            }
            _ => None,
        }
    }

    /// Inserts `entry` into `user`'s live `side` list in `market_id` at `locate(&list)` (marks the
    /// key — see the section notes). Returns `Some(was_active)` (the list held an entry before), or
    /// `None` when the list is not live-resident: nothing is marked, and the caller inserts on the
    /// load → `set_*_orders` path instead.
    #[inline]
    pub fn orders_insert(
        &mut self,
        side: Side,
        user: Address,
        market_id: u64,
        locate: &impl Fn(&std::collections::VecDeque<OrderEntry>) -> usize,
        entry: OrderEntry,
    ) -> Option<bool> {
        self.orders_op(side, user, market_id, |list| {
            let was_active = !list.is_empty();
            let at = locate(list);
            list.insert(at, entry);
            (was_active, ListOp::Inserted(at))
        })
    }

    /// Removes the entry at `locate(&list)` from `user`'s live `side` list in `market_id` (marks the
    /// key BEFORE locating — a failed locate leaves the list untouched but the key marked, +1
    /// write, exactly the old fast path). Returns `Some((was_active, removed, now_active))`, where
    /// `removed` is the entry or `locate`'s error; `None` when the list is not live-resident
    /// (nothing marked: the caller takes the load → `set_*_orders` path).
    #[inline]
    pub fn orders_remove<E>(
        &mut self,
        side: Side,
        user: Address,
        market_id: u64,
        locate: &impl Fn(&std::collections::VecDeque<OrderEntry>) -> Result<usize, E>,
    ) -> Option<(bool, Result<OrderEntry, E>, bool)> {
        self.orders_op(side, user, market_id, |list| {
            let was_active = !list.is_empty();
            let (removed, op) = match locate(list) {
                Ok(idx) => {
                    let entry = list.remove(idx).expect("a located order-list index is in bounds");
                    (Ok(entry), ListOp::Removed { idx, entry })
                }
                Err(e) => (Err(e), ListOp::Touched),
            };
            ((was_active, removed, !list.is_empty()), op)
        })
    }

    // ── per-order records (delete-on-terminal) ──────────────────────────────
    /// Three-state read (see [`Resident`]). `Deleted` is load-bearing here: delete-on-terminal
    /// removes the record in-block, and getOrder must see not-found, not the stale committed row.
    #[inline]
    pub fn order(&self, order_id: &[u8; 32]) -> Resident<'_, Order> {
        match self.orders.get(order_id) {
            None => Resident::Miss,
            Some(None) => Resident::Deleted,
            Some(Some(o)) => Resident::Hit(o.as_ref()),
        }
    }

    /// Zero-clone shared read (Arc bump); `None` covers deleted AND miss.
    #[inline]
    pub fn order_arc(&self, order_id: &[u8; 32]) -> Option<Arc<Order>> {
        self.orders.get(order_id).and_then(|s| s.clone())
    }

    /// Inserts/overwrites and marks dirty.
    #[inline]
    pub fn set_order(&mut self, order_id: &[u8; 32], value: Order) {
        let id = *order_id;
        self.log.put(&mut self.orders, id, StoreSlot::Order(id), Some(Arc::new(value)), |p| {
            PrevSlot::Order(id, p)
        });
    }

    /// Deletes the record (delete-on-terminal): resident tombstone + dirty mark → the delta emits
    /// empty bytes (the store DELETE convention).
    #[inline]
    pub fn remove_order(&mut self, order_id: &[u8; 32]) {
        let id = *order_id;
        self.log.put(&mut self.orders, id, StoreSlot::Order(id), None, |p| PrevSlot::Order(id, p));
    }

    /// Cold-fill (cache semantics, no dirty mark).
    #[inline]
    pub fn fill_order(&mut self, order_id: &[u8; 32], value: Option<Arc<Order>>) {
        self.orders.entry(*order_id).or_insert(value);
    }

    // ── per-market active price levels (bidp / askp), sorted Vec<u64> ────────
    /// Three-state read of the bid price index (see [`Resident`]).
    #[inline]
    pub fn bid_prices(&self, market_id: u64) -> Resident<'_, Vec<u64>> {
        match self.bid_prices.get(&market_id) {
            None => Resident::Miss,
            Some(None) => Resident::Deleted,
            Some(Some(v)) => Resident::Hit(v.as_ref()),
        }
    }

    /// Zero-clone shared read (Arc bump); `None` covers deleted AND miss.
    #[inline]
    pub fn bid_prices_arc(&self, market_id: u64) -> Option<Arc<Vec<u64>>> {
        self.bid_prices.get(&market_id).and_then(|s| s.clone())
    }

    /// Inserts/overwrites the whole index and marks dirty.
    #[inline]
    pub fn set_bid_prices(&mut self, market_id: u64, value: Vec<u64>) {
        self.log.put(
            &mut self.bid_prices,
            market_id,
            StoreSlot::BidPrices(market_id),
            Some(Arc::new(value)),
            |p| PrevSlot::BidPrices(market_id, p),
        );
    }

    /// Cold-fill (cache semantics, no dirty mark).
    #[inline]
    pub fn fill_bid_prices(&mut self, market_id: u64, value: Option<Arc<Vec<u64>>>) {
        self.bid_prices.entry(market_id).or_insert(value);
    }

    /// Three-state read of the ask price index (see [`Resident`]).
    #[inline]
    pub fn ask_prices(&self, market_id: u64) -> Resident<'_, Vec<u64>> {
        match self.ask_prices.get(&market_id) {
            None => Resident::Miss,
            Some(None) => Resident::Deleted,
            Some(Some(v)) => Resident::Hit(v.as_ref()),
        }
    }

    /// Zero-clone shared read (Arc bump); `None` covers deleted AND miss.
    #[inline]
    pub fn ask_prices_arc(&self, market_id: u64) -> Option<Arc<Vec<u64>>> {
        self.ask_prices.get(&market_id).and_then(|s| s.clone())
    }

    /// Inserts/overwrites the whole index and marks dirty.
    #[inline]
    pub fn set_ask_prices(&mut self, market_id: u64, value: Vec<u64>) {
        self.log.put(
            &mut self.ask_prices,
            market_id,
            StoreSlot::AskPrices(market_id),
            Some(Arc::new(value)),
            |p| PrevSlot::AskPrices(market_id, p),
        );
    }

    /// Cold-fill (cache semantics, no dirty mark).
    #[inline]
    pub fn fill_ask_prices(&mut self, market_id: u64, value: Option<Arc<Vec<u64>>>) {
        self.ask_prices.entry(market_id).or_insert(value);
    }

    // ── Price-index ops (op-specific mutators) ──────────────────────────────────
    // A price index (up to ~20k levels) is edited ONLY through these two ops (or replaced whole by
    // `set_*_prices`): each names its exact edit, so the undo log records the inverse
    // (`Undo::Prices`: the price, plus the entry's prior residency) instead of a snapshot of the
    // index. The caller has made the index resident first (cold fill).

    /// The `side` price-index sub-map.
    #[inline]
    fn prices_map(&mut self, side: Side) -> &mut HashMap<u64, Slot<Vec<u64>>> {
        match side {
            Side::Buy => &mut self.bid_prices,
            Side::Sell => &mut self.ask_prices,
        }
    }

    /// Inserts `price` into the `side` index of `market_id`; returns whether it was newly inserted.
    ///
    /// A CONDITIONAL write: only a real insert marks the key (+1 write) and is recorded — an index
    /// that already holds the price is binary-searched BEFORE any `Arc::make_mut`, so a no-op
    /// insert mutates, clones, marks and records nothing (a shared index is not copied for
    /// nothing). A tombstone / cold-absent slot materializes as an empty index, which always takes
    /// the insert.
    #[inline]
    pub fn prices_insert(&mut self, side: Side, market_id: u64, price: u64) -> bool {
        let map = match side {
            Side::Buy => &mut self.bid_prices,
            Side::Sell => &mut self.ask_prices,
        };
        let (prev_shape, slot) = resident_entry(map, market_id);
        let at = match slot.as_deref().map(|v| v.binary_search(&price)) {
            Some(Ok(_)) => return false,
            Some(Err(at)) => at,
            None => 0,
        };
        Arc::make_mut(slot.get_or_insert_with(|| Arc::new(Vec::new()))).insert(at, price);
        if let Some(prev_dirty) = self.log.touch(StoreSlot::prices(side, market_id), false) {
            self.log.undo.push(Undo::Prices {
                prev_dirty,
                side,
                market: market_id,
                prev_shape,
                op: PriceOp::Inserted(price),
            });
        }
        true
    }

    /// Removes `price` from the `side` index of `market_id`; returns whether it was present.
    ///
    /// An UNCONDITIONAL write, like the load → remove → save it replaced: the key is marked (+1
    /// write) and recorded even when the price is absent, a tombstone / cold-absent slot
    /// materializes as an empty index, and a shared index is lifted (copy-on-write).
    #[inline]
    pub fn prices_remove(&mut self, side: Side, market_id: u64, price: u64) -> bool {
        let rec = self.log.touch(StoreSlot::prices(side, market_id), false);
        let map = match side {
            Side::Buy => &mut self.bid_prices,
            Side::Sell => &mut self.ask_prices,
        };
        let (prev_shape, slot) = resident_entry(map, market_id);
        let was_present =
            sorted_remove(Arc::make_mut(slot.get_or_insert_with(|| Arc::new(Vec::new()))), price);
        if let Some(prev_dirty) = rec {
            self.log.undo.push(Undo::Prices {
                prev_dirty,
                side,
                market: market_id,
                prev_shape,
                op: PriceOp::Removed { price, was_present },
            });
        }
        was_present
    }

    // ── per-(market, price) level FIFO blobs (bidl / askl), RAW pack_level codec ──
    // NOTE: LevelBlob is NOT msgpack — take_delta serializes it via `pack_level`, where
    // `count == 0` packs to EMPTY bytes = the delete convention. So a level is empty as a tombstone
    // (its last order left, `level_remove`) and as a blob with count 0 (a match walk consumed it,
    // `set_*_level`) alike. A tombstone or cold-absent level (fill None) reads as an empty default
    // blob, same as `unpack_level("")`.

    /// Resident level blob (`None` = not resident this block → cold path).
    #[inline]
    pub fn bid_level(&self, market_id: u64, price: u64) -> Option<&LevelBlob> {
        self.bid_levels
            .get(&(market_id, price))
            .and_then(|s| s.as_deref())
    }

    /// Zero-clone shared read (Arc bump); `None` = not resident (miss/cold-absent).
    #[inline]
    pub fn bid_level_arc(&self, market_id: u64, price: u64) -> Option<Arc<LevelBlob>> {
        self.bid_levels.get(&(market_id, price)).and_then(|s| s.clone())
    }

    /// Whether the key is resident this block (Some slot present), regardless of live/absent.
    #[inline]
    pub fn bid_level_resident(&self, market_id: u64, price: u64) -> bool {
        self.bid_levels.contains_key(&(market_id, price))
    }

    /// Inserts/overwrites the level blob and marks dirty.
    #[inline]
    pub fn set_bid_level(&mut self, market_id: u64, price: u64, value: LevelBlob) {
        self.log.put(
            &mut self.bid_levels,
            (market_id, price),
            StoreSlot::BidLevel(market_id, price),
            Some(Arc::new(value)),
            |p| PrevSlot::BidLevel(market_id, price, p),
        );
    }

    /// Cold-fill (cache semantics, no dirty mark).
    #[inline]
    pub fn fill_bid_level(&mut self, market_id: u64, price: u64, value: Option<Arc<LevelBlob>>) {
        self.bid_levels.entry((market_id, price)).or_insert(value);
    }

    /// Resident ask level blob (`None` = not resident). See bid side.
    #[inline]
    pub fn ask_level(&self, market_id: u64, price: u64) -> Option<&LevelBlob> {
        self.ask_levels
            .get(&(market_id, price))
            .and_then(|s| s.as_deref())
    }

    /// Zero-clone shared read (Arc bump). See bid side.
    #[inline]
    pub fn ask_level_arc(&self, market_id: u64, price: u64) -> Option<Arc<LevelBlob>> {
        self.ask_levels.get(&(market_id, price)).and_then(|s| s.clone())
    }

    /// Whether the ask level key is resident this block. See bid side.
    #[inline]
    pub fn ask_level_resident(&self, market_id: u64, price: u64) -> bool {
        self.ask_levels.contains_key(&(market_id, price))
    }

    /// Inserts/overwrites and marks dirty. See bid side.
    #[inline]
    pub fn set_ask_level(&mut self, market_id: u64, price: u64, value: LevelBlob) {
        self.log.put(
            &mut self.ask_levels,
            (market_id, price),
            StoreSlot::AskLevel(market_id, price),
            Some(Arc::new(value)),
            |p| PrevSlot::AskLevel(market_id, price, p),
        );
    }

    /// Cold-fill (cache semantics, no dirty mark). See bid side.
    #[inline]
    pub fn fill_ask_level(&mut self, market_id: u64, price: u64, value: Option<Arc<LevelBlob>>) {
        self.ask_levels.entry((market_id, price)).or_insert(value);
    }

    // ── Level ops (op-specific mutators) ────────────────────────────────────────
    // A level lists exactly its live orders, so an order that comes to rest and one that leaves each
    // move the id list and the live count TOGETHER, in one of these two ops. (The match walk replaces
    // the levels it passed whole, `set_*_level`.) Each is one UNCONDITIONAL write: the key is marked
    // (+1 write), and a shared blob is lifted (copy-on-write).

    /// The `side` level-blob sub-map.
    #[inline]
    fn levels_map(&mut self, side: Side) -> &mut HashMap<(u64, u64), Slot<LevelBlob>> {
        match side {
            Side::Buy => &mut self.bid_levels,
            Side::Sell => &mut self.ask_levels,
        }
    }

    /// Rests `order_id` at the `side` level (`market_id`, `price`): pushes it onto the FIFO and
    /// bumps the live count, in one write. The caller has made the level resident first (cold fill);
    /// a tombstone / cold-absent slot materializes as the empty default blob.
    #[inline]
    pub fn level_push(&mut self, side: Side, market_id: u64, price: u64, order_id: [u8; 32]) {
        let rec = self.log.touch(StoreSlot::level(side, market_id, price), false);
        let map = match side {
            Side::Buy => &mut self.bid_levels,
            Side::Sell => &mut self.ask_levels,
        };
        let (prev_shape, slot) = resident_entry(map, (market_id, price));
        let level = Arc::make_mut(slot.get_or_insert_with(|| Arc::new(LevelBlob::default())));
        let prev_count = level.count;
        level.ids.push_back(order_id);
        level.count += 1;
        if let Some(prev_dirty) = rec {
            self.log.undo.push(Undo::Level {
                prev_dirty,
                side,
                market: market_id,
                price,
                prev_shape,
                prev_count,
                op: LevelOp::Pushed,
            });
        }
    }

    /// Takes the orders `order_ids` out of the `side` level (`market_id`, `price`): their ids leave
    /// the FIFO, the others keep their order, and the live count goes down by as many, in one write.
    /// Returns the new count; `None`, with nothing written, when the level is not resident.
    ///
    /// The count goes down for an id the level does not list as well (saturating at 0): that is a
    /// fault of the level, and the order must be able to leave it all the same.
    ///
    /// * The count falls to 0: the level is EMPTY, a tombstone from here on (the delete). Nothing is
    ///   searched, and the old blob moves into the record.
    /// * One order: a search and a removal in place. The record holds the id and its place.
    /// * Several: the same for all of them at once ([`take_ids`]).
    #[inline]
    pub fn level_remove(
        &mut self,
        side: Side,
        market_id: u64,
        price: u64,
        order_ids: &[[u8; 32]],
    ) -> Option<u64> {
        let key = StoreSlot::level(side, market_id, price);
        let map = match side {
            Side::Buy => &mut self.bid_levels,
            Side::Sell => &mut self.ask_levels,
        };
        let slot = map.get_mut(&(market_id, price))?;
        let prev_count = slot.as_ref().map_or(0, |level| level.count);
        let count = prev_count.saturating_sub(order_ids.len() as u64);

        match slot {
            Some(level) if count != 0 => {
                let rec = self.log.touch(key, false);
                let level = Arc::make_mut(level);
                level.count = count;
                let op = match order_ids {
                    [id] => {
                        let (front, back) = level.ids.as_slices();
                        let behind = || find_id(back, id).map(|at| front.len() + at);
                        match find_id(front, id).or_else(behind) {
                            Some(at) => {
                                level.ids.remove(at);
                                LevelOp::Took { at, id: *id }
                            }
                            None => LevelOp::TookSeveral(Vec::new()),
                        }
                    }
                    _ => LevelOp::TookSeveral(take_ids(&mut level.ids, order_ids)),
                };
                if let Some(prev_dirty) = rec {
                    self.log.undo.push(Undo::Level {
                        prev_dirty,
                        side,
                        market: market_id,
                        price,
                        prev_shape: Shape::Live,
                        prev_count,
                        op,
                    });
                }
            }
            _ => {
                let rec = self.log.touch(key, true);
                let prev = slot.take();
                if let Some(prev_dirty) = rec {
                    let prev = PrevSlot::level(side, market_id, price, Some(prev));
                    self.log.undo.push(Undo::Snap { prev_dirty, prev });
                }
            }
        }
        Some(count)
    }

    // ── per-user market index (umkt), sorted Vec<u64> ───────────────────────
    // Membership set of the markets a user is active in (non-zero position OR at least one
    // resting order). Same shape as the per-market price indexes (`Vec<u64>`, msgpack): kept
    // ASCENDING so the stored blob is canonical — the same logical set always serializes to the
    // same bytes regardless of the order the markets were entered in.
    //
    // The EMPTY set is a DELETE (resident tombstone → empty bytes), not a stored `0x90`: it
    // mirrors the `preg` position-registry convention ("an empty blob deletes the key") and keeps
    // the namespace bounded by the number of CURRENTLY-active users rather than of all users ever.

    /// Three-state read of a user's market set (see [`Resident`]).
    #[inline]
    pub fn user_markets(&self, user: Address) -> Resident<'_, Vec<u64>> {
        match self.user_markets.get(&user) {
            None => Resident::Miss,
            Some(None) => Resident::Deleted,
            Some(Some(v)) => Resident::Hit(v.as_ref()),
        }
    }

    /// Zero-clone shared read (Arc bump); `None` covers deleted AND miss.
    #[inline]
    pub fn user_markets_arc(&self, user: Address) -> Option<Arc<Vec<u64>>> {
        self.user_markets.get(&user).and_then(|s| s.clone())
    }

    /// Cold-fill (cache semantics, no dirty mark; see [`Self::fill_account`]).
    #[inline]
    pub fn fill_user_markets(&mut self, user: Address, value: Option<Arc<Vec<u64>>>) {
        self.user_markets.entry(user).or_insert(value);
    }

    /// Inserts/overwrites the set and marks its key dirty. The caller keeps it ascending.
    #[inline]
    pub fn set_user_markets(&mut self, user: Address, value: Vec<u64>) {
        debug_assert!(
            value.windows(2).all(|w| w[0] < w[1]),
            "user market set must be strictly ascending (canonical bytes)"
        );
        self.log.put(
            &mut self.user_markets,
            user,
            StoreSlot::UserMarkets(user),
            Some(Arc::new(value)),
            |p| PrevSlot::UserMarkets(user, p),
        );
    }

    /// Removes the set (the user left their last market): resident tombstone + dirty mark, so the
    /// block delta emits empty bytes (the store DELETE convention).
    #[inline]
    pub fn remove_user_markets(&mut self, user: Address) {
        self.log.put(&mut self.user_markets, user, StoreSlot::UserMarkets(user), None, |p| {
            PrevSlot::UserMarkets(user, p)
        });
    }

    // ── Per-user cross legs (cross margin P4) ────────────────────────────────────
    // Same shape and conventions as the per-user market index: kept sorted by the writer, and the
    // EMPTY list is a DELETE (resident tombstone → empty bytes), so the namespace holds only the
    // accounts that hold a cross position.

    /// Three-state read of a user's cross legs (see [`Resident`]).
    #[inline]
    pub fn cross_legs(&self, user: Address) -> Resident<'_, CrossLegs> {
        match self.cross_legs.get(&user) {
            None => Resident::Miss,
            Some(None) => Resident::Deleted,
            Some(Some(v)) => Resident::Hit(v.as_ref()),
        }
    }

    /// Zero-clone shared read (Arc bump); `None` covers deleted AND miss.
    #[inline]
    pub fn cross_legs_arc(&self, user: Address) -> Option<Arc<CrossLegs>> {
        self.cross_legs.get(&user).and_then(|s| s.clone())
    }

    /// Cold-fill (cache semantics, no dirty mark; see [`Self::fill_account`]).
    #[inline]
    pub fn fill_cross_legs(&mut self, user: Address, value: Option<Arc<CrossLegs>>) {
        self.cross_legs.entry(user).or_insert(value);
    }

    /// `&mut` access to a RESIDENT, live list; marks the key dirty (see [`Self::account_mut`]:
    /// CoW, in place after the first write). `None` for a missing or deleted entry — the caller
    /// materializes it and [`Self::set_cross_legs`] it instead.
    #[inline]
    pub fn cross_legs_mut(&mut self, user: Address) -> Option<&mut CrossLegs> {
        match self.cross_legs.get_mut(&user) {
            Some(Some(v)) => {
                // Disjoint-field borrows: `v` holds `cross_legs`, the booking `log`.
                self.log.snap(StoreSlot::CrossLegs(user), v, |p| PrevSlot::CrossLegs(user, p));
                Some(Arc::make_mut(v))
            }
            _ => None,
        }
    }

    /// Inserts/overwrites the list and marks its key dirty. The caller keeps it sorted and
    /// non-empty (an empty list is [`Self::remove_cross_legs`]).
    #[inline]
    pub fn set_cross_legs(&mut self, user: Address, value: CrossLegs) {
        debug_assert!(
            !value.is_empty() && value.0.windows(2).all(|w| w[0].market_id < w[1].market_id),
            "cross legs must be non-empty and strictly ascending by market (canonical bytes)"
        );
        self.log.put(
            &mut self.cross_legs,
            user,
            StoreSlot::CrossLegs(user),
            Some(Arc::new(value)),
            |p| PrevSlot::CrossLegs(user, p),
        );
    }

    /// Removes the list (the account's last cross position closed): resident tombstone + dirty
    /// mark, so the block delta emits empty bytes (the store DELETE convention).
    #[inline]
    pub fn remove_cross_legs(&mut self, user: Address) {
        self.log.put(&mut self.cross_legs, user, StoreSlot::CrossLegs(user), None, |p| {
            PrevSlot::CrossLegs(user, p)
        });
    }

    // ── Field writes (narrow mutators, field-level inverse records) ────────────────────
    // The order path's hottest writes change a few fields of a small struct: the placement nonce
    // bump, the resting-order aggregates a placement / cancel writes, `save_position`'s account
    // totals, one market's cross leg. Through the `&mut` accessors each would record a whole-value
    // snapshot holding a second `Arc` to the struct, so `Arc::make_mut` would deep-copy it once per
    // (epoch, key) — an allocation (and the account's `usdc_balance` String) per call, freed at the
    // tx boundary. These mutators can change ONLY the fields they name, so they record exactly
    // those fields' previous values — an INVERSE record, like the big collections' ops — and
    // mutate in place: copy-on-write copies only a shared value (a cold fill), as before the undo
    // log existed.
    //
    // Each one, on a LIVE resident entry of the main store:
    // * books the write exactly like the accessor it replaces (+1 write, the key enters the dirty
    //   set) through `WriteLog::touch` with INVERSE semantics: it never stamps the key, so a later
    //   whole-value write of the key in the same epoch still records its snapshot — LIFO undoes
    //   that snapshot first, then this record, each on its exact post-state;
    // * records nothing when a snapshot of this epoch already covers the key;
    // * for the batch working set's owner (accounts, positions), goes through the `&mut`
    //   accessor's working-set branch unchanged (seeded, flagged, counted, never recorded);
    // * books nothing and returns `false` / `None` when the entry is not live-resident (miss,
    //   tombstone, cold-absent): the caller takes its load → edit → `set_*` path, exactly as when
    //   the `&mut` accessor returns `None`.

    /// Sets `user`'s [`UserAccount::nonce`] (the placement nonce bump) — and nothing else.
    /// Returns `false`, booking nothing, when the account is not live-resident.
    #[inline]
    pub fn account_set_nonce(&mut self, user: Address, nonce: u64) -> bool {
        if self.batch.as_ref().is_some_and(|b| b.owner == user) {
            return self.account_mut(user).map(|a| a.nonce = nonce).is_some();
        }
        match self.accounts.get_mut(&user) {
            Some(Some(a)) => {
                // Disjoint-field borrows: `a` holds `accounts`, the booking `log`.
                let rec = self.log.touch(StoreSlot::Account(user), false);
                let a = Arc::make_mut(a);
                if let Some(prev_dirty) = rec {
                    let prev = AccountField::Nonce(a.nonce);
                    self.log.undo.push(Undo::Account { prev_dirty, user, prev });
                }
                a.nonce = nonce;
                true
            }
            _ => false,
        }
    }

    /// `user`'s [`AccountTotals`] — `total_position_margin` and `open_position_count` writable,
    /// `liq_flags` readable — booked as one write of the account. `None`, booking nothing, when
    /// the account is not live-resident.
    #[inline]
    pub fn account_totals_mut(&mut self, user: Address) -> Option<AccountTotals<'_>> {
        if self.batch.as_ref().is_some_and(|b| b.owner == user) {
            return self.account_mut(user).map(UserAccount::totals_mut);
        }
        match self.accounts.get_mut(&user) {
            Some(Some(a)) => {
                let rec = self.log.touch(StoreSlot::Account(user), false);
                let a = Arc::make_mut(a);
                if let Some(prev_dirty) = rec {
                    let margin = Wide::of(a.total_position_margin);
                    let prev = AccountField::Totals { margin, count: a.open_position_count };
                    self.log.undo.push(Undo::Account { prev_dirty, user, prev });
                }
                Some(a.totals_mut())
            }
            _ => None,
        }
    }

    /// Sets the four per-side resting-order aggregates ([`SideAggregates`]) of `user`'s position
    /// in `market_id` — and nothing else of it. Returns `false`, booking nothing, when the
    /// position is not live-resident.
    #[inline]
    pub fn position_set_sides(
        &mut self,
        user: Address,
        market_id: u64,
        sides: SideAggregates,
    ) -> bool {
        if self.batch.as_ref().is_some_and(|b| b.owner == user) {
            return self.position_mut(user, market_id).map(|p| sides.apply(p)).is_some();
        }
        match self.positions.get_mut(&(user, market_id)) {
            Some(Some(p)) => {
                let rec = self.log.touch(StoreSlot::Position(user, market_id), false);
                let p = Arc::make_mut(p);
                if let Some(prev_dirty) = rec {
                    let prev = SideAggregates::of(p);
                    self.log.undo.push(Undo::Sides { prev_dirty, user, market: market_id, prev });
                }
                sides.apply(p);
                true
            }
            _ => false,
        }
    }

    /// Sets (`Some`) or removes (`None`) `user`'s cross leg of `market_id` ([`CrossLegs::set`]) on
    /// the resident live list. Returns `Some(emptied)` — whether the list is now empty, which the
    /// caller turns into [`Self::remove_cross_legs`] — or `None`, booking nothing, when the list is
    /// not live-resident.
    #[inline]
    pub fn cross_legs_set(
        &mut self,
        user: Address,
        market_id: u64,
        leg: Option<CrossLegState>,
    ) -> Option<bool> {
        match self.cross_legs.get_mut(&user) {
            Some(Some(v)) => {
                let rec = self.log.touch(StoreSlot::CrossLegs(user), false);
                let legs = Arc::make_mut(v);
                if let Some(prev_dirty) = rec {
                    let prev = legs.get(market_id).map(LegPrev::of);
                    self.log.undo.push(Undo::Leg { prev_dirty, user, market: market_id, prev });
                }
                legs.set(market_id, leg);
                Some(legs.is_empty())
            }
            _ => None,
        }
    }

    // ── Batch single-initiator working-set lifecycle ───────────────────────────
    /// Attaches a batch-scoped working-set for `owner`. Every subsequent account/position/buy/sell
    /// accessor whose subject is `owner` routes to the local working-set until [`Self::flush_batch`];
    /// non-owner subjects (makers, admin, insurance fund) fall straight through, unchanged. Called by
    /// `drive_batch` before the item loop.
    ///
    /// Records `Undo::BatchBegin`: a rollback to a savepoint opened before this call detaches the
    /// working set again (after undoing its flush, if one ran), so a failed batch call never leaves
    /// a stale working set attached for the next call.
    #[inline]
    pub fn begin_batch(&mut self, owner: Address) {
        debug_assert!(self.batch.is_none(), "nested batch working-set");
        self.batch = Some(BatchWorkingSet {
            owner,
            ..BatchWorkingSet::default()
        });
        self.log.undo.push(Undo::BatchBegin);
    }

    /// Flushes the batch working-set into the main store and detaches it. Each DIRTY entity's final
    /// `Slot` is moved into its main sub-map and its key booked like any whole-value write (→ block
    /// delta, → write witness, → a snapshot record of the main entry it replaced).
    /// Loaded-but-unwritten entities are dropped (a fill is a cache event; flushing it would inject a
    /// spurious delta key = commitment fork). This is a RAW move-and-mark, NOT a `save_*` replay: the
    /// per-item co-writes (position registry, other users' balances) already
    /// hit the main store during the items — replaying them would double-count. Deterministic order
    /// (account, then positions/buy/sell by ascending market_id) though the commitment re-sorts by
    /// key regardless. Idempotent: a no-op if no batch is attached.
    #[inline]
    pub fn flush_batch(&mut self) {
        let Some(mut b) = self.batch.take() else {
            return;
        };
        let owner = b.owner;
        if b.account_dirty {
            if let Some(slot) = b.account.take() {
                self.log.put(&mut self.accounts, owner, StoreSlot::Account(owner), slot, |p| {
                    PrevSlot::Account(owner, p)
                });
            }
        }
        let mut pos_keys: Vec<u64> = b.pos_dirty.iter().copied().collect();
        pos_keys.sort_unstable();
        for mid in pos_keys {
            if let Some(slot) = b.positions.remove(&mid) {
                self.log.put(
                    &mut self.positions,
                    (owner, mid),
                    StoreSlot::Position(owner, mid),
                    slot,
                    |p| PrevSlot::Position(owner, mid, p),
                );
            }
        }
        let mut buy_keys: Vec<u64> = b.buy_dirty.iter().copied().collect();
        buy_keys.sort_unstable();
        for mid in buy_keys {
            if let Some(slot) = b.buy.remove(&mid) {
                self.log.put(
                    &mut self.buy_orders,
                    (owner, mid),
                    StoreSlot::BuyOrders(owner, mid),
                    slot,
                    |p| PrevSlot::BuyOrders(owner, mid, p),
                );
            }
        }
        let mut sell_keys: Vec<u64> = b.sell_dirty.iter().copied().collect();
        sell_keys.sort_unstable();
        for mid in sell_keys {
            if let Some(slot) = b.sell.remove(&mid) {
                self.log.put(
                    &mut self.sell_orders,
                    (owner, mid),
                    StoreSlot::SellOrders(owner, mid),
                    slot,
                    |p| PrevSlot::SellOrders(owner, mid, p),
                );
            }
        }
    }

    /// Whether a batch working set is attached (between [`Self::begin_batch`] and
    /// [`Self::flush_batch`], or until a rollback past its `BatchBegin`).
    #[inline]
    pub fn batch_attached(&self) -> bool {
        self.batch.is_some()
    }

    // ── Per-call account-snapshot coalescing set ───────────────────────────────
    /// Opens a perp call: drops any residue in [`Self::touched_accounts`].
    ///
    /// This is the ONLY thing that gives that set its call scope, and it has to run on ENTRY rather
    /// than on exit: a call that ends in a clean revert (or a `Fatal`) leaves its marks behind
    /// un-drained by design — nothing is published for a reverted call — and the next call must not
    /// inherit them. Resetting here covers every exit path of every previous call, including ones
    /// that do not exist yet.
    #[inline]
    pub fn begin_call(&mut self) {
        self.touched_accounts.clear();
        self.settle_accounts.clear();
        self.cross_health_memo.clear();
        self.adl_rankings = 0;
        self.deferred_mid_samples = None;
        self.stale_cross_none.clear();
        self.declared_rollback = 0;
    }

    /// The handler of the current call refuses it although it has made `writes` writes, and knows
    /// it: the call shell takes them off the count that tells a refusal decided too late
    /// (`perp_engine::call`), and rolls them back as it does every failed call's.
    #[inline]
    pub fn declare_rollback(&mut self, writes: u64) {
        self.declared_rollback = writes;
    }

    /// The writes [`Self::declare_rollback`] named in this call, 0 when it was not called.
    #[inline]
    pub fn declared_rollback(&self) -> u64 {
        self.declared_rollback
    }

    /// Whether this call already found `user` without a stale cross market at block time `now`
    /// ([`Self::stale_cross_none`]).
    #[inline]
    pub fn stale_cross_none_memo(&self, user: Address, now: u64) -> bool {
        self.stale_cross_none.contains(&(user, now))
    }

    /// Records that `user` has no stale cross market at block time `now`, for the rest of the call.
    #[inline]
    pub fn memo_stale_cross_none(&mut self, user: Address, now: u64) {
        if !self.stale_cross_none.contains(&(user, now)) {
            self.stale_cross_none.push((user, now));
        }
    }

    /// Opens the deferred mid-sample scope ([`Self::deferred_mid_samples`]), empty.
    #[inline]
    pub fn begin_deferred_mid_samples(&mut self) {
        self.deferred_mid_samples = Some(std::collections::BTreeSet::new());
    }

    /// While the deferred mid-sample scope is open, notes `market_id` and returns `true` (the
    /// caller records nothing now); otherwise returns `false`.
    #[inline]
    pub fn defer_mid_sample(&mut self, market_id: u64) -> bool {
        match self.deferred_mid_samples.as_mut() {
            Some(noted) => {
                noted.insert(market_id);
                true
            }
            None => false,
        }
    }

    /// Closes the deferred mid-sample scope and returns the noted markets, ascending (empty when
    /// none was open).
    #[inline]
    pub fn take_deferred_mid_samples(&mut self) -> Vec<u64> {
        self.deferred_mid_samples
            .take()
            .map(|noted| noted.into_iter().collect())
            .unwrap_or_default()
    }

    /// Counts one more ADL ranking in the current call and returns how many there have been,
    /// this one included.
    #[inline]
    pub fn note_adl_ranking(&mut self) -> u32 {
        self.adl_rankings = self.adl_rankings.saturating_add(1);
        self.adl_rankings
    }

    /// The current call's memoized cross health check of `user`, if one was recorded — whether it
    /// still holds is the caller's to decide ([`CrossHealthMemo`]).
    #[inline]
    pub fn cross_health_memo(&self, user: Address) -> Option<&CrossHealthMemo> {
        self.cross_health_memo.get(&user)
    }

    /// Mutable access to `user`'s memoized cross health check (to record another leg's terms).
    #[inline]
    pub fn cross_health_memo_mut(&mut self, user: Address) -> Option<&mut CrossHealthMemo> {
        self.cross_health_memo.get_mut(&user)
    }

    /// Records (or replaces) `user`'s memoized cross health check for the rest of the call.
    #[inline]
    pub fn memo_cross_health(&mut self, user: Address, memo: CrossHealthMemo) {
        self.cross_health_memo.insert(user, memo);
    }

    /// Room for `n` memoized checks in all, so a caller about to price `n` accounts grows the
    /// memo once rather than by repeated doubling.
    #[inline]
    pub fn reserve_cross_health_memo(&mut self, n: usize) {
        let len = self.cross_health_memo.len();
        if n > len {
            self.cross_health_memo.reserve(n - len);
        }
    }

    /// Records that `user` closed a position in `market_id` in a way the end of the current call
    /// must settle (see [`Self::settle_accounts`]). Idempotent per user; the latest market wins.
    /// A change is undo-recorded (`Undo::Settle`).
    #[inline]
    pub fn note_account_to_settle(&mut self, user: Address, market_id: u64) {
        let prev = self.settle_accounts.insert(user, market_id);
        if prev != Some(market_id) {
            self.log.undo.push(Undo::Settle { user, prev });
        }
    }

    /// Takes the call's to-settle set, leaving it empty — ascending address order, each user with
    /// the market of its latest recorded close.
    #[inline]
    pub fn take_accounts_to_settle(&mut self) -> std::collections::BTreeMap<Address, u64> {
        core::mem::take(&mut self.settle_accounts)
    }

    /// Marks `user` as owing one account snapshot at the end of the current call, carrying the
    /// `reason` that snapshot will publish. Idempotent in the count — the Nth write for the same
    /// user costs one `BTreeMap` probe and publishes nothing extra.
    ///
    /// # The conflict rule: a commutative JOIN, not first-wins or last-wins
    ///
    /// One user can be marked twice in one call by DIFFERENT causes — the reachable cases are
    /// enumerated on `perp_engine::storage::mark_account_snapshot_dirty` — and the drain publishes
    /// only one row for them. Picking either cause's label would be a lie about the other, so a
    /// genuine disagreement collapses to [`AccountUpdateReason::Multiple`].
    ///
    /// [`AccountUpdateReason::merge`] is commutative, associative and idempotent, so the label the
    /// drain publishes does not depend on the ORDER the writes happened to mark in. That is the
    /// property first-wins/last-wins cannot offer: under either of those, moving a `save_account`
    /// above a `save_position` — a refactor with no other observable effect, and one this file's
    /// history contains several of — would silently change a published field.
    ///
    /// A change is undo-recorded (`Undo::Touched`); a mark that leaves the entry as it was records
    /// nothing.
    #[inline]
    pub fn mark_account_touched(&mut self, user: Address, reason: AccountUpdateReason) {
        match self.touched_accounts.entry(user) {
            std::collections::btree_map::Entry::Vacant(v) => {
                v.insert(reason);
                self.log.undo.push(Undo::Touched { user, prev: None });
            }
            std::collections::btree_map::Entry::Occupied(mut o) => {
                let old = *o.get();
                let new = old.merge(reason);
                if new != old {
                    *o.get_mut() = new;
                    self.log.undo.push(Undo::Touched { user, prev: Some(old) });
                }
            }
        }
    }

    /// Un-marks `user`: the drain at the end of the call will NOT publish for them.
    ///
    /// The one legitimate caller is a site that has ALREADY published this user's snapshot directly,
    /// at its own economic event, and has established that the drain would only repeat it. It must
    /// run AFTER the writes it is compensating for, since those writes are what did the marking.
    /// Getting this wrong in the un-marking direction loses an update, which is why the caller in
    /// `perp-engine` gates it on payload equality rather than on "I emitted something".
    ///
    /// Undo-recorded (`Undo::Touched`) when it removed a mark.
    #[inline]
    pub fn unmark_account_touched(&mut self, user: Address) {
        if let Some(old) = self.touched_accounts.remove(&user) {
            self.log.undo.push(Undo::Touched { user, prev: Some(old) });
        }
    }

    /// Takes the call's touched set, leaving it empty. Iterating the result yields **ascending
    /// address order** (`BTreeMap`), which is the drain order the log stream commits to; the value
    /// is the reason that user's drained row must carry.
    #[inline]
    pub fn take_touched_accounts(
        &mut self,
    ) -> std::collections::BTreeMap<Address, AccountUpdateReason> {
        core::mem::take(&mut self.touched_accounts)
    }

    /// Number of keys written this block (dirty-set size). Diagnostic / test hook.
    #[inline]
    pub fn dirty_len(&self) -> usize {
        self.log.dirty.len()
    }

    // ── Undo log: savepoints, rollback, release (see the module docs) ──────────────

    /// Opens a savepoint: starts a new dedup epoch and returns the undo position to roll back to
    /// ([`Self::rollback_to`]). There is no matching commit — closing a savepoint without rolling
    /// back needs nothing (the records stay until the tx ends, for any enclosing savepoint).
    ///
    /// Opened while a batch working set is attached, it also records a copy of the working set
    /// (`Undo::WsSnapshot`): working-set writes are never recorded one by one, so a rollback to this
    /// savepoint restores the whole set instead. Nothing opens one there today — a failed batch call
    /// is reverted whole, by a savepoint taken before `begin_batch` — but the path is exact, and it
    /// keeps the working set's write count, so the folded [`PerpStore::write_count`] still never
    /// drops at a rollback inside a batch.
    #[inline]
    pub fn savepoint(&mut self) -> usize {
        self.log.epoch += 1;
        let pos = self.log.undo.len();
        if let Some(b) = self.batch.as_ref() {
            self.log.undo.push(Undo::WsSnapshot(Box::new(b.clone())));
        }
        pos
    }

    /// Undoes every record at index `>= pos`, newest first — every main-store write, batch
    /// attach/flush and touched/settle mark since the savepoint that returned `pos` — then clears
    /// the cross-health memo (a pure cache) and moves [`Self::market_epoch`]. Values, residency and
    /// dirty entries come back exactly; cache fills are kept (they mirror the committed store);
    /// the write counter is never decremented and the epoch is not moved. `pos >= undo_len()` is a
    /// no-op.
    pub fn rollback_to(&mut self, pos: usize) {
        if pos >= self.log.undo.len() {
            return;
        }
        // Taken out so `apply` can borrow `self` whole; `apply` never pushes a record.
        let mut undo = core::mem::take(&mut self.log.undo);
        for r in undo.drain(pos..).rev() {
            self.apply(r);
        }
        debug_assert!(self.log.undo.is_empty(), "an undo record was pushed during a rollback");
        self.log.undo = undo;
        self.cross_health_memo.clear();
        self.stale_cross_none.clear();
        self.market_epoch += 1;
    }

    /// The transaction boundary: drops the undo log (the values stay) and starts a new epoch, so
    /// the next write of every key records again.
    #[inline]
    pub fn release_tx(&mut self) {
        self.log.undo.clear();
        self.log.epoch += 1;
    }

    /// Length of the undo log (asserts, perf stats).
    #[inline]
    pub fn undo_len(&self) -> usize {
        self.log.undo.len()
    }

    /// The keys whose RESIDENT entries disagree between `self` and `other`, sorted: resident in
    /// both, with different values (a live value against a tombstone, or two different values).
    /// An entry resident in only one of them is not compared — a cache fill legitimately outlives
    /// a rollback. Shared `Arc`s compare equal without a look inside.
    ///
    /// Tests and diagnostics only (it walks the whole cache): the engine's fault sweeps check with
    /// it that a rollback left the NON-dirty cache as it found it, which the block delta — the
    /// dirty set — does not show. Not a consensus or hot path.
    #[doc(hidden)]
    pub fn resident_disagreements(&self, other: &TypedPerpStore) -> Vec<B256> {
        fn diff<K: Copy + Eq + Hash, T>(
            a: &HashMap<K, Slot<T>>,
            b: &HashMap<K, Slot<T>>,
            key: impl Fn(K) -> B256,
            eq: impl Fn(&T, &T) -> bool,
            out: &mut Vec<B256>,
        ) {
            for (k, va) in a {
                let Some(vb) = b.get(k) else { continue };
                let same = match (va, vb) {
                    (None, None) => true,
                    (Some(x), Some(y)) => Arc::ptr_eq(x, y) || eq(x, y),
                    _ => false,
                };
                if !same {
                    out.push(key(*k));
                }
            }
        }
        let (s, o, out) = (self, other, &mut Vec::new());
        diff(&s.accounts, &o.accounts, keys::account_key, |x, y| x == y, out);
        diff(&s.markets, &o.markets, keys::market_key, |x, y| x == y, out);
        let pos = |(u, m)| keys::position_key(u, m);
        diff(&s.positions, &o.positions, pos, |x, y| x == y, out);
        diff(&s.market_hots, &o.market_hots, keys::market_hot_key, |x, y| x == y, out);
        let buy = |(u, m)| keys::user_buy_orders_key(u, m);
        diff(&s.buy_orders, &o.buy_orders, buy, |x, y| x == y, out);
        let sell = |(u, m)| keys::user_sell_orders_key(u, m);
        diff(&s.sell_orders, &o.sell_orders, sell, |x, y| x == y, out);
        diff(&s.orders, &o.orders, |id| keys::order_key(&id), |x, y| x == y, out);
        diff(&s.bid_prices, &o.bid_prices, keys::bid_prices_key, |x, y| x == y, out);
        diff(&s.ask_prices, &o.ask_prices, keys::ask_prices_key, |x, y| x == y, out);
        let lvl = |x: &LevelBlob, y: &LevelBlob| pack_level(x) == pack_level(y);
        diff(&s.bid_levels, &o.bid_levels, |(m, p)| keys::bid_level_key(m, p), lvl, out);
        diff(&s.ask_levels, &o.ask_levels, |(m, p)| keys::ask_level_key(m, p), lvl, out);
        diff(&s.user_markets, &o.user_markets, keys::user_markets_key, |x, y| x == y, out);
        diff(&s.cross_legs, &o.cross_legs, keys::cross_legs_key, |x, y| x == y, out);
        let mut out = core::mem::take(out);
        out.sort_unstable();
        out
    }

    /// What the undo records from `pos` on say was written to the book: each level, and each order
    /// record with the order it held before. A key can come more than once.
    ///
    /// Tests only, like [`Self::resident_disagreements`]: the engine's tests check with it that a
    /// call left the levels it touched and their orders in agreement.
    #[doc(hidden)]
    #[allow(clippy::type_complexity)]
    pub fn book_writes_since(
        &self,
        pos: usize,
    ) -> (Vec<(Side, u64, u64)>, Vec<([u8; 32], Option<Arc<Order>>)>) {
        let (mut levels, mut orders) = (Vec::new(), Vec::new());
        for r in &self.log.undo[pos..] {
            match r {
                Undo::Level { side, market, price, .. } => levels.push((*side, *market, *price)),
                Undo::Snap { prev, .. } => match prev {
                    PrevSlot::BidLevel(m, p, _) => levels.push((Side::Buy, *m, *p)),
                    PrevSlot::AskLevel(m, p, _) => levels.push((Side::Sell, *m, *p)),
                    PrevSlot::Order(id, prev) => orders.push((*id, prev.clone().flatten())),
                    _ => {}
                },
                _ => {}
            }
        }
        (levels, orders)
    }

    /// Applies one undo record (rollback only).
    #[cold]
    fn apply(&mut self, r: Undo) {
        match r {
            Undo::Snap { prev_dirty, prev } => {
                let slot = prev.store_slot();
                match prev {
                    PrevSlot::Account(u, p) => put_back(&mut self.accounts, u, p),
                    PrevSlot::Market(m, p) => put_back(&mut self.markets, m, p),
                    PrevSlot::Position(u, m, p) => put_back(&mut self.positions, (u, m), p),
                    PrevSlot::MarketHot(m, p) => put_back(&mut self.market_hots, m, p),
                    PrevSlot::BuyOrders(u, m, p) => put_back(&mut self.buy_orders, (u, m), p),
                    PrevSlot::SellOrders(u, m, p) => put_back(&mut self.sell_orders, (u, m), p),
                    PrevSlot::Order(id, p) => put_back(&mut self.orders, id, p),
                    PrevSlot::BidPrices(m, p) => put_back(&mut self.bid_prices, m, p),
                    PrevSlot::AskPrices(m, p) => put_back(&mut self.ask_prices, m, p),
                    PrevSlot::BidLevel(m, px, p) => put_back(&mut self.bid_levels, (m, px), p),
                    PrevSlot::AskLevel(m, px, p) => put_back(&mut self.ask_levels, (m, px), p),
                    PrevSlot::UserMarkets(u, p) => put_back(&mut self.user_markets, u, p),
                    PrevSlot::CrossLegs(u, p) => put_back(&mut self.cross_legs, u, p),
                }
                self.log.restore_dirty(slot, prev_dirty);
            }
            // Absolute, like `Snap`: the entry was live, so it is live with `prev` again.
            Undo::HotValue { prev_dirty, market, prev } => {
                match self.market_hots.get_mut(&market) {
                    Some(Some(h)) => *Arc::make_mut(h) = prev,
                    _ => {
                        self.market_hots.insert(market, Some(Arc::new(prev)));
                    }
                }
                self.log.restore_dirty(StoreSlot::MarketHot(market), prev_dirty);
            }
            // The field records run on their op's exact post-state, so the entry is live (the op
            // only ever ran on a live one): put the named fields back, nothing else.
            Undo::Account { prev_dirty, user, prev } => {
                if let Some(Some(a)) = self.accounts.get_mut(&user) {
                    let a = Arc::make_mut(a);
                    match prev {
                        AccountField::Nonce(n) => a.nonce = n,
                        AccountField::Totals { margin, count } => {
                            a.total_position_margin = margin.get();
                            a.open_position_count = count;
                        }
                    }
                }
                self.log.restore_dirty(StoreSlot::Account(user), prev_dirty);
            }
            Undo::Sides { prev_dirty, user, market, prev } => {
                if let Some(Some(p)) = self.positions.get_mut(&(user, market)) {
                    prev.apply(Arc::make_mut(p));
                }
                self.log.restore_dirty(StoreSlot::Position(user, market), prev_dirty);
            }
            Undo::Leg { prev_dirty, user, market, prev } => {
                if let Some(Some(v)) = self.cross_legs.get_mut(&user) {
                    Arc::make_mut(v).set(market, prev.map(|l| l.leg(market)));
                }
                self.log.restore_dirty(StoreSlot::CrossLegs(user), prev_dirty);
            }
            Undo::Prices { prev_dirty, side, market, prev_shape, op } => {
                let map = self.prices_map(side);
                match prev_shape {
                    Shape::Absent => {
                        map.remove(&market);
                    }
                    Shape::Tombstone => {
                        map.insert(market, None);
                    }
                    Shape::Live => {
                        if let Some(Some(v)) = map.get_mut(&market) {
                            match op {
                                PriceOp::Inserted(p) => {
                                    sorted_remove(Arc::make_mut(v), p);
                                }
                                PriceOp::Removed { price, was_present: true } => {
                                    sorted_insert(Arc::make_mut(v), price);
                                }
                                PriceOp::Removed { was_present: false, .. } => {}
                            }
                        }
                    }
                }
                self.log.restore_dirty(StoreSlot::prices(side, market), prev_dirty);
            }
            Undo::Level { prev_dirty, side, market, price, prev_shape, prev_count, op } => {
                let map = self.levels_map(side);
                match prev_shape {
                    Shape::Absent => {
                        map.remove(&(market, price));
                    }
                    Shape::Tombstone => {
                        map.insert((market, price), None);
                    }
                    Shape::Live => {
                        if let Some(Some(level)) = map.get_mut(&(market, price)) {
                            let level = Arc::make_mut(level);
                            level.count = prev_count;
                            match op {
                                LevelOp::Pushed => {
                                    level.ids.pop_back();
                                }
                                LevelOp::Took { at, id } => level.ids.insert(at, id),
                                LevelOp::TookSeveral(taken) => put_ids_back(&mut level.ids, &taken),
                            }
                        }
                    }
                }
                self.log.restore_dirty(StoreSlot::level(side, market, price), prev_dirty);
            }
            Undo::List { prev_dirty, side, user, market, op } => {
                let map = match side {
                    Side::Buy => &mut self.buy_orders,
                    Side::Sell => &mut self.sell_orders,
                };
                if let Some(Some(v)) = map.get_mut(&(user, market)) {
                    match op {
                        ListOp::Inserted(idx) => {
                            if idx < v.len() {
                                Arc::make_mut(v).remove(idx);
                            }
                        }
                        ListOp::Removed { idx, entry } => {
                            let list = Arc::make_mut(v);
                            list.insert(idx.min(list.len()), entry);
                        }
                        ListOp::Touched => {}
                    }
                }
                self.log.restore_dirty(StoreSlot::orders(side, user, market), prev_dirty);
            }
            Undo::Touched { user, prev } => match prev {
                None => {
                    self.touched_accounts.remove(&user);
                }
                Some(r) => {
                    self.touched_accounts.insert(user, r);
                }
            },
            Undo::Settle { user, prev } => match prev {
                None => {
                    self.settle_accounts.remove(&user);
                }
                Some(m) => {
                    self.settle_accounts.insert(user, m);
                }
            },
            Undo::BatchBegin => self.batch = None,
            Undo::WsSnapshot(ws) => {
                let mut ws = *ws;
                // Keep the count the working set has reached: the folded write counter must not
                // drop (working-set writes are counted, not recorded).
                if let Some(cur) = self.batch.as_ref() {
                    ws.write_count = cur.write_count;
                }
                self.batch = Some(ws);
            }
        }
    }

    /// Drains the block's dirty set into canonical `(key, bytes)` pairs — the input
    /// `compute_block_commitment` folds and the persistence layer writes. An entity that is absent
    /// from its sub-map (removed this block) yields EMPTY bytes (the delete convention). Bytes come
    /// from the SAME [`encode`](crate::codec::encode) as `save_*`, so the stream is
    /// byte-identical to the current overlay drain. Returned sorted by key (deterministic; the
    /// commitment sorts regardless).
    ///
    /// The block boundary is also a tx boundary: the undo log is released ([`Self::release_tx`]).
    #[inline]
    pub fn take_delta(&mut self) -> Result<Vec<(B256, Vec<u8>)>, PerpError> {
        let mut out: Vec<(B256, Vec<u8>)> = Vec::with_capacity(self.log.dirty.len());
        // Disjoint field borrows: draining `self.log.dirty` while reading the typed sub-maps.
        for (key, DirtyEntry { slot, .. }) in self.log.dirty.drain() {
            // Absent-from-map and resident-tombstone both lower to empty bytes (delete).
            let bytes = match slot {
                StoreSlot::Account(u) => match self.accounts.get(&u) {
                    Some(Some(v)) => encode(v.as_ref())?,
                    _ => Vec::new(),
                },
                StoreSlot::Market(m) => match self.markets.get(&m) {
                    Some(Some(v)) => encode(v.as_ref())?,
                    _ => Vec::new(),
                },
                StoreSlot::Position(u, m) => match self.positions.get(&(u, m)) {
                    Some(Some(v)) => encode(v.as_ref())?,
                    _ => Vec::new(),
                },
                StoreSlot::MarketHot(m) => match self.market_hots.get(&m) {
                    Some(Some(v)) => encode(v.as_ref())?,
                    _ => Vec::new(),
                },
                StoreSlot::BuyOrders(u, m) => match self.buy_orders.get(&(u, m)) {
                    Some(Some(v)) => encode(v.as_ref())?,
                    _ => Vec::new(),
                },
                StoreSlot::SellOrders(u, m) => match self.sell_orders.get(&(u, m)) {
                    Some(Some(v)) => encode(v.as_ref())?,
                    _ => Vec::new(),
                },
                StoreSlot::Order(id) => match self.orders.get(&id) {
                    Some(Some(v)) => encode(v.as_ref())?,
                    _ => Vec::new(),
                },
                StoreSlot::BidPrices(m) => match self.bid_prices.get(&m) {
                    Some(Some(v)) => encode(v.as_ref())?,
                    _ => Vec::new(),
                },
                StoreSlot::AskPrices(m) => match self.ask_prices.get(&m) {
                    Some(Some(v)) => encode(v.as_ref())?,
                    _ => Vec::new(),
                },
                // RAW codec (pack_level, not msgpack); count==0 → empty (delete).
                StoreSlot::BidLevel(m, p) => match self.bid_levels.get(&(m, p)) {
                    Some(Some(b)) => pack_level(b.as_ref()),
                    _ => Vec::new(),
                },
                StoreSlot::AskLevel(m, p) => match self.ask_levels.get(&(m, p)) {
                    Some(Some(b)) => pack_level(b.as_ref()),
                    _ => Vec::new(),
                },
                StoreSlot::UserMarkets(u) => match self.user_markets.get(&u) {
                    Some(Some(v)) => encode(v.as_ref())?,
                    _ => Vec::new(),
                },
                StoreSlot::CrossLegs(u) => match self.cross_legs.get(&u) {
                    Some(Some(v)) => encode(v.as_ref())?,
                    _ => Vec::new(),
                },
            };
            out.push((key, bytes));
        }
        self.release_tx();
        out.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }
}

/// The whole-store erasure seam (Stage A.2): the journal holds this as `Box<dyn PerpStore>` and
/// the storage layer downcasts once per op via [`PerpStore::as_any_mut`]. `take_delta` here feeds
/// the block-end `take_perp_delta` union — entries carry `decoded` (Arc of the typed value, for
/// the cross-block committed store, 选项A) alongside the canonical bytes, mirroring what the
/// overlay drain produces for `PerpEntry::Struct`.
impl PerpStore for TypedPerpStore {
    fn take_delta(&mut self) -> PerpDelta {
        let mut out = PerpDelta::default();
        // Encode failure is a bug (matches the overlay's `ser_blob` convention: the value was
        // well-formed enough to store, so canonical encoding cannot fail). `decoded` shares the
        // sub-map's Arc — zero clone into the cross-block committed store.
        fn entry<T: serde::Serialize + Send + Sync + 'static>(
            v: Option<&Slot<T>>,
        ) -> PerpDeltaEntry {
            match v {
                Some(Some(v)) => PerpDeltaEntry {
                    decoded: Some(v.clone() as Arc<PerpBlob>),
                    bytes: encode(v.as_ref()).expect("perp typed-store encode failure"),
                },
                // Removed this block (resident tombstone) → empty bytes (the delete convention);
                // nothing to retain in the decoded cross-block store.
                _ => PerpDeltaEntry {
                    decoded: None,
                    bytes: Vec::new(),
                },
            }
        }
        // RAW-codec level entry (pack_level, NOT msgpack): count==0 → empty bytes (delete). Mirrors
        // the overlay's ser_level Struct drain — decoded rides along (选项A), bytes = pack_level.
        fn level_entry(v: Option<&Slot<LevelBlob>>) -> PerpDeltaEntry {
            match v {
                Some(Some(b)) => PerpDeltaEntry {
                    decoded: Some(b.clone() as Arc<PerpBlob>),
                    bytes: pack_level(b.as_ref()),
                },
                _ => PerpDeltaEntry {
                    decoded: None,
                    bytes: Vec::new(),
                },
            }
        }
        for (key, DirtyEntry { slot, .. }) in self.log.dirty.drain() {
            let e = match slot {
                StoreSlot::Account(u) => entry(self.accounts.get(&u)),
                StoreSlot::Market(m) => entry(self.markets.get(&m)),
                StoreSlot::Position(u, m) => entry(self.positions.get(&(u, m))),
                StoreSlot::MarketHot(m) => entry(self.market_hots.get(&m)),
                StoreSlot::BuyOrders(u, m) => entry(self.buy_orders.get(&(u, m))),
                StoreSlot::SellOrders(u, m) => entry(self.sell_orders.get(&(u, m))),
                StoreSlot::Order(id) => entry(self.orders.get(&id)),
                StoreSlot::BidPrices(m) => entry(self.bid_prices.get(&m)),
                StoreSlot::AskPrices(m) => entry(self.ask_prices.get(&m)),
                StoreSlot::BidLevel(m, p) => level_entry(self.bid_levels.get(&(m, p))),
                StoreSlot::AskLevel(m, p) => level_entry(self.ask_levels.get(&(m, p))),
                StoreSlot::UserMarkets(u) => entry(self.user_markets.get(&u)),
                StoreSlot::CrossLegs(u) => entry(self.cross_legs.get(&u)),
            };
            out.insert(key, e);
        }
        // The block boundary is also a tx boundary.
        self.release_tx();
        out
    }

    fn clone_box(&self) -> Box<dyn PerpStore> {
        Box::new(self.clone())
    }

    fn as_any_mut(&mut self) -> &mut dyn core::any::Any {
        self
    }

    fn write_count(&self) -> u64 {
        // Fold the batch working-set's write counter so an initiator write during a batch is visible
        // to `drive_batch`'s per-item witness with NO change to its classification logic.
        // NOTE: this is NOT monotonic across `flush_batch` — the ws counts every write while flush
        // marks once per dirty entity, so the total can DROP when the batch detaches. Every consumer
        // is safe: the per-item witness samples deltas strictly inside the loop (pre-flush), and the
        // call shell's backstop diagnostic only cares whether the count MOVED (it may under-count
        // after a flush, never over-count). It also drops when a rollback crosses `BatchBegin` and
        // detaches an unflushed ws. Do not add a consumer that assumes monotonic growth across a
        // batch.
        self.log.write_count + self.batch.as_ref().map_or(0, |b| b.write_count)
    }

    // The journal binding: every `JournalCheckpoint` opens a savepoint, `checkpoint_revert` rolls
    // back to it, `discard_tx` rolls back to 0 then releases, and `commit_tx` / `finalize` release.
    // Plain delegation to the inherent methods (see "Undo log" above).

    #[inline]
    fn savepoint(&mut self) -> usize {
        TypedPerpStore::savepoint(self)
    }

    #[inline]
    fn rollback_to(&mut self, pos: usize) {
        TypedPerpStore::rollback_to(self, pos);
    }

    #[inline]
    fn release_tx(&mut self) {
        TypedPerpStore::release_tx(self);
    }

    #[inline]
    fn undo_len(&self) -> usize {
        TypedPerpStore::undo_len(self)
    }
}

#[cfg(test)]
mod undo_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{codec::decode, types::MarginTiers};

    fn sample_market(id: u64) -> Market {
        Market {
            market_id: id,
            base_decimals: 8,
            price_decimals: 2,
            tick_size: 1,
            step_size: 1,
            min_quantity: 1,
            max_quantity: 1_000_000_000,
            max_price: 1_000_000_000,
            price_update_interval: 5,
            status: 0,
            funding_interval: 28_800,
            interest_rate: 100,
            liquidation_fee_rate_bps: 50,
            price_band_bps: 500,
            mark_price: 65_000_00,
            tiers: MarginTiers::default(),
            basis_mode: 0,
            deferred_work: 0,
            cumulative_funding_index: 0,
            maker_fee_ppm: 0,
            taker_fee_ppm: 0,
            min_notional: 0,
            mark_ts: 0,
        }
    }

    fn addr(b: u8) -> Address {
        Address::from([b; 20])
    }

    #[test]
    fn typed_reads_and_writes_round_trip() {
        let mut store = TypedPerpStore::default();
        let u = addr(0xAB);

        assert_eq!(store.account(u), Resident::Miss);
        store.set_account(u, UserAccount::default());
        {
            let a = store.account_mut(u).expect("just set");
            a.nonce = 7;
            a.perp_wallet_balance = 123;
        }
        assert_eq!(store.account(u).hit().unwrap().nonce, 7);

        store.set_market(1, sample_market(1));
        assert_eq!(store.market(1).hit().unwrap().mark_price, 65_000_00);

        let mut pos = PerpPosition::default();
        pos.amount = -42;
        pos.leverage = 6;
        store.set_position(u, 1, pos.clone());
        assert_eq!(store.position(u, 1).hit().unwrap().amount, -42);
    }

    #[test]
    fn take_delta_is_byte_identical_to_encode_and_keys() {
        let mut store = TypedPerpStore::default();
        let u = addr(0x11);

        let mut acct = UserAccount::default();
        acct.nonce = 3;
        store.set_account(u, acct.clone());

        let mkt = sample_market(2);
        store.set_market(2, mkt.clone());

        let mut pos = PerpPosition::default();
        pos.amount = 1000;
        store.set_position(u, 2, pos.clone());

        let delta = store.take_delta().unwrap();
        assert_eq!(delta.len(), 3, "three distinct keys written");
        assert_eq!(store.dirty_len(), 0, "dirty set drained");

        // Each (key, bytes) pair must match the canonical key derivation + `encode` exactly — this
        // is what makes the Stage-B cutover golden-neutral.
        let expect = |k: B256, bytes: Vec<u8>| {
            delta
                .iter()
                .find(|(dk, _)| *dk == k)
                .map(|(_, db)| assert_eq!(*db, bytes, "bytes mismatch for a key"))
                .expect("key present in delta");
        };
        expect(keys::account_key(u), encode(&acct).unwrap());
        expect(keys::market_key(2), encode(&mkt).unwrap());
        expect(keys::position_key(u, 2), encode(&pos).unwrap());

        // Round-trip: the canonical bytes decode back to the stored value.
        let acct_bytes = &delta
            .iter()
            .find(|(k, _)| *k == keys::account_key(u))
            .unwrap()
            .1;
        assert_eq!(decode::<UserAccount>(acct_bytes).unwrap(), acct);
    }

    #[test]
    fn removed_entity_emits_empty_bytes_tombstone() {
        let mut store = TypedPerpStore::default();
        let u = addr(0x22);

        store.set_position(u, 9, PerpPosition::default());
        // drain the set write so the next block starts clean
        let _ = store.take_delta().unwrap();

        // now remove it this block
        store.set_position(u, 9, PerpPosition::default());
        store.remove_position(u, 9);
        let delta = store.take_delta().unwrap();
        assert_eq!(delta.len(), 1);
        assert_eq!(delta[0].0, keys::position_key(u, 9));
        assert!(
            delta[0].1.is_empty(),
            "removed entity → empty bytes (delete convention)"
        );
    }

    /// Stage A.2 end-to-end: install `TypedPerpStore` into a real `Journal` through the
    /// `JournalTr` seam, write through the per-op downcast, and harvest via `take_perp_delta` —
    /// the union path the block executor calls. Also proves overlay + live-store deltas merge
    /// (disjoint keys) and that the live-store entry carries canonical bytes + decoded Arc.
    #[test]
    fn journal_seam_install_downcast_write_harvest() {
        use context::{Journal, JournalTr};
        use database::InMemoryDB;

        let mut journal: Journal<InMemoryDB> = Journal::new(InMemoryDB::default());
        let u = addr(0x44);

        // Install through the seam (first touch), then per-op: get_mut → downcast → typed write.
        journal.perp_live_init(Box::new(TypedPerpStore::default()));
        {
            let store = journal
                .perp_live_get_mut()
                .expect("installed")
                .as_any_mut()
                .downcast_mut::<TypedPerpStore>()
                .expect("concrete type");
            let mut acct = UserAccount::default();
            acct.nonce = 9;
            store.set_account(u, acct);
        }

        // A raw overlay write on a DIFFERENT key — the union must carry both.
        let level_key = keys::bid_level_key(7, 100);
        journal.perp_store(level_key, vec![1, 2, 3]);

        let delta = journal.take_perp_delta();
        assert_eq!(delta.len(), 2, "overlay + live-store union");
        assert_eq!(delta[&level_key].bytes, vec![1, 2, 3]);

        let acct_entry = &delta[&keys::account_key(u)];
        let mut expect = UserAccount::default();
        expect.nonce = 9;
        assert_eq!(acct_entry.bytes, encode(&expect).unwrap(), "canonical bytes");
        let decoded = acct_entry
            .decoded
            .as_ref()
            .expect("live-store entry carries decoded Arc")
            .downcast_ref::<UserAccount>()
            .expect("decoded is the typed value");
        assert_eq!(decoded.nonce, 9);

        // Dirty set drained: a second harvest is empty.
        assert!(journal.take_perp_delta().is_empty());
    }

    /// The Arc-CoW property the Stage-B cold path relies on: a fill can share an external Arc
    /// (zero clone — same allocation), and the first mutable access breaks the share exactly once
    /// (`Arc::make_mut`), leaving the external holder's value untouched.
    #[test]
    fn arc_cow_shares_cold_fill_and_clones_only_on_first_write() {
        let mut store = TypedPerpStore::default();
        let u = addr(0x55);

        // Simulated cross-block fill: an Arc handed in from the committed store.
        let canonical = Arc::new(UserAccount::default());
        store.accounts.insert(u, Some(canonical.clone()));
        let resident = |s: &TypedPerpStore| s.accounts.get(&u).unwrap().clone().unwrap();
        assert!(
            Arc::ptr_eq(&canonical, &resident(&store)),
            "fill shares the SAME allocation (zero clone)"
        );

        // First write breaks the share (one clone), external Arc keeps the old value.
        store.account_mut(u).unwrap().nonce = 42;
        assert!(!Arc::ptr_eq(&canonical, &resident(&store)));
        assert_eq!(canonical.nonce, 0, "external holder untouched");
        assert_eq!(store.account(u).hit().unwrap().nonce, 42);

        // Second write: Arc now unique → in-place, no further clone (same allocation).
        let after_first = Arc::as_ptr(&resident(&store));
        store.account_mut(u).unwrap().nonce = 43;
        assert_eq!(
            after_first,
            Arc::as_ptr(&resident(&store)),
            "unique Arc mutates in place"
        );
    }

    /// The tombstone-residency property: a key removed THIS block reads `Deleted` (definitively
    /// absent — the reader must NOT fall through to the committed store, which still holds the
    /// pre-delete value), while a never-touched key reads `Miss` (cold path). Collapsing the two
    /// is exactly the read-back-after-delete consensus bug.
    #[test]
    fn removed_reads_deleted_not_miss() {
        let mut store = TypedPerpStore::default();
        let u = addr(0x66);

        store.set_position(u, 3, PerpPosition::default());
        store.remove_position(u, 3);
        assert_eq!(store.position(u, 3), Resident::Deleted);
        assert_eq!(store.position(u, 4), Resident::Miss, "untouched key");
        assert!(store.position_mut(u, 3).is_none(), "no mutable access to a tombstone");

        // The tombstone still emits the delete in the delta.
        let delta = store.take_delta().unwrap();
        assert_eq!(delta.len(), 1);
        assert!(delta[0].1.is_empty());
    }

    /// Per-user market index (`umkt`): canonical ASCENDING bytes independent of the order the
    /// markets were inserted, and an EMPTY set is a DELETE (empty bytes), not a stored `0x90`.
    #[test]
    fn user_markets_are_canonical_and_empty_is_a_delete() {
        let u = addr(0x77);
        let bytes_for = |order: &[u64]| {
            let mut store = TypedPerpStore::default();
            // The caller keeps the set sorted; what is pinned here is that the SET, not the
            // insertion order, determines the bytes.
            let mut set: Vec<u64> = Vec::new();
            for &m in order {
                if let Err(i) = set.binary_search(&m) {
                    set.insert(i, m);
                }
                store.set_user_markets(u, set.clone());
            }
            let delta = store.take_delta().unwrap();
            assert_eq!(delta.len(), 1, "one key however many writes");
            assert_eq!(delta[0].0, keys::user_markets_key(u));
            delta[0].1.clone()
        };
        let ascending = bytes_for(&[1, 5, 9]);
        assert_eq!(ascending, bytes_for(&[9, 1, 5]));
        assert_eq!(ascending, bytes_for(&[5, 9, 1]));
        assert_eq!(ascending, encode(&vec![1u64, 5, 9]).unwrap());

        // Leaving the last market deletes the key.
        let mut store = TypedPerpStore::default();
        store.set_user_markets(u, vec![3]);
        let _ = store.take_delta().unwrap();
        store.remove_user_markets(u);
        assert_eq!(
            store.user_markets(u),
            Resident::Deleted,
            "not a fall-through Miss"
        );
        let delta = store.take_delta().unwrap();
        assert_eq!(delta.len(), 1);
        assert!(delta[0].1.is_empty(), "empty set → delete convention");
    }

    /// The cross-leg list (cross P4): a cold fill is no write; an in-place mutation of a resident
    /// list and a whole-list set both mark ONE key whose bytes are the final list; removing it is
    /// a resident tombstone emitted as empty bytes (a delete).
    #[test]
    fn cross_legs_mutate_in_place_and_empty_is_a_delete() {
        use crate::types::{CrossLegState, CrossLegs};
        let u = addr(0x78);
        let leg = |k: u64| CrossLegState {
            market_id: k,
            amount: 1,
            v_quote_balance: -100,
            last_funding_index: 0,
        };
        let mut store = TypedPerpStore::default();
        store.fill_cross_legs(u, Some(Arc::new(CrossLegs(vec![leg(2)]))));
        assert!(store.take_delta().unwrap().is_empty(), "a fill is not a write");
        store.cross_legs_mut(u).unwrap().set(5, Some(leg(5)));
        store.cross_legs_mut(u).unwrap().set(1, Some(leg(1)));
        let delta = store.take_delta().unwrap();
        assert_eq!(delta.len(), 1, "one key however many writes");
        assert_eq!(delta[0].0, keys::cross_legs_key(u));
        assert_eq!(delta[0].1, encode(&CrossLegs(vec![leg(1), leg(2), leg(5)])).unwrap());

        store.remove_cross_legs(u);
        assert_eq!(store.cross_legs(u), Resident::Deleted, "not a fall-through Miss");
        assert!(store.cross_legs_mut(u).is_none(), "no mutable access to a tombstone");
        let delta = store.take_delta().unwrap();
        assert_eq!(delta.len(), 1);
        assert!(delta[0].1.is_empty(), "empty list → delete convention");

        store.set_cross_legs(u, CrossLegs(vec![leg(3)]));
        assert_eq!(store.cross_legs_arc(u).unwrap().get(3), Some(&leg(3)));
        assert_eq!(store.take_delta().unwrap()[0].1, encode(&CrossLegs(vec![leg(3)])).unwrap());
    }

    #[test]
    fn repeated_writes_coalesce_to_final_value() {
        let mut store = TypedPerpStore::default();
        let u = addr(0x33);

        let mut a = UserAccount::default();
        a.nonce = 1;
        store.set_account(u, a);
        let mut a2 = UserAccount::default();
        a2.nonce = 5;
        store.set_account(u, a2.clone());

        let delta = store.take_delta().unwrap();
        assert_eq!(delta.len(), 1, "same key written twice → one delta entry");
        assert_eq!(delta[0].1, encode(&a2).unwrap(), "last write wins");
    }

    // ── Op-specific mutators: the side effects of the `&mut` accessors they replaced ─────────────

    fn entry(price: u64, tag: u8) -> OrderEntry {
        OrderEntry {
            order_id: [tag; 32],
            price,
            amount: 1,
            maker_fee_ppm: 0,
            assuming_price: price,
            reduce_only: false,
            stp: Default::default(),
            attached_legs: 0,
        }
    }

    fn writes(s: &TypedPerpStore) -> u64 {
        PerpStore::write_count(s)
    }

    fn buy_slot(p: u64) -> impl Fn(&std::collections::VecDeque<OrderEntry>) -> usize {
        move |l| l.partition_point(|e| e.price >= p)
    }

    fn sell_slot(p: u64) -> impl Fn(&std::collections::VecDeque<OrderEntry>) -> usize {
        move |l| l.partition_point(|e| e.price <= p)
    }

    fn find(tag: u8) -> impl Fn(&std::collections::VecDeque<OrderEntry>) -> Result<usize, &'static str> {
        move |l| l.iter().position(|e| e.order_id == [tag; 32]).ok_or("missing")
    }

    /// prices_insert is a CONDITIONAL write: a present price is a no-op that neither counts, marks
    /// nor copies a shared index. prices_remove is UNCONDITIONAL: +1 and marked even when absent.
    #[test]
    fn price_ops_count_like_the_accessors_they_replaced() {
        let mut s = TypedPerpStore::default();
        s.fill_bid_prices(1, None); // cold-absent: materializes empty, so the insert is real
        assert!(s.prices_insert(Side::Buy, 1, 30));
        assert!(s.prices_insert(Side::Buy, 1, 10));
        assert!(s.prices_insert(Side::Buy, 1, 20));
        assert_eq!(s.bid_prices(1).hit().unwrap(), &vec![10, 20, 30]);
        assert_eq!(writes(&s), 3);
        s.take_delta().unwrap();

        let held = s.bid_prices_arc(1).unwrap(); // a reader holds the index
        assert!(!s.prices_insert(Side::Buy, 1, 20));
        assert_eq!(writes(&s), 3, "an insert of a present price is not a write");
        assert_eq!(s.dirty_len(), 0, "… marks nothing");
        assert!(
            Arc::ptr_eq(&held, &s.bid_prices_arc(1).unwrap()),
            "… and does not copy the shared index"
        );

        assert!(!s.prices_remove(Side::Buy, 1, 15));
        assert_eq!((writes(&s), s.dirty_len()), (4, 1), "an absent remove still writes");
        assert!(s.prices_remove(Side::Buy, 1, 20));
        assert_eq!(s.bid_prices(1).hit().unwrap(), &vec![10, 30]);
        assert_eq!(held.as_slice(), &[10, 20, 30], "the shared index was lifted, not edited");
        // Never-resident ask index: the remove materializes it empty (stored `0x90`, not a delete).
        assert!(!s.prices_remove(Side::Sell, 1, 5));
        assert_eq!(s.ask_prices(1).hit().unwrap(), &Vec::<u64>::new());
        assert_eq!(writes(&s), 6);
        let delta = s.take_delta().unwrap();
        assert_eq!(delta.len(), 2);
        assert!(delta.contains(&(keys::ask_prices_key(1), encode(&Vec::<u64>::new()).unwrap())));
    }

    /// An id is found at its first place in a list of any length, among ids that begin alike, and
    /// not when only its beginning is there.
    #[test]
    fn an_id_is_found_whole() {
        let id = |k: u8| {
            let mut id = [k % 3; 32]; // three beginnings
            id[31] = k;
            id
        };
        for n in 0..40 {
            let ids: Vec<[u8; 32]> = (0..n).map(id).collect();
            for k in 0..n {
                assert_eq!(find_id(&ids, &id(k)), Some(usize::from(k)), "{k} of {n}");
            }
            for missing in [n, 40, 41, 42] {
                assert_eq!(find_id(&ids, &id(missing)), None, "{missing} of {n}");
            }
            let twice = [&ids[..], &ids[..]].concat();
            assert_eq!(find_id(&twice, &id(0)), (n > 0).then_some(0));
        }
    }

    /// One write per level op. The count and the id list move together, and a level whose last order
    /// leaves packs to the delete.
    #[test]
    fn level_ops_are_one_write_each_and_an_empty_level_is_a_delete() {
        let mut s = TypedPerpStore::default();
        s.fill_ask_level(1, 100, None);
        s.level_push(Side::Sell, 1, 100, [1; 32]);
        s.level_push(Side::Sell, 1, 100, [2; 32]);
        let level = |s: &TypedPerpStore| s.ask_level(1, 100).map(|l| (l.count, l.ids.len()));
        assert_eq!(level(&s), Some((2, 2)));
        assert_eq!(s.level_remove(Side::Sell, 1, 100, &[[1; 32]]), Some(1));
        assert_eq!(s.ask_level(1, 100).unwrap().ids, [[2; 32]]);
        assert_eq!(s.level_remove(Side::Sell, 1, 100, &[[2; 32]]), Some(0));
        assert_eq!(level(&s), None, "a tombstone");
        assert_eq!(writes(&s), 4);
        assert_eq!(s.take_delta().unwrap(), vec![(keys::ask_level_key(1, 100), Vec::new())]);
        // A never-resident bid level materializes the default blob.
        s.level_push(Side::Buy, 1, 99, [3; 32]);
        assert_eq!(s.bid_level(1, 99).unwrap().count, 1);
        assert_eq!(writes(&s), 5);
    }

    /// The order-list ops mark BEFORE the edit (a failed locate still writes) and return `None`,
    /// marking nothing, for a list that is not live-resident.
    #[test]
    fn order_list_ops_mark_before_the_edit_and_skip_non_live_lists() {
        let mut s = TypedPerpStore::default();
        let u = addr(0x44);
        assert_eq!(s.orders_insert(Side::Buy, u, 1, &buy_slot(10), entry(10, 1)), None, "miss");
        s.fill_buy_orders(u, 1, None);
        assert_eq!(s.orders_insert(Side::Buy, u, 1, &buy_slot(10), entry(10, 1)), None, "absent");
        assert!(s.orders_remove(Side::Buy, u, 1, &find(1)).is_none());
        assert_eq!((writes(&s), s.dirty_len()), (0, 0));

        s.set_buy_orders(u, 1, Default::default());
        assert_eq!(s.orders_insert(Side::Buy, u, 1, &buy_slot(10), entry(10, 1)), Some(false));
        assert_eq!(s.orders_insert(Side::Buy, u, 1, &buy_slot(30), entry(30, 2)), Some(true));
        assert_eq!(s.orders_insert(Side::Buy, u, 1, &buy_slot(20), entry(20, 3)), Some(true));
        let prices: Vec<u64> = s.buy_orders(u, 1).hit().unwrap().iter().map(|e| e.price).collect();
        assert_eq!(prices, vec![30, 20, 10], "buys DESC");
        assert_eq!(writes(&s), 4);

        let (was, removed, now) = s.orders_remove(Side::Buy, u, 1, &find(3)).unwrap();
        assert_eq!((was, removed.unwrap().price, now), (true, 20, true));
        assert_eq!(writes(&s), 5);
        s.take_delta().unwrap();
        let (_, removed, _) = s.orders_remove(Side::Buy, u, 1, &find(9)).unwrap();
        assert!(matches!(removed, Err("missing")));
        assert_eq!((writes(&s), s.dirty_len()), (6, 1), "a failed locate still writes the key");
        assert_eq!(s.buy_orders(u, 1).hit().unwrap().len(), 2, "… and leaves the list as it was");

        s.orders_remove(Side::Buy, u, 1, &find(1)).unwrap().1.unwrap();
        let (was, _, now) = s.orders_remove(Side::Buy, u, 1, &find(2)).unwrap();
        assert_eq!((was, now), (true, false), "the last entry leaves the list inactive");
        assert_eq!(
            s.take_delta().unwrap(),
            vec![(keys::user_buy_orders_key(u, 1), encode(&std::collections::VecDeque::<OrderEntry>::new()).unwrap())],
            "an emptied list stays a stored empty list"
        );
    }

    /// Inside a batch the owner's list ops go to the working set (ws count, no main mark), seeded
    /// from main only while untouched — a main tombstone seeds a tombstone — and everyone else's go
    /// to main.
    #[test]
    fn order_list_ops_route_the_batch_owner_to_the_working_set() {
        let mut s = TypedPerpStore::default();
        let (owner, other) = (addr(0x55), addr(0x66));
        s.set_sell_orders(owner, 1, [entry(10, 1)].into());
        s.set_sell_orders(other, 1, [entry(10, 2)].into());
        s.fill_sell_orders(owner, 2, None);
        s.take_delta().unwrap();
        s.begin_batch(owner);

        assert_eq!(s.orders_insert(Side::Sell, owner, 1, &sell_slot(20), entry(20, 3)), Some(true));
        assert_eq!((writes(&s), s.dirty_len()), (3, 0), "a ws write counts but marks nothing in main");
        assert_eq!(s.sell_orders_arc(owner, 1).unwrap().len(), 2, "reads see the ws");
        assert_eq!(s.orders_insert(Side::Sell, owner, 2, &sell_slot(20), entry(20, 4)), None);
        assert_eq!(s.sell_orders(owner, 2), Resident::Deleted, "the main tombstone was seeded");
        assert_eq!(writes(&s), 3);

        assert_eq!(s.orders_insert(Side::Sell, other, 1, &sell_slot(20), entry(20, 5)), Some(true));
        assert_eq!((writes(&s), s.dirty_len()), (4, 1), "a non-owner goes to main");

        s.flush_batch();
        let delta = s.take_delta().unwrap();
        assert_eq!(delta.len(), 2, "the owner's list (flushed) and the other's");
        let owner_list: std::collections::VecDeque<OrderEntry> = [entry(10, 1), entry(20, 3)].into();
        assert!(delta.contains(&(keys::user_sell_orders_key(owner, 1), encode(&owner_list).unwrap())));
    }
}
