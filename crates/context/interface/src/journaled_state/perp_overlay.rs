//! [`PerpByteOverlay`]: the off-trie PerpDEX byte overlay with its transaction-scoped undo log.

use super::{PerpDelta, PerpDeltaEntry};
use primitives::{hash_map, HashMap, B256};
use std::vec::Vec;

/// The in-block BYTE overlay of the off-trie PerpDEX state (the cold namespaces: roles, index and
/// funding state, insurance, API keys, replay guards, registries, counters), with a
/// transaction-scoped undo log. One implementation, shared by the journal's perp section and the
/// standalone engine host, so both roll back identically.
///
/// - `working` is BLOCK-scoped: every key written this block → its latest bytes, an EMPTY value
///   being a resident delete (a reader must not fall through to the committed store for it). It is
///   drained only by [`Self::take_delta`].
/// - The undo log is TRANSACTION-scoped: every write pushes `(key, previous entry)`, the previous
///   entry MOVED out of the map (no clone, no dedup — the old value is now freed at release instead
///   of at write time). [`Self::rollback_to`] restores entries newest first; `None` = the key was
///   not in `working` and is removed again, so reads fall through to the committed store as before
///   the write (restoring it as a delete would hide the committed value).
/// - Sticky writes ([`Self::store_sticky`]) survive every rollback inside the transaction: a
///   rollback first restores the exact earlier state, then re-applies, in their original order,
///   the sticky writes it undid. Only [`Self::discard_tx`] drops them. They exist for the signed-
///   call replay guard: a rejected signed call must keep its signature burned.
///
/// Alloc-only (no `std`), so it builds wherever the journal does.
#[derive(Clone, Debug, Default)]
pub struct PerpByteOverlay {
    /// Block-scoped: key → latest bytes written this block (empty = resident delete).
    working: HashMap<B256, Vec<u8>>,
    /// Tx-scoped undo records, oldest first: `(key, entry before the write)`.
    undo: Vec<(B256, Option<Vec<u8>>)>,
    /// Tx-scoped sticky writes, ordered by the undo index of the write: `(index, key, bytes)`.
    sticky: Vec<(usize, B256, Vec<u8>)>,
    /// Monotonic write counter (sticky writes included; rollbacks and replays never move it).
    write_count: u64,
    /// Monotonic count of the sticky writes among them (replays not counted).
    sticky_write_count: u64,
}

impl PerpByteOverlay {
    /// The bytes written to `key` this block (`Some(empty)` = deleted this block); `None` = not
    /// written this block — the reader falls through to the committed store.
    #[inline]
    pub fn get(&self, key: &B256) -> Option<&[u8]> {
        self.working.get(key).map(Vec::as_slice)
    }

    /// Whether `key` was written this block (a delete included) — the committed store is stale
    /// for it.
    #[inline]
    pub fn contains(&self, key: &B256) -> bool {
        self.working.contains_key(key)
    }

    /// Writes `value` to `key` (empty = delete), recording the previous entry.
    #[inline]
    pub fn store(&mut self, key: B256, value: Vec<u8>) {
        self.put(key, value);
        self.write_count += 1;
    }

    /// [`Self::store`], and the write survives every rollback of this transaction (see the type
    /// docs); only [`Self::discard_tx`] drops it.
    #[inline]
    pub fn store_sticky(&mut self, key: B256, value: Vec<u8>) {
        self.sticky.push((self.undo.len(), key, value.clone()));
        self.store(key, value);
        self.sticky_write_count += 1;
    }

    /// The write itself: no counter.
    #[inline]
    fn put(&mut self, key: B256, value: Vec<u8>) {
        let prev = self.working.insert(key, value);
        self.undo.push((key, prev));
    }

    /// Undoes every write recorded at index `>= pos`, newest first, then re-applies the sticky
    /// writes among them in their original order (as new writes, so an outer rollback undoes and
    /// replays them again; not counted). `pos >= undo_len()` is a no-op.
    pub fn rollback_to(&mut self, pos: usize) {
        if pos >= self.undo.len() {
            return;
        }
        for (key, prev) in self.undo.drain(pos..).rev() {
            match prev {
                Some(v) => {
                    self.working.insert(key, v);
                }
                None => {
                    self.working.remove(&key);
                }
            }
        }
        let first = self.sticky.partition_point(|(at, _, _)| *at < pos);
        if first < self.sticky.len() {
            for (_, key, value) in self.sticky.split_off(first) {
                self.sticky.push((self.undo.len(), key, value.clone()));
                self.put(key, value);
            }
        }
    }

    /// Discards the whole transaction: rolls back to its start WITHOUT re-applying the sticky
    /// writes, and drops the log. Idempotent.
    #[inline]
    pub fn discard_tx(&mut self) {
        self.sticky.clear();
        self.rollback_to(0);
        self.undo.clear();
    }

    /// Commits the transaction: drops the undo log and the sticky list, keeping every value.
    #[inline]
    pub fn release_tx(&mut self) {
        self.undo.clear();
        self.sticky.clear();
    }

    /// Drains the block's net writes (empty bytes = delete; no decoded value — a byte tier) and
    /// releases the undo log: the block boundary is also a tx boundary.
    pub fn take_delta(&mut self) -> PerpDelta {
        let delta = core::mem::take(&mut self.working)
            .into_iter()
            .map(|(k, bytes)| (k, PerpDeltaEntry { decoded: None, bytes }))
            .collect();
        self.release_tx();
        delta
    }

    /// Length of the undo log — the position a savepoint records; `> 0` iff this transaction
    /// wrote.
    #[inline]
    pub fn undo_len(&self) -> usize {
        self.undo.len()
    }

    /// Monotonic count of writes (see the field docs).
    #[inline]
    pub fn write_count(&self) -> u64 {
        self.write_count
    }

    /// Monotonic count of sticky writes.
    #[inline]
    pub fn sticky_write_count(&self) -> u64 {
        self.sticky_write_count
    }

    /// Number of keys written this block.
    #[inline]
    pub fn len(&self) -> usize {
        self.working.len()
    }

    /// Whether nothing was written this block.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.working.is_empty()
    }

    /// The keys written this block with their latest bytes, in no particular order.
    #[inline]
    pub fn iter(&self) -> hash_map::Iter<'_, B256, Vec<u8>> {
        self.working.iter()
    }
}

impl<'a> IntoIterator for &'a PerpByteOverlay {
    type Item = (&'a B256, &'a Vec<u8>);
    type IntoIter = hash_map::Iter<'a, B256, Vec<u8>>;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.working.iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn k(n: u8) -> B256 {
        B256::repeat_byte(n)
    }

    fn get(o: &PerpByteOverlay, n: u8) -> Option<Vec<u8>> {
        o.get(&k(n)).map(<[u8]>::to_vec)
    }

    #[test]
    fn rollback_restores_values_deletes_and_absence() {
        let mut o = PerpByteOverlay::default();
        o.store(k(1), vec![1]);
        o.store(k(2), vec![]); // a delete this block
        o.release_tx();

        let pos = o.undo_len();
        assert_eq!(pos, 0);
        o.store(k(1), vec![9]);
        o.store(k(2), vec![2]);
        o.store(k(3), vec![3]);
        o.store(k(3), vec![]);
        o.rollback_to(pos);
        assert_eq!(get(&o, 1), Some(vec![1]), "a value comes back");
        assert_eq!(get(&o, 2), Some(vec![]), "a delete comes back as a delete");
        assert!(!o.contains(&k(3)), "a key first written after the savepoint is absent again");
        assert_eq!(o.write_count(), 6, "never decremented");
        assert_eq!(o.undo_len(), 0);
    }

    #[test]
    fn rollback_past_the_end_is_a_no_op() {
        let mut o = PerpByteOverlay::default();
        o.store(k(1), vec![1]);
        o.rollback_to(1);
        o.rollback_to(5);
        assert_eq!(get(&o, 1), Some(vec![1]));
        assert_eq!(o.undo_len(), 1);
    }

    #[test]
    fn sticky_writes_survive_rollbacks_and_replay_in_order() {
        let mut o = PerpByteOverlay::default();
        o.store(k(1), vec![1]);
        let outer = o.undo_len();
        o.store(k(2), vec![2]);
        let inner = o.undo_len();
        o.store(k(3), vec![3]);
        o.store_sticky(k(4), vec![4]);
        o.store(k(4), vec![44]); // a later non-sticky write to a sticky key loses to it
        o.store_sticky(k(5), vec![5]);
        o.store_sticky(k(5), vec![55]); // replayed in order: the last one wins
        o.rollback_to(inner);
        assert_eq!((get(&o, 2), get(&o, 3)), (Some(vec![2]), None));
        assert_eq!((get(&o, 4), get(&o, 5)), (Some(vec![4]), Some(vec![55])));
        assert_eq!(o.sticky_write_count(), 3, "replays are not counted");
        assert_eq!(o.write_count(), 7);

        // An outer rollback undoes and replays them again (idempotent).
        o.store(k(5), vec![0]);
        o.rollback_to(outer);
        assert_eq!((get(&o, 1), get(&o, 2), get(&o, 3)), (Some(vec![1]), None, None));
        assert_eq!((get(&o, 4), get(&o, 5)), (Some(vec![4]), Some(vec![55])));

        // A rollback whose target is past a sticky write leaves it alone.
        let after = o.undo_len();
        o.store(k(6), vec![6]);
        o.rollback_to(after);
        assert_eq!(get(&o, 5), Some(vec![55]));
        assert!(!o.contains(&k(6)));
    }

    #[test]
    fn discard_tx_drops_sticky_writes_and_release_keeps_everything() {
        let mut o = PerpByteOverlay::default();
        o.store(k(1), vec![1]);
        o.release_tx(); // tx 1 committed
        o.store(k(1), vec![2]);
        o.store_sticky(k(2), vec![2]);
        o.discard_tx();
        assert_eq!((get(&o, 1), get(&o, 2)), (Some(vec![1]), None), "only tx 1 remains");
        assert_eq!(o.undo_len(), 0);
        o.discard_tx(); // idempotent
        assert_eq!(get(&o, 1), Some(vec![1]));

        o.store_sticky(k(3), vec![3]);
        o.store(k(4), vec![4]);
        o.release_tx();
        o.rollback_to(0);
        o.discard_tx();
        assert_eq!((get(&o, 3), get(&o, 4)), (Some(vec![3]), Some(vec![4])), "released = kept");
    }

    #[test]
    fn take_delta_drains_the_block_and_releases() {
        let mut o = PerpByteOverlay::default();
        o.store(k(1), vec![1]);
        o.store(k(1), vec![2]);
        o.store_sticky(k(2), vec![]);
        let d = o.take_delta();
        assert_eq!(d.len(), 2);
        assert_eq!(d[&k(1)].bytes, vec![2]);
        assert!(d[&k(2)].bytes.is_empty() && d[&k(2)].decoded.is_none());
        assert!(o.is_empty() && o.undo_len() == 0);
        o.rollback_to(0);
        assert!(o.is_empty(), "nothing left to roll back or replay");
    }

    #[test]
    fn iterates_the_block_writes() {
        let mut o = PerpByteOverlay::default();
        o.store(k(1), vec![1]);
        o.store(k(2), vec![]);
        let mut seen: Vec<(B256, Vec<u8>)> = (&o).into_iter().map(|(k, v)| (*k, v.clone())).collect();
        seen.sort();
        assert_eq!(seen, vec![(k(1), vec![1]), (k(2), vec![])]);
        assert_eq!(o.iter().count(), o.len());
    }

    /// Property: under random store / sticky store / savepoint / commit / rollback / tx-boundary
    /// operations, the overlay equals a reference that snapshots the map at every savepoint and,
    /// on rollback, becomes that snapshot plus the sticky writes made since, in order.
    #[test]
    fn matches_a_snapshot_reference_under_nested_savepoints() {
        type Map = BTreeMap<B256, Vec<u8>>;
        /// An open savepoint: undo position, model snapshot, sticky writes made since.
        type Open = (usize, Map, Vec<(B256, Vec<u8>)>);
        let mut o = PerpByteOverlay::default();
        let mut model = Map::new();
        let mut stack: Vec<Open> = Vec::new();
        let mut tx_start = Map::new();
        let mut s: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut rng = move || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        let (mut rollbacks, mut writes, mut stickies) = (0, 0u64, 0u64);
        for step in 0..30_000 {
            match rng() % 12 {
                0..=3 => {
                    let key = k((rng() % 6) as u8);
                    let val = vec![(rng() % 251) as u8; (rng() % 3) as usize];
                    o.store(key, val.clone());
                    model.insert(key, val);
                    writes += 1;
                }
                4 => {
                    let key = k((rng() % 6) as u8);
                    let val = vec![(rng() % 251) as u8; 1 + (rng() % 2) as usize];
                    o.store_sticky(key, val.clone());
                    model.insert(key, val.clone());
                    for (_, _, since) in stack.iter_mut() {
                        since.push((key, val.clone()));
                    }
                    writes += 1;
                    stickies += 1;
                }
                5..=6 => {
                    if stack.len() < 8 {
                        stack.push((o.undo_len(), model.clone(), Vec::new()));
                    }
                }
                7 => {
                    // Close the innermost savepoint: its sticky writes still count for the outer.
                    stack.pop();
                }
                8..=9 => {
                    if let Some((pos, snap, since)) = stack.pop() {
                        o.rollback_to(pos);
                        model = snap;
                        for (key, val) in since {
                            model.insert(key, val);
                        }
                        rollbacks += 1;
                    }
                }
                10 => {
                    if stack.is_empty() {
                        o.release_tx();
                        tx_start = model.clone();
                    }
                }
                _ => {
                    if stack.is_empty() {
                        o.discard_tx();
                        model = tx_start.clone();
                    }
                }
            }
            let got: Map = o.iter().map(|(k, v)| (*k, v.clone())).collect();
            assert_eq!(got, model, "step {step}");
            assert_eq!((o.write_count(), o.sticky_write_count()), (writes, stickies));
        }
        assert!(rollbacks > 1_000, "coverage: {rollbacks} rollbacks");
    }
}
