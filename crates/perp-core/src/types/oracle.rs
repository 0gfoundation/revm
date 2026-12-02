//! Oracle price state types.

use serde::{Deserialize, Serialize};

use crate::error::{perp_overflow, PerpError};

pub const PRICE_BASIS_WINDOW_SIZE: usize = 30;

/// 30-second rolling top-of-book mid-price window for the Price 2 component.
///
/// Each sample stores a mid-price change point and its Unix-second timestamp.
/// Price2 derives basis when an oracle checkpoint closes an interval.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct PriceBasisWindow {
    #[serde(default)]
    pub timestamps: [u64; PRICE_BASIS_WINDOW_SIZE],
    #[serde(default)]
    pub mid_prices: [u64; PRICE_BASIS_WINDOW_SIZE],
    pub write_idx: u8,
    pub count: u8,
    /// Unix-second timestamp of the last sample that was pushed.
    pub last_sample_ts: u64,
    /// Latest observed mid price.
    #[serde(default)]
    pub last_mid_price: u64,
}

impl Default for PriceBasisWindow {
    fn default() -> Self {
        Self {
            timestamps: [0u64; PRICE_BASIS_WINDOW_SIZE],
            mid_prices: [0u64; PRICE_BASIS_WINDOW_SIZE],
            write_idx: 0,
            count: 0,
            last_sample_ts: 0,
            last_mid_price: 0,
        }
    }
}

impl PriceBasisWindow {
    /// Pushes one mid-price sample into the ring buffer.
    #[inline]
    pub fn push_sample(&mut self, timestamp: u64, mid_price: u64) {
        let idx = self.write_idx as usize;
        self.timestamps[idx] = timestamp;
        self.mid_prices[idx] = mid_price;
        self.write_idx = (self.write_idx + 1) % PRICE_BASIS_WINDOW_SIZE as u8;
        if (self.count as usize) < PRICE_BASIS_WINDOW_SIZE {
            self.count += 1;
        }
    }

    /// Records a top-of-book mid-price observation for `timestamp`. Returns `true` if the window
    /// was mutated, `false` if the observation was ignored (a same-or-older timestamp, which is
    /// every quote change after the first within a block-SECOND: the block timestamp is constant
    /// within a block, and consecutive blocks can share a second) — so the caller can skip
    /// re-storing an unchanged ~hundreds-of-bytes blob (P4/#17).
    #[must_use]
    pub fn record_observation(&mut self, timestamp: u64, mid_price: u64) -> bool {
        if self.count == 0 {
            self.push_sample(timestamp, mid_price);
            self.last_sample_ts = timestamp;
            self.last_mid_price = mid_price;
            return true;
        }

        if timestamp <= self.last_sample_ts {
            return false;
        }

        self.push_sample(timestamp, mid_price);
        self.last_sample_ts = timestamp;
        self.last_mid_price = mid_price;
        true
    }

    /// Time-weighted average `mid - index_at_time` over the latest basis window.
    #[inline]
    pub fn moving_average_basis(
        &self,
        index_history: &IndexPriceHistory,
        end_ts: u64,
    ) -> Result<i64, PerpError> {
        if end_ts == 0 {
            return Ok(0);
        }
        if self.count == 0 {
            return Ok(0);
        }

        let window_start_ts = end_ts.saturating_sub(PRICE_BASIS_WINDOW_SIZE as u64);
        let mut weighted_sum = 0i128;

        let mut cursor_ts = end_ts;
        let mut mid_offset = 0usize;
        let mut active_mid = self.next_mid_before(cursor_ts, &mut mid_offset);
        let mut index_pos = index_history.checkpoints.len();
        let mut active_index = previous_index_before(index_history, cursor_ts, &mut index_pos);

        // Walk backward across every boundary where either mid or index changes.
        while cursor_ts > window_start_ts {
            let (mid_ts, mid_price) = match active_mid {
                Some(sample) => sample,
                None => break,
            };
            let (index_ts, index_price) = match active_index {
                Some(checkpoint) => checkpoint,
                None => break,
            };

            let segment_start_ts = window_start_ts.max(mid_ts).max(index_ts);
            let weight = cursor_ts.saturating_sub(segment_start_ts);
            if weight > 0 {
                weighted_sum += (mid_price as i128 - index_price as i128) * weight as i128;
            }

            cursor_ts = segment_start_ts;
            if cursor_ts == window_start_ts {
                break;
            }

            if cursor_ts == mid_ts {
                active_mid = self.next_mid_before(cursor_ts, &mut mid_offset);
            }
            if cursor_ts == index_ts {
                active_index = previous_index_before(index_history, cursor_ts, &mut index_pos);
            }
        }

        let window_weight = end_ts.saturating_sub(window_start_ts);
        if window_weight == 0 {
            Ok(0)
        } else {
            i64::try_from(weighted_sum / window_weight as i128)
                .map_err(|_| perp_overflow("price basis window: moving average"))
        }
    }

    fn next_mid_before(&self, timestamp: u64, reverse_offset: &mut usize) -> Option<(u64, u64)> {
        let n = self.count as usize;
        while *reverse_offset < n {
            let (sample_ts, mid_price) = self.mid_sample_from_newest(*reverse_offset);
            *reverse_offset += 1;
            if sample_ts < timestamp {
                return Some((sample_ts, mid_price));
            }
        }
        None
    }

    fn mid_sample_from_newest(&self, reverse_offset: usize) -> (u64, u64) {
        let n = self.count as usize;
        let oldest_idx = if n == PRICE_BASIS_WINDOW_SIZE {
            self.write_idx as usize
        } else {
            0
        };
        let chronological_offset = n - 1 - reverse_offset;
        let idx = (oldest_idx + chronological_offset) % PRICE_BASIS_WINDOW_SIZE;
        (self.timestamps[idx], self.mid_prices[idx])
    }
}

fn previous_index_before(
    index_history: &IndexPriceHistory,
    timestamp: u64,
    index_pos: &mut usize,
) -> Option<(u64, u64)> {
    while *index_pos > 0 {
        *index_pos -= 1;
        let state = &index_history.checkpoints[*index_pos];
        if state.timestamp < timestamp {
            return Some((state.timestamp, state.index_price));
        }
    }
    None
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct IndexPriceHistory {
    pub checkpoints: Vec<IndexPriceState>,
}

impl IndexPriceHistory {
    #[inline]
    pub fn push(&mut self, state: IndexPriceState, max_checkpoints: usize) {
        if self.insert(state) {
            self.keep_newest(max_checkpoints.max(1));
        }
    }

    /// [`Self::push`] that never drops a checkpoint the basis window ending at `window_end` reads
    /// ([`PriceBasisWindow::moving_average_basis`]): every checkpoint newer than
    /// `window_end − PRICE_BASIS_WINDOW_SIZE`, and the latest one at or before it (the index in
    /// force when the window opens). It keeps more than `max_checkpoints` only when those need it.
    ///
    /// SIDE-1 (sibling F): the engine sizes `max_checkpoints` from the CURRENT `priceUpdateInterval`
    /// (`⌈30 / P⌉ + 2`), so right after a raise it would truncate a history written at the finer
    /// old cadence below what the window still spans — the basis then covered only part of the 30 s
    /// it divides by, understated for one push. Identical to `push` while the interval is constant:
    /// the needed checkpoints are then the pushed windows in `(window_end − 30, window_end]`, at
    /// most `⌈30 / P⌉` multiples of P, plus one older — within `⌈30 / P⌉ + 2`.
    #[inline]
    pub fn push_retaining(&mut self, state: IndexPriceState, max_checkpoints: usize, window_end: u64) {
        if !self.insert(state) {
            return;
        }
        let window_start = window_end.saturating_sub(PRICE_BASIS_WINDOW_SIZE as u64);
        let newer = self.checkpoints.iter().filter(|c| c.timestamp > window_start).count();
        let needed = newer + usize::from(newer < self.checkpoints.len());
        self.keep_newest(max_checkpoints.max(1).max(needed));
    }

    /// Inserts `state` in timestamp order (replacing the price of a checkpoint at the same
    /// timestamp); `false`, and nothing done, for a zero price. A checkpoint is the index alone:
    /// `mark_lag` is dropped (zeroed, so it is not serialized).
    fn insert(&mut self, state: IndexPriceState) -> bool {
        if state.index_price == 0 {
            return false;
        }
        if let Some(existing) = self
            .checkpoints
            .iter_mut()
            .find(|checkpoint| checkpoint.timestamp == state.timestamp)
        {
            existing.index_price = state.index_price;
        } else {
            self.checkpoints.push(IndexPriceState { mark_lag: 0, ..state });
        }
        self.checkpoints
            .sort_unstable_by_key(|state| state.timestamp);
        true
    }

    /// Drops the oldest checkpoints beyond `keep`.
    fn keep_newest(&mut self, keep: usize) {
        if self.checkpoints.len() > keep {
            let drain_len = self.checkpoints.len() - keep;
            self.checkpoints.drain(0..drain_len);
        }
    }

    #[inline]
    pub fn price_at_or_before(&self, timestamp: u64) -> Option<u64> {
        self.checkpoints
            .iter()
            .filter(|state| state.timestamp <= timestamp)
            .max_by_key(|state| state.timestamp)
            .map(|state| state.index_price)
    }
}

/// Per-market funding state — auto-updated by updateIndexPrice at epoch boundaries.
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq, Eq)]
pub struct FundingState {
    /// Last computed funding rate in FUNDING_RATE_ONE units (1e6 = 100%).
    pub last_funding_rate: i64,
    /// Unix-second timestamp of the next funding settlement (0 = not yet started).
    pub next_funding_ts: u64,
    /// Cumulative funding index: Σ over epoch boundaries of `mark_price * rate`.
    /// Positions settle funding lazily against `index − position.last_funding_index`
    /// (see `calc_funding_payment`). Starts at 0 at genesis.
    #[serde(default)]
    pub cumulative_funding_index: i128,
}

/// Per-market linearly-weighted premium index accumulator for funding rate calculation.
///
/// Funding rate = weighted average of premium index over the epoch, where the k-th
/// sample (1-indexed from epoch start) has weight k.  Older samples get lower weight.
///
/// The samples are `i128` (T2), each at most [`crate::math::PI_CAP`] = `2^70` (the engine caps it
/// when it computes one) and above `−10^6`, so `|Σ k · PI_k| < 2^119` on every reachable
/// accumulator: no arithmetic here can fail on one, and [`Self::average`] is not narrowed. The
/// checked operations stay, for totality on a state the engine never writes.
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq, Eq)]
pub struct PremiumIndexAccumulator {
    /// Σ(k × PI_k) in FUNDING_RATE_ONE = 1_000_000 units.
    pub weighted_sum: i128,
    /// Number of samples pushed in the current epoch.
    pub sample_count: u64,
    /// Unix-second timestamp of the first sample in this epoch (0 = not started).
    pub epoch_start_ts: u64,
    /// Last known premium index used for forward-filling missing sample slots.
    ///
    /// `i128` since T2, encoded with [`crate::as_bin::compact_i128`]: byte-identical to the former
    /// `i64` field for every value in its range (a value past it used to revert the oracle tick, so
    /// no stored byte differs), rmp's 16-byte `bin` beyond.
    #[serde(default, serialize_with = "crate::as_bin::compact_i128")]
    pub last_pi: i128,
    /// Timestamp of the latest filled sample slot.
    #[serde(default)]
    pub last_sample_ts: u64,
}

impl PremiumIndexAccumulator {
    /// Push one premium-index slot. Weight = sample_count + 1 (1-indexed).
    fn push_slot(&mut self, pi: i128) -> Result<(), PerpError> {
        let next_count = self
            .sample_count
            .checked_add(1)
            .ok_or_else(|| perp_overflow("premium accumulator: sample count"))?;
        let weighted = pi
            .checked_mul(i128::from(next_count))
            .ok_or_else(|| perp_overflow("premium accumulator: weighted sample"))?;
        self.weighted_sum = self
            .weighted_sum
            .checked_add(weighted)
            .ok_or_else(|| perp_overflow("premium accumulator: weighted sum"))?;
        self.sample_count = next_count;
        Ok(())
    }

    /// Starts a fresh epoch with the observed premium index at `timestamp`.
    #[inline]
    pub fn start_epoch(
        &mut self,
        epoch_start_ts: u64,
        timestamp: u64,
        pi: i128,
    ) -> Result<(), PerpError> {
        self.weighted_sum = 0;
        self.sample_count = 0;
        self.epoch_start_ts = epoch_start_ts;
        self.last_pi = pi;
        self.last_sample_ts = timestamp;
        self.push_slot(pi)
    }

    /// Fills sample slots through `end_ts`.
    ///
    /// The slots are the MULTIPLES of `sample_interval` in `(last_sample_ts, end_ts]` — an absolute
    /// grid (SIDE-1), not the relative `last_sample_ts + k · sample_interval`. The two are the same
    /// slots whenever `last_sample_ts` is itself a multiple of `sample_interval`, which every state
    /// a constant `priceUpdateInterval` reaches is (each accepted window is floored to it, and the
    /// fills and epoch starts store only those windows and grid slots). They differ only once
    /// `updateMarket` changed the interval with a slot already on the old grid: the relative form
    /// then walked a residue off the new grid that no pushed window ever met again, so no later
    /// push's PI landed (the epoch averaged a frozen sample until it rolled over), and a raise
    /// could drop a push outright. On the absolute grid every accepted push lands its own slot,
    /// because its window is floored to the interval in force; a change takes effect from the
    /// last filled slot, so the epoch's earlier slots stay on the old grid.
    ///
    /// Slots before `end_ts` use the latest known PI. If `endpoint_pi` is set
    /// and `end_ts` lands exactly on a sample slot, the endpoint slot uses it.
    ///
    /// O(1) (Q2): the `n = ⌊end_ts / P⌋ − ⌊last_sample_ts / P⌋` slots (`P = sample_interval`) are
    /// folded in one step instead of one push each. They carry weights `c + 1 ..= c + n` (`c` the
    /// count so far), whose sum is `n · c + n(n + 1)/2`, all at `last_pi` — then the endpoint
    /// slot, when it is `end_ts` itself, swaps `last_pi` for `endpoint_pi` at its weight `c + n`.
    /// The same state as filling slot by slot (`fill_slots_until_reference` in the tests), so a
    /// long gap or an epoch of many slots (`fundingInterval / priceUpdateInterval` has no protocol
    /// bound) costs nothing extra. Refuses everything the loop refused — a first slot past
    /// `u64::MAX`, a count or a weighted sum past its width — and, on a reachable accumulator,
    /// nothing more while the epoch's sums stay representable. It can refuse more beyond that: it adds `last_pi`
    /// over all `n` slots before swapping the endpoint in, so its intermediate sum can lie
    /// further from zero than any partial sum of the loop. But a reachable sum is `Σ k · PI_k`
    /// over one epoch's slots with every `PI_k` in `(−10^6, 2^70]` ([`crate::math::PI_CAP`]), so
    /// every intermediate here stays below `2^119` and neither form refuses on a reachable
    /// accumulator (`premium_fill_tests` pins the difference on an unreachable one, and the cap's
    /// extreme).
    ///
    /// An epoch holds at most one year of one-second slots, within the count
    /// [`crate::math::PI_CAP`]'s proof assumes, whatever the interval changes: its slots are distinct
    /// integer seconds in `[epoch_start_ts, epoch_start_ts + 1 year)`, because the engine fills a
    /// slot only before the funding boundary in force, and every boundary in force is one
    /// `fundingInterval` (≤ one year) after the epoch's start — an `updateMarket` resize included
    /// (SIDE-1 D3, `perp_engine::risk::market`: the boundary becomes `epoch_start + F_new`, and the
    /// slots it finds all lie before the old one).
    #[inline]
    pub fn fill_slots_until(
        &mut self,
        end_ts: u64,
        sample_interval: u64,
        endpoint_pi: Option<i128>,
    ) -> Result<(), PerpError> {
        if sample_interval == 0 || self.last_sample_ts == 0 || end_ts <= self.last_sample_ts {
            return Ok(());
        }
        let k_last = self.last_sample_ts / sample_interval;
        // The loop's first-slot refusal — the first grid slot after `last_sample_ts` past
        // `u64::MAX` — kept even when no slot fits before `end_ts`. `k_last + 1` cannot overflow:
        // `k_last ≤ last_sample_ts < end_ts`.
        (k_last + 1)
            .checked_mul(sample_interval)
            .ok_or_else(|| perp_overflow("premium accumulator: sample timestamp"))?;
        // `end_ts > last_sample_ts`, so `k_end ≥ k_last`.
        let k_end = end_ts / sample_interval;
        let n = k_end - k_last;
        if n == 0 {
            return Ok(());
        }
        let c = self.sample_count;
        let count = c
            .checked_add(n)
            .ok_or_else(|| perp_overflow("premium accumulator: sample count"))?;
        // Σ k for k = c+1 ..= c+n, in u128: `n · (n + 1)` < 2^128 for any u64 `n`.
        let weights = (n as u128)
            .checked_mul(c as u128)
            .and_then(|a| a.checked_add((n as u128) * (n as u128 + 1) / 2))
            .and_then(|v| i128::try_from(v).ok())
            .ok_or_else(|| perp_overflow("premium accumulator: weighted sample"))?;
        let mut weighted_sum = self
            .last_pi
            .checked_mul(weights)
            .and_then(|v| self.weighted_sum.checked_add(v))
            .ok_or_else(|| perp_overflow("premium accumulator: weighted sum"))?;
        // The last grid slot `≤ end_ts`, so it cannot overflow.
        let last_slot = k_end * sample_interval;
        let mut last_pi = self.last_pi;
        if let Some(pi) = endpoint_pi.filter(|_| last_slot == end_ts) {
            weighted_sum = pi
                .checked_sub(self.last_pi)
                .and_then(|d| d.checked_mul(i128::from(count)))
                .and_then(|v| weighted_sum.checked_add(v))
                .ok_or_else(|| perp_overflow("premium accumulator: weighted sum"))?;
            last_pi = pi;
        }
        self.weighted_sum = weighted_sum;
        self.sample_count = count;
        self.last_pi = last_pi;
        self.last_sample_ts = last_slot;
        Ok(())
    }

    /// Linearly-weighted average: Σ(k·PI_k) / Σk = weighted_sum / (n·(n+1)/2), truncated toward
    /// zero.
    ///
    /// `i128`, NOT narrowed (T2): it used to be refused past `i64` ("premium accumulator: average")
    /// and with it the oracle tick. The total weight is `< 2^127` for any `u64` count, so its
    /// conversion cannot fail, and it is `≥ 1` here, so the division cannot either. The checked
    /// forms stay for totality.
    #[inline]
    pub fn average(&self) -> Result<i128, PerpError> {
        if self.sample_count == 0 {
            return Ok(0);
        }
        let total_weight = u128::from(self.sample_count)
            .checked_mul(u128::from(self.sample_count.saturating_add(1)))
            .ok_or_else(|| perp_overflow("premium accumulator: total weight"))?
            / 2;
        let total_weight = i128::try_from(total_weight)
            .map_err(|_| perp_overflow("premium accumulator: total weight"))?;
        Ok(self.weighted_sum / total_weight)
    }
}

/// EWMA of the top-of-book basis `mid − index`, for markets on [`Market::basis_mode`]
/// `BASIS_MODE_EWMA`. Coexists with [`PriceBasisWindow`], which the USD-M markets keep.
///
/// Sampled at ORACLE cadence against the index being published, not on every best-quote change
/// against a historical index. Measuring contemporaneously is what keeps this a basis rather
/// than a lagged mid: averaging `mid(t) − index(t)` leaves a term proportional to index
/// VELOCITY, so a steadily-moving index biases price2 even with the book glued to it.
///
/// Positional msgpack — fields may only ever be APPENDED.
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq, Eq)]
pub struct PriceBasisEwma {
    /// `mid − index` carried at [`crate::math::INDEX_SCALE`] resolution, so a sub-unit step
    /// accumulates instead of truncating to nothing.
    pub basis_scaled: i128,
    /// Oracle timestamp of the last sample. `0` = never sampled, so the next sample seeds.
    pub last_sample_ts: u64,
}

/// Per-market index price state written by the oracle.
#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct IndexPriceState {
    pub index_price: u64,
    /// The (floored) window of the last accepted push — the INDEX's time, what `getIndexPrice`
    /// returns as `lastTimestamp` and the staleness gate compares against.
    pub timestamp: u64,
    /// How many seconds the stored MARK's window trails [`Self::timestamp`] — see
    /// [`Self::mark_ts`]. `0` whenever the push that wrote `timestamp` also (re)computed the mark:
    /// every push on a normal or reduce-only market, from either selector. Only a push on a HALTED
    /// market (the emergency stop) records the index without the mark, and sets it to `timestamp −`
    /// the mark's window, so the mark keeps its own age through the halt (owner rule Q10's
    /// stale-mark test reads it).
    ///
    /// # Serialized LAST, and only when non-zero
    ///
    /// `skip_serializing_if` drops the element at `0` and rmp-serde writes the positional array
    /// header from the NON-skipped field count: a state written by a normal push encodes
    /// byte-identically to the 2-element layout before the field existed (fixarray header `0x92`),
    /// and a 2-element blob decodes to `0`. A halted push's state appends a third element under
    /// `0x93`. Only sound for the LAST field (see `PerpPosition::liq_quarantined`, the same rule).
    /// [`IndexPriceHistory`] checkpoints never carry it (`insert` zeroes it): they are index
    /// history, and stay byte-identical whatever the mark did.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub mark_lag: u64,
}

impl IndexPriceState {
    /// The window the stored MARK was computed at: `timestamp − mark_lag`. Equal to `timestamp`
    /// except after a push on a halted market, which advances the index's time while the mark
    /// stays frozen (`0` while no push has computed a mark yet). The mark's age is
    /// `block time − mark_ts()`.
    #[inline]
    pub fn mark_ts(&self) -> u64 {
        self.timestamp.saturating_sub(self.mark_lag)
    }
}

/// `skip_serializing_if` predicate of [`IndexPriceState::mark_lag`].
#[inline]
fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

/// Per-market state for the two non-default index paths: the book-derived EWMA used while
/// there is no external feed, and the ramp that hands control back when the feed returns.
///
/// Positional msgpack — fields may only ever be APPENDED.
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq, Eq)]
pub struct IndexModeState {
    /// The index price carried at `INDEX_SCALE` times the market's own price resolution.
    ///
    /// This exists because one EWMA step moves the index by a FRACTION of a price unit:
    /// at `price_decimals = 2` and a 15 s tick, a book displacement under ~$1.21 rounds to
    /// zero, and because the truncated value is fed back as the next tick's input the oracle
    /// then never moves at all. Carrying the state six decimals finer makes the accumulation
    /// exact — `index_scaled += alpha * ipd` is an integer add — and truncation happens once,
    /// at the point the value is exposed.
    ///
    /// Maintained on BOTH paths (the external path writes `index_price * INDEX_SCALE`), so the
    /// book path never needs a seeding special case.
    pub index_scaled: u128,
    /// Whether the last accepted update came from the book path. Drives ramp entry.
    pub from_book: bool,
    /// Index price the handover ramp interpolates FROM. `0` = no ramp in flight.
    pub ramp_from: u64,
    /// Timestamp the handover ramp started at.
    pub ramp_start_ts: u64,
}

#[cfg(test)]
mod premium_fill_tests {
    use super::*;

    /// The slot-by-slot loop `fill_slots_until` replaced: the reference it must equal. Its first
    /// slot is the first multiple of `sample_interval` after `last_sample_ts` (SIDE-1, changed in
    /// lockstep with the closed form; it was `last_sample_ts + sample_interval`).
    fn fill_slots_until_reference(
        acc: &mut PremiumIndexAccumulator,
        end_ts: u64,
        sample_interval: u64,
        endpoint_pi: Option<i128>,
    ) -> Result<(), PerpError> {
        if sample_interval == 0 || acc.last_sample_ts == 0 || end_ts <= acc.last_sample_ts {
            return Ok(());
        }
        let mut slot_ts = (acc.last_sample_ts / sample_interval + 1)
            .checked_mul(sample_interval)
            .ok_or_else(|| perp_overflow("premium accumulator: sample timestamp"))?;
        while slot_ts <= end_ts {
            let pi = if endpoint_pi.is_some() && slot_ts == end_ts {
                endpoint_pi.unwrap_or(acc.last_pi)
            } else {
                acc.last_pi
            };
            acc.push_slot(pi)?;
            acc.last_pi = pi;
            acc.last_sample_ts = slot_ts;
            slot_ts = match slot_ts.checked_add(sample_interval) {
                Some(next) => next,
                None => break,
            };
        }
        Ok(())
    }

    fn started(start: u64, pi: i128) -> PremiumIndexAccumulator {
        let mut acc = PremiumIndexAccumulator::default();
        acc.start_epoch(start, start, pi).unwrap();
        acc
    }

    /// A year of one-second slots in one call, to the unit: the start sample at weight 1, slots
    /// 2..=n at PI 7, the endpoint slot n + 1 at PI −3, so `Σ = 7 · n(n+1)/2 − 3(n+1)` with
    /// `n = 31_536_000` (the loop would push 3.15e7 slots).
    #[test]
    fn a_year_of_one_second_slots_is_one_step_and_exact() {
        let mut acc = started(1, 7);
        acc.fill_slots_until(31_536_001, 1, Some(-3)).unwrap();
        let n: i128 = 31_536_000;
        assert_eq!(acc.weighted_sum, 7 * n * (n + 1) / 2 - 3 * (n + 1));
        assert_eq!(
            (acc.sample_count, acc.weighted_sum, acc.last_pi, acc.last_sample_ts),
            (31_536_001, 3_480_817_551_767_997, -3, 31_536_001)
        );
        assert_eq!(acc.average().unwrap(), 6);
    }

    /// The engine-level pin (`premium_accumulator_forward_fills_missing_slots_with_linear_weights`)
    /// at the type: 100 at weights 1..=3, the endpoint 300 at weight 4.
    #[test]
    fn forward_fill_with_an_endpoint_keeps_its_linear_weights() {
        let mut acc = started(15, 100);
        acc.fill_slots_until(60, 15, Some(300)).unwrap();
        assert_eq!((acc.sample_count, acc.weighted_sum), (4, 1_800));
        assert_eq!(acc.average().unwrap(), 180);
    }

    const MAX: u64 = u64::MAX;

    /// `(start, interval, pre-filled slots at PI −13, end_ts, endpoint)`.
    const CASES: [(u64, u64, u64, u64, Option<i128>); 13] = [
        (15, 15, 0, 60, Some(300)),
        // The endpoint is off the grid, so it does not apply.
        (15, 15, 0, 61, Some(300)),
        // No slot fits: n = 0.
        (15, 15, 0, 29, Some(1)),
        (15, 15, 0, 30, None),
        // end_ts not after the last slot: a no-op.
        (15, 15, 5, 15, Some(9)),
        // An endpoint SWAP after pre-filled slots on a non-unit grid (98 = 14 · 7, 7_098 = 1014 · 7:
        // `the_closed_form_equals_the_slot_loop` asserts the swap), and the same fill ending off
        // the grid (7_104), where the endpoint does not apply.
        (98, 7, 3, 7_098, Some(-50)),
        (98, 7, 3, 7_104, Some(-50)),
        // An OFF-grid start (SIDE-1: 100 is no multiple of 7): the slots are 105, 112, …, so 7_100
        // (= 100 + 1000 · 7, the relative grid's endpoint) is not one, and 7_105 is.
        (100, 7, 3, 7_100, Some(-50)),
        (100, 7, 3, 7_105, Some(-50)),
        (1, 1, 0, 2, Some(i64::MIN as i128 / 4)),
        // The top of u64: the grid's last slot below it. `u64::MAX ≡ 5 (mod 10)`, so the fill stops
        // at MAX − 5 and the endpoint is off the grid; `u64::MAX ≡ 0 (mod 15)`, so there it lands.
        (MAX - 30, 10, 0, MAX, Some(5)),
        (MAX - 30, 15, 0, MAX, Some(5)),
        // The first slot itself is past u64::MAX: both refuse.
        (MAX - 5, 10, 0, MAX, Some(5)),
    ];

    #[test]
    fn the_closed_form_equals_the_slot_loop() {
        for (start, interval, prefilled, end_ts, endpoint) in CASES {
            let mut acc = started(start, 11);
            for _ in 0..prefilled {
                acc.push_slot(-13).unwrap();
            }
            acc.last_pi = -13;
            let mut reference = acc.clone();
            let got = acc.fill_slots_until(end_ts, interval, endpoint);
            let want = fill_slots_until_reference(&mut reference, end_ts, interval, endpoint);
            let case = (start, interval, prefilled, end_ts, endpoint);
            match (got, want) {
                (Ok(()), Ok(())) => assert_eq!(acc, reference, "{case:?}"),
                (Err(a), Err(b)) => assert_eq!(a.to_string(), b.to_string(), "{case:?}"),
                (a, b) => panic!("{case:?}: closed form {a:?}, loop {b:?}"),
            }
        }
        // The two refusals and the top-of-range fills really are what the table says.
        let mut top = started(MAX - 30, 11);
        top.fill_slots_until(MAX, 10, Some(5)).unwrap();
        assert_eq!((top.sample_count, top.last_sample_ts, top.last_pi), (4, MAX - 5, 11));
        let mut top = started(MAX - 30, 11);
        top.fill_slots_until(MAX, 15, Some(5)).unwrap();
        assert_eq!((top.sample_count, top.last_sample_ts, top.last_pi), (3, MAX, 5));
        assert!(started(MAX - 5, 11).fill_slots_until(MAX, 10, Some(5)).is_err());
        // The non-unit-grid row really swaps its endpoint in after the pre-filled slots: the start
        // 11 at weight 1, −13 at weights 2..=1_003 (three pre-filled, 999 forward-filled) and the
        // endpoint −50 at 1_004.
        let mut swap = started(98, 11);
        for _ in 0..3 {
            swap.push_slot(-13).unwrap();
        }
        swap.last_pi = -13;
        swap.fill_slots_until(7_098, 7, Some(-50)).unwrap();
        assert_eq!((swap.sample_count, swap.last_sample_ts, swap.last_pi), (1_004, 7_098, -50));
        assert_eq!(swap.weighted_sum, 11 - 13 * (1_003 * 1_004 / 2 - 1) - 50 * 1_004);
    }

    /// Where the closed form refuses and the loop does not: `last_pi` is added over all `n` slots
    /// before the endpoint swaps in, so a weighted sum near the top of `i128` overflows in between
    /// while the loop's endpoint push brings it back down. That sum is UNREACHABLE: every sample
    /// is at most [`crate::math::PI_CAP`] and above `−10^6`, so a reachable `|Σ k · PI_k|` is below
    /// `2^119` ([`crate::math::PI_CAP`]'s proof), and the refusal only ever binds on a state the
    /// engine never writes. (The loop's state still has an average: since T2 it is `i128`.)
    #[test]
    fn the_closed_form_refuses_more_only_on_an_unreachable_sum() {
        let mut acc = started(10, 100);
        acc.weighted_sum = i128::MAX - 10;
        assert!(acc.weighted_sum > 1 << 119, "past every reachable sum");
        let mut reference = acc.clone();
        let err = acc.fill_slots_until(11, 1, Some(-1)).unwrap_err();
        assert!(err.is_overflow(), "{err}");
        assert_eq!(err.to_string(), "arithmetic overflow (premium accumulator: weighted sum)");
        fill_slots_until_reference(&mut reference, 11, 1, Some(-1)).unwrap();
        assert_eq!((reference.sample_count, reference.weighted_sum), (2, i128::MAX - 12));
        assert_eq!(reference.average().unwrap(), (i128::MAX - 12) / 3);
    }

    /// [`crate::math::PI_CAP`]'s proof at its extreme (T2): an epoch of the longest admissible
    /// interval (`MAX_MARKET_INTERVAL_SECS` = 31_536_000 s) at one-second slots, ONE sample at the
    /// cap at weight 1 and every other slot at the lowest a sample can be (`−10^6`, a mark of 0
    /// against any index; the real floor is above it). The average is
    /// `(2^70 − 10^6 · (W − 1)) / W = 1_374_195`, `W = 497_259_695_304_001` — far above the `8_000`
    /// where the rate saturates — so the capped and the uncapped samples give the same rate, `+7_500`.
    #[test]
    fn the_pi_cap_proof_at_its_extreme() {
        use crate::math::{calc_funding_rate, MAX_FUNDING_RATE, PI_CAP};
        let mut acc = PremiumIndexAccumulator::default();
        acc.start_epoch(1, 1, PI_CAP).unwrap();
        acc.last_pi = -1_000_000;
        acc.fill_slots_until(31_536_001, 1, None).unwrap();
        assert_eq!(acc.sample_count, 31_536_001);
        assert_eq!(acc.weighted_sum, 683_331_925_413_411_303_424);
        let w: i128 = 31_536_001 * 31_536_002 / 2;
        assert_eq!(w, 497_259_695_304_001);
        assert_eq!(acc.weighted_sum, PI_CAP - 1_000_000 * (w - 1));
        assert_eq!(acc.average().unwrap(), 1_374_195);
        for interest in [-500, 0, 500] {
            assert_eq!(calc_funding_rate(1_374_195, interest), MAX_FUNDING_RATE);
        }
        // The reachable sum's bound: every slot at the cap stays below 2^119.
        let mut top = started(1, PI_CAP);
        top.fill_slots_until(31_536_001, 1, Some(PI_CAP)).unwrap();
        assert_eq!(top.weighted_sum, PI_CAP * w);
        assert!(top.weighted_sum < 1 << 119);
        assert_eq!(top.average().unwrap(), PI_CAP);
    }

    /// The closed form equals the loop at the reachable extreme: an epoch's 31_536_000 slots at
    /// [`crate::math::PI_CAP`], then the endpoint at the lowest sample. The closed form's
    /// intermediate (the cap over every weight, ~`2^118.8`) fits, as the loop's does.
    #[test]
    fn the_closed_form_equals_the_loop_at_the_reachable_extreme() {
        use crate::math::PI_CAP;
        let c: u64 = 31_536_000;
        let mut acc = started(1, PI_CAP);
        acc.sample_count = c;
        acc.weighted_sum = PI_CAP * (c as i128 * (c as i128 + 1) / 2);
        acc.last_sample_ts = c;
        let end_ts = acc.last_sample_ts + 1;
        let mut reference = acc.clone();
        acc.fill_slots_until(end_ts, 1, Some(-999_999)).unwrap();
        fill_slots_until_reference(&mut reference, end_ts, 1, Some(-999_999)).unwrap();
        assert_eq!(acc, reference);
        assert_eq!(acc.sample_count, c + 1);
        assert_eq!(acc.average().unwrap(), reference.average().unwrap());
    }

    /// `last_pi` widened to `i128` with [`crate::as_bin::compact_i128`] (T2): every value in the
    /// former `i64` range encodes to EXACTLY the bytes the `i64` field wrote — pinned as hex,
    /// captured from the parent commit's encoder (`8a204e15`), and against a mirror of the old
    /// struct over a sweep — so no stored byte moves; a value past it (only the cap can be, and
    /// never on a real market) is rmp's 16-byte `bin` and round-trips.
    #[test]
    fn last_pi_encodes_byte_identically_to_the_former_i64_field() {
        use crate::codec::{decode, encode};
        #[derive(Serialize)]
        struct OldAccumulator {
            weighted_sum: i128,
            sample_count: u64,
            epoch_start_ts: u64,
            last_pi: i64,
            last_sample_ts: u64,
        }
        let hex = |b: Vec<u8>| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
        let acc = |weighted_sum, sample_count, epoch_start_ts, last_pi, last_sample_ts| {
            PremiumIndexAccumulator { weighted_sum, sample_count, epoch_start_ts, last_pi, last_sample_ts }
        };
        // Captured at the parent (the `i64` field).
        assert_eq!(
            hex(encode(&acc(i128::MIN, u64::MAX, 1, i64::MIN.into(), u64::MAX)).unwrap()),
            "95c41080000000000000000000000000000000cfffffffffffffffff01d38000000000000000cfffffffffffffffff"
        );
        assert_eq!(
            hex(encode(&acc(123_456_789_012, 28_000, 1_750_000_000, i64::MAX.into(), 1_750_000_123)).unwrap()),
            "95c41000000000000000000000001cbe991a14cd6d60ce684ee180cf7fffffffffffffffce684ee1fb"
        );
        for pi in [0i64, 1, -1, 127, -32, -33, 128, -1_000_000, 1 << 40, i64::MIN, i64::MAX] {
            let new = acc(-5, 3, 15, i128::from(pi), 45);
            let old = OldAccumulator {
                weighted_sum: -5,
                sample_count: 3,
                epoch_start_ts: 15,
                last_pi: pi,
                last_sample_ts: 45,
            };
            assert_eq!(encode(&new).unwrap(), encode(&old).unwrap(), "{pi}");
            assert_eq!(decode::<PremiumIndexAccumulator>(&encode(&old).unwrap()).unwrap(), new);
        }
        for pi in [crate::math::PI_CAP, i128::from(i64::MAX) + 1, i128::from(i64::MIN) - 1] {
            let v = acc(7, 1, 1, pi, 1);
            assert_eq!(decode::<PremiumIndexAccumulator>(&encode(&v).unwrap()).unwrap(), v, "{pi}");
        }
    }

    /// A seeded sweep against the loop: random starts, intervals, pre-fills, gaps and endpoints,
    /// on and off the slot grid.
    #[test]
    fn the_closed_form_equals_the_slot_loop_on_a_random_sweep() {
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut rnd = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for _ in 0..5_000 {
            let interval = 1 + rnd() % 900;
            let start = 1 + rnd() % 1_000_000;
            let pi = (rnd() % 2_000_001) as i128 - 1_000_000;
            let mut acc = started(start, pi);
            for _ in 0..rnd() % 4 {
                acc.push_slot(pi).unwrap();
            }
            let end_ts = start + rnd() % (interval * 200);
            let endpoint = match rnd() % 3 {
                0 => None,
                _ => Some((rnd() % 2_000_001) as i128 - 1_000_000),
            };
            let mut reference = acc.clone();
            acc.fill_slots_until(end_ts, interval, endpoint).unwrap();
            fill_slots_until_reference(&mut reference, end_ts, interval, endpoint).unwrap();
            assert_eq!(acc, reference, "({start}, {interval}, {end_ts}, {endpoint:?})");
        }
    }

    /// SIDE-1, the audit's probe at the type: an epoch started at 1515 on the 15 s grid, then
    /// `priceUpdateInterval` cut to 10 and four pushes on the new grid, PIs 500 / 900 / −400 / 700.
    /// Every push lands its own slot (1520 is forward-filled at weight 2), so the samples are
    /// `100·1 + 100·2 + 500·3 + 900·4 − 400·5 + 700·6 = 7_600` over a total weight of 21: average
    /// 361. Before the fix the slots walked the residue 1525, 1535, … (`1515 + k · 10`), no pushed
    /// window was ever a slot, and the epoch averaged the stale 100 over five slots.
    #[test]
    fn side1_the_audit_probe_samples_on_the_new_grid() {
        let mut acc = started(1515, 100);
        for (ts, pi) in [(1530u64, 500i128), (1540, 900), (1550, -400), (1560, 700)] {
            acc.fill_slots_until(ts, 10, Some(pi)).unwrap();
            assert_eq!((acc.last_sample_ts, acc.last_pi), (ts, pi), "push {ts} lands its slot");
        }
        assert_eq!(
            (acc.sample_count, acc.weighted_sum, acc.last_pi, acc.last_sample_ts),
            (6, 7_600, 700, 1_560)
        );
        assert_eq!(acc.average().unwrap(), 361);
        // A RAISE (15 → 30): the push at 1530 is the first 30 s slot after 1515 and lands, where
        // the relative step (1515 + 30 = 1545 > 1530) filled nothing at all.
        let mut up = started(1515, 100);
        up.fill_slots_until(1530, 30, Some(500)).unwrap();
        assert_eq!(
            (up.sample_count, up.weighted_sum, up.last_pi, up.last_sample_ts),
            (2, 1_100, 500, 1_530)
        );
    }

    /// The closed form BEFORE SIDE-1, verbatim (the relative grid `last_sample_ts + k ·
    /// sample_interval`): the identity oracle of [`side1_on_grid_states_fill_exactly_as_before`].
    fn fill_relative(
        acc: &mut PremiumIndexAccumulator,
        end_ts: u64,
        sample_interval: u64,
        endpoint_pi: Option<i128>,
    ) -> Result<(), PerpError> {
        if sample_interval == 0 || acc.last_sample_ts == 0 || end_ts <= acc.last_sample_ts {
            return Ok(());
        }
        // The loop's first-slot refusal, kept even when no slot fits before `end_ts`.
        acc.last_sample_ts
            .checked_add(sample_interval)
            .ok_or_else(|| perp_overflow("premium accumulator: sample timestamp"))?;
        let n = (end_ts - acc.last_sample_ts) / sample_interval;
        if n == 0 {
            return Ok(());
        }
        let c = acc.sample_count;
        let count = c
            .checked_add(n)
            .ok_or_else(|| perp_overflow("premium accumulator: sample count"))?;
        // Σ k for k = c+1 ..= c+n, in u128: `n · (n + 1)` < 2^128 for any u64 `n`.
        let weights = (n as u128)
            .checked_mul(c as u128)
            .and_then(|a| a.checked_add((n as u128) * (n as u128 + 1) / 2))
            .and_then(|v| i128::try_from(v).ok())
            .ok_or_else(|| perp_overflow("premium accumulator: weighted sample"))?;
        let mut weighted_sum = acc
            .last_pi
            .checked_mul(weights)
            .and_then(|v| acc.weighted_sum.checked_add(v))
            .ok_or_else(|| perp_overflow("premium accumulator: weighted sum"))?;
        // `≤ end_ts`, so it cannot overflow.
        let last_slot = acc.last_sample_ts + n * sample_interval;
        let mut last_pi = acc.last_pi;
        if let Some(pi) = endpoint_pi.filter(|_| last_slot == end_ts) {
            weighted_sum = pi
                .checked_sub(acc.last_pi)
                .and_then(|d| d.checked_mul(i128::from(count)))
                .and_then(|v| weighted_sum.checked_add(v))
                .ok_or_else(|| perp_overflow("premium accumulator: weighted sum"))?;
            last_pi = pi;
        }
        acc.weighted_sum = weighted_sum;
        acc.sample_count = count;
        acc.last_pi = last_pi;
        acc.last_sample_ts = last_slot;
        Ok(())
    }

    /// SIDE-1 changes nothing a constant interval reaches: on 20_000 random states whose last slot
    /// is ON the grid — every state the engine stores while `priceUpdateInterval` never changed —
    /// the absolute-grid fill equals the relative one ([`fill_relative`]), refusals included. The
    /// proof: for `last = a·P`, `⌊end/P⌋ − a = ⌊(end − a·P)/P⌋` (the same `n`), `⌊end/P⌋·P =
    /// a·P + n·P` (the same last slot) and `(a + 1)·P = last + P` (the same first-slot refusal).
    #[test]
    fn side1_on_grid_states_fill_exactly_as_before() {
        let mut x: u64 = 0x2545_F491_4F6C_DD1D;
        let mut rnd = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let mut refusals = 0;
        for i in 0..20_000u64 {
            let interval = 1 + rnd() % 900;
            // Every 50th state near the top of u64, where the first-slot refusal binds.
            let start = if i % 50 == 0 {
                (MAX / interval - rnd() % 3) * interval
            } else {
                interval * (1 + rnd() % 1_000_000)
            };
            let pi = (rnd() % 2_000_001) as i128 - 1_000_000;
            let mut acc = started(start, pi);
            for _ in 0..rnd() % 4 {
                acc.push_slot(pi).unwrap();
            }
            let end_ts = start.saturating_add(rnd() % (interval * 60));
            let endpoint = match rnd() % 3 {
                0 => None,
                _ => Some((rnd() % 2_000_001) as i128 - 1_000_000),
            };
            let mut old = acc.clone();
            let got = acc.fill_slots_until(end_ts, interval, endpoint);
            let want = fill_relative(&mut old, end_ts, interval, endpoint);
            let case = (start, interval, end_ts, endpoint);
            match (got, want) {
                (Ok(()), Ok(())) => assert_eq!(acc, old, "{case:?}"),
                (Err(a), Err(b)) => {
                    assert_eq!(a.to_string(), b.to_string(), "{case:?}");
                    refusals += 1;
                }
                (a, b) => panic!("{case:?}: absolute {a:?}, relative {b:?}"),
            }
        }
        assert!(refusals > 0, "no state reached the first-slot refusal");
    }

    /// The closed form equals the slot loop ACROSS interval changes: 5_000 random sequences of one
    /// to eight fills, each at a random interval in `1..=120`, from random (mostly off-grid)
    /// starts, ending on and off each fill's grid, with and without an endpoint PI.
    #[test]
    fn side1_closed_form_equals_the_grid_loop_across_interval_changes() {
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15 ^ 0xABCD;
        let mut rnd = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for _ in 0..5_000 {
            let start = 1 + rnd() % 1_000_000;
            let mut acc = started(start, (rnd() % 2_000_001) as i128 - 1_000_000);
            let mut reference = acc.clone();
            let mut t = start;
            for _ in 0..1 + rnd() % 8 {
                let interval = 1 + rnd() % 120;
                t += match rnd() % 3 {
                    // Onto the new grid, so the endpoint can land.
                    0 => interval - t % interval,
                    _ => rnd() % 400,
                };
                let endpoint = match rnd() % 3 {
                    0 => None,
                    _ => Some((rnd() % 2_000_001) as i128 - 1_000_000),
                };
                acc.fill_slots_until(t, interval, endpoint).unwrap();
                fill_slots_until_reference(&mut reference, t, interval, endpoint).unwrap();
                assert_eq!(acc, reference, "({start}, {interval}, {t}, {endpoint:?})");
            }
        }
    }
}

#[cfg(test)]
mod index_history_retention_tests {
    use super::*;

    fn checkpoint(timestamp: u64) -> IndexPriceState {
        IndexPriceState { index_price: 10_000, timestamp, ..Default::default() }
    }

    fn timestamps(h: &IndexPriceHistory) -> Vec<u64> {
        h.checkpoints.iter().map(|c| c.timestamp).collect()
    }

    /// T-C6 (SIDE-1, sibling F): checkpoints at a 5 s cadence (960..=1005), then the interval
    /// RAISED to 30 s — `max_checkpoints` drops to `⌈30 / 30⌉ + 2 = 3` — and the push at 1020 re-files
    /// the previous checkpoint (1005). A plain `push` keeps [995, 1000, 1005]: the window [990, 1020)
    /// then has no index in force over [990, 995), and with the mid at 10_010 since 950 the basis
    /// covers 25 of the 30 s it divides by — `25 · 10 / 30 = 8`. `push_retaining` keeps 990 too:
    /// `30 · 10 / 30 = 10`.
    #[test]
    fn push_retaining_keeps_the_checkpoint_the_window_opens_on() {
        let mut window = PriceBasisWindow::default();
        assert!(window.record_observation(950, 10_010));
        let mut cadence_5 = IndexPriceHistory::default();
        for ts in (960..=1_005u64).step_by(5) {
            cadence_5.push(checkpoint(ts), 8);
        }
        assert_eq!(timestamps(&cadence_5), (970..=1_005).step_by(5).collect::<Vec<_>>());

        let mut plain = cadence_5.clone();
        plain.push(checkpoint(1_005), 3);
        assert_eq!(timestamps(&plain), [995, 1_000, 1_005]);
        assert_eq!(window.moving_average_basis(&plain, 1_020).unwrap(), 8);

        let mut kept = cadence_5;
        kept.push_retaining(checkpoint(1_005), 3, 1_020);
        assert_eq!(timestamps(&kept), [990, 995, 1_000, 1_005]);
        assert_eq!(window.moving_average_basis(&kept, 1_020).unwrap(), 10);
        // The new checkpoint, as the engine files it after the basis: 990 is still the window's.
        kept.push_retaining(checkpoint(1_020), 3, 1_020);
        assert_eq!(timestamps(&kept), [990, 995, 1_000, 1_005, 1_020]);
        // The next window (1050: [1020, 1050)) reads only 1020 — back to the interval's count.
        kept.push_retaining(checkpoint(1_020), 3, 1_050);
        assert_eq!(timestamps(&kept), [1_000, 1_005, 1_020]);
        // A zero price is ignored, as by `push`.
        kept.push_retaining(
            IndexPriceState { index_price: 0, timestamp: 1_050, ..Default::default() },
            3,
            1_050,
        );
        assert_eq!(timestamps(&kept), [1_000, 1_005, 1_020]);
    }

    /// `push_retaining` IS `push` at a constant interval: random intervals, random oracle gaps (whole
    /// windows skipped), each window filed the engine's way — the previous checkpoint re-filed before
    /// the basis, the new one after — with `max_checkpoints = ⌈30 / P⌉ + 2`.
    #[test]
    fn push_retaining_is_push_at_a_constant_interval() {
        let mut x: u64 = 0x5EED_1DE5_0F00_0C5A;
        let mut rnd = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for _ in 0..2_000 {
            let p = 1 + rnd() % 120;
            let keep = (PRICE_BASIS_WINDOW_SIZE as u64).div_ceil(p) as usize + 2;
            let (mut plain, mut kept) = (IndexPriceHistory::default(), IndexPriceHistory::default());
            let mut prev: Option<IndexPriceState> = None;
            let mut window = p * (1 + rnd() % 1_000_000);
            for _ in 0..1 + rnd() % 40 {
                window += p * (1 + rnd() % 4);
                let state = IndexPriceState {
                    index_price: 1 + rnd() % 20_000,
                    timestamp: window,
                    ..Default::default()
                };
                if let Some(prev) = prev.clone() {
                    plain.push(prev.clone(), keep);
                    kept.push_retaining(prev, keep, window);
                }
                plain.push(state.clone(), keep);
                kept.push_retaining(state.clone(), keep, window);
                assert_eq!(timestamps(&kept), timestamps(&plain), "P {p} at {window}");
                prev = Some(state);
            }
        }
    }
}

#[cfg(test)]
mod mark_lag_codec_tests {
    use super::*;
    use crate::codec::{decode, encode};

    /// `IndexPriceState::mark_lag` (the emergency stop's mark age) costs a normal push NOTHING: at
    /// `0` the state encodes byte-identically to the 2-element layout before the field existed,
    /// and that layout decodes back to `0`. A halted push's lag appends a third element and round
    /// trips. A history checkpoint never carries it, so the index history is byte-identical
    /// whatever the mark did.
    #[test]
    fn mark_lag_is_serialized_only_when_set_and_never_into_the_history() {
        #[derive(Serialize)]
        struct Legacy {
            index_price: u64,
            timestamp: u64,
        }
        let normal =
            IndexPriceState { index_price: 6_500_000, timestamp: 1_700_000_010, mark_lag: 0 };
        let legacy = encode(&Legacy { index_price: 6_500_000, timestamp: 1_700_000_010 }).unwrap();
        assert_eq!(encode(&normal).unwrap(), legacy, "a normal push's state: the 2-element layout");
        assert_eq!(legacy[0], 0x92);
        let back: IndexPriceState = decode(&legacy).unwrap();
        assert_eq!(
            (back.index_price, back.timestamp, back.mark_lag),
            (6_500_000, 1_700_000_010, 0)
        );
        assert_eq!(back.mark_ts(), 1_700_000_010);

        let halted = IndexPriceState { mark_lag: 45, ..normal.clone() };
        let bytes = encode(&halted).unwrap();
        assert_eq!(bytes[0], 0x93, "a halted push's state appends the lag");
        let back: IndexPriceState = decode(&bytes).unwrap();
        assert_eq!(
            (back.timestamp, back.mark_lag, back.mark_ts()),
            (1_700_000_010, 45, 1_699_999_965)
        );
        // A mark never computed (a halted push on a fresh market): its window is 0.
        let fresh = IndexPriceState { index_price: 1, timestamp: 30, mark_lag: 30 };
        assert_eq!(fresh.mark_ts(), 0);

        let (mut plain, mut lagged) = (IndexPriceHistory::default(), IndexPriceHistory::default());
        plain.push_retaining(normal.clone(), 4, normal.timestamp);
        lagged.push_retaining(halted, 4, normal.timestamp);
        assert_eq!(lagged.checkpoints[0].mark_lag, 0, "a checkpoint is the index alone");
        assert_eq!(encode(&lagged).unwrap(), encode(&plain).unwrap());
    }
}
