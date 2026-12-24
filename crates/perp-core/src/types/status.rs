//! The emergency stop: a market's TRADING STATUS, the exchange-wide one, and the withdrawal pause
//! (`docs/perpdex-emergency-stop-spec.md`).
//!
//! Three levels, each strictly tighter than the one before it, so the status IN FORCE for a market
//! is just the larger code of its own status and the global one ([`TradingStatus::effective`]).
//! The withdrawal pause is independent of both: a separate global bool.

use primitives::Address;
use serde::{Deserialize, Serialize};

/// A trading status — of one market ([`crate::types::Market::status`]) or of the whole exchange
/// ([`GlobalTradingState::global_status`]).
///
/// The `u8` is a wire code: stored on `Market::status` and in the global blob, and carried by
/// `setMarketStatus`, `setGlobalStatus`, `getTradingStatus`, `getMarket` and the status events. The
/// codes are pinned literally by a test. ORDERED on purpose: a larger code is a stricter status,
/// which is what makes the effective status a plain `max`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum TradingStatus {
    /// Everything runs. What every new market and an absent global blob read as.
    Normal = 0,
    /// Only reduce-only orders are accepted (the resting book stays and keeps matching). The
    /// oracle, funding, every sweep and liquidations run as on a normal market.
    ReduceOnly = 1,
    /// The market is frozen: only cancels and margin top-ups. Its MARK is frozen too — an oracle
    /// push records the index only, forfeits the running funding epoch (no funding accrues while
    /// halted) and runs no sweep — so nothing in it fires, is liquidated, closed or ADL'd (a cross
    /// episode from another market skips its legs), and its drain does nothing.
    Halted = 2,
}

/// [`TradingStatus::Normal`]'s wire code.
pub const TRADING_STATUS_NORMAL: u8 = TradingStatus::Normal as u8;
/// [`TradingStatus::ReduceOnly`]'s wire code.
pub const TRADING_STATUS_REDUCE_ONLY: u8 = TradingStatus::ReduceOnly as u8;
/// [`TradingStatus::Halted`]'s wire code.
pub const TRADING_STATUS_HALTED: u8 = TradingStatus::Halted as u8;

impl TradingStatus {
    /// The wire code.
    #[inline]
    pub fn code(self) -> u8 {
        self as u8
    }

    /// The inverse of [`Self::code`]; `None` for any byte above 2. This is the ABI validation of
    /// `setMarketStatus` / `setGlobalStatus`: an out-of-range value is refused, never clamped onto
    /// a neighbour.
    #[inline]
    pub fn from_code(code: u8) -> Option<Self> {
        match code {
            0 => Some(Self::Normal),
            1 => Some(Self::ReduceOnly),
            2 => Some(Self::Halted),
            _ => None,
        }
    }

    /// A STORED byte, read TOTALLY. A byte above 2 cannot be written — the two setters validate
    /// through [`Self::from_code`] and, with `addMarket`'s `0`, are the only writers — and if one
    /// appeared anyway it reads as [`Self::Halted`], the status that lets the least happen.
    #[inline]
    pub fn from_stored(code: u8) -> Self {
        Self::from_code(code).unwrap_or(Self::Halted)
    }

    /// **The status IN FORCE** for a market: the stricter of its own status and the global one.
    /// Total (see [`Self::from_stored`]). A market halted on its own stays halted when the global
    /// status returns to normal, and the other way round.
    #[inline]
    pub fn effective(market_status: u8, global_status: u8) -> Self {
        Self::from_stored(market_status).max(Self::from_stored(global_status))
    }

    /// Whether this is [`Self::Halted`].
    #[inline]
    pub fn is_halted(self) -> bool {
        self == Self::Halted
    }
}

/// The exchange-wide emergency state: ONE small blob under `gsts` (`keys::global_status_key`).
///
/// ABSENT means the default — global status normal, withdrawals open. The storage layer writes the
/// empty value (a delete) whenever the state returns to that default, so a chain that never used
/// the switch carries no key at all. Positional msgpack: fields may only ever be appended.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GlobalTradingState {
    /// The global trading status, a [`TradingStatus`] code, applied to every market on top of
    /// its own ([`TradingStatus::effective`]).
    pub global_status: u8,
    /// `vaultWithdraw` is refused while this is set. Independent of the trading status.
    pub withdrawals_paused: bool,
    /// TEST-ONLY (`PerpFork::TestNext`): the last `testForkNote`, an appended byte-tier field.
    #[cfg(feature = "test-fork")]
    #[serde(default, skip_serializing_if = "is_zero")]
    pub test_note: u8,
}

#[cfg(feature = "test-fork")]
fn is_zero(v: &u8) -> bool {
    *v == 0
}

impl GlobalTradingState {
    /// Whether this is the default state (normal, withdrawals open) — stored as an absent key.
    #[inline]
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

// ── Admin timelock (`docs/perpdex-vault-custody-spec.md` §4, Q11 / Q27) ──────────────────────────

/// How long a timelocked admin action waits between its proposal and the first moment it may run:
/// 72 hours. Shared by the vault change and the insurance-fund withdrawal, so the two never drift.
pub const ADMIN_DELAY_SECS: u64 = 259_200;

/// How long a matured timelocked action STAYS executable: 7 days past its `executable_at`. After
/// that it has expired — refused, to be proposed (and waited for) again; an alarm that rang long
/// ago must not take effect today.
pub const ADMIN_DELAY_EXPIRY_SECS: u64 = 604_800;

/// How long an admin nomination (`transferAdmin`) stays acceptable: 7 days past its block time
/// (v44 V2c, `docs/perpdex-v44-spec.md` Q13), inclusive — `acceptAdmin` refuses it only once
/// `now > nominated_at + TTL` ([`PendingAdmin::expires_at`]).
///
/// DELIBERATELY EQUAL to [`ADMIN_DELAY_EXPIRY_SECS`] — the same "an alarm that rang long ago must
/// not take effect today" window the vault and insurance-fund timelocks use, and long enough for a
/// multisig across a holiday — but a separate name, so the two concepts cannot drift by accident.
pub const ADMIN_NOMINATION_TTL_SECS: u64 = 604_800;

/// The first second a timelocked action proposed at `now` may run: `now + ADMIN_DELAY_SECS`,
/// saturating (T2: a clock near `u64::MAX` gives an action that never matures, never a wrap that
/// matures at once).
#[inline]
pub fn admin_delay_executable_at(now: u64) -> u64 {
    now.saturating_add(ADMIN_DELAY_SECS)
}

/// The last second a timelocked action that matures at `executable_at` may run (inclusive):
/// `executable_at + ADMIN_DELAY_EXPIRY_SECS`, saturating. Not stored — derived where it is needed.
#[inline]
pub fn admin_delay_expires_at(executable_at: u64) -> u64 {
    executable_at.saturating_add(ADMIN_DELAY_EXPIRY_SECS)
}

/// A proposed custody-vault change, waiting out [`ADMIN_DELAY_SECS`]: ONE small blob under `pvlt`
/// (`keys::pending_vault_key`); absent = none pending.
///
/// Executable by the CURRENT vault (its `migrate()`) from `executable_at` through
/// [`Self::expires_at`] inclusive. A change that expired untouched is NOT cleared on its own: it
/// stays stored (and reported by `getPendingVaultChange`) until the next proposal replaces it or a
/// cancel clears it. Positional msgpack fixarray(2): fields may only ever be appended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingVaultChange {
    /// The vault the exchange switches to. Never zero, `0x…1003` or the vault current at the
    /// proposal; held contract code (not an EIP-7702 designator) when proposed.
    #[serde(with = "crate::as_bin::address_bin")]
    pub new_vault: Address,
    /// The proposal's block time + [`ADMIN_DELAY_SECS`] ([`admin_delay_executable_at`]).
    pub executable_at: u64,
}

impl PendingVaultChange {
    /// The last second this change may be executed ([`admin_delay_expires_at`]).
    #[inline]
    pub fn expires_at(&self) -> u64 {
        admin_delay_expires_at(self.executable_at)
    }
}

/// An admin nomination (`transferAdmin`, v44 V2c, spec Q14): ONE small blob under `padm`
/// (`keys::pending_admin_key`); absent = no nomination. Nominating zero deletes it (a cancel), so
/// `pending` is never zero when stored.
///
/// Acceptable by `pending` through [`Self::expires_at`] inclusive. Like [`PendingVaultChange`],
/// one that expired untouched is NOT cleared on its own: it stays stored (and reported by
/// `getPendingAdmin` / `getPendingAdminTransfer`) until a new nomination replaces it or
/// `transferAdmin(0)` clears it. Every non-zero nomination — the same address again included —
/// writes a fresh `nominated_at`, so it restarts the clock. Positional msgpack fixarray(2)
/// `[bin8(20) pending, uint nominated_at]`, like `pvlt`: fields may only ever be appended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingAdmin {
    /// The nominee. Never zero (a zero nomination is a delete).
    #[serde(with = "crate::as_bin::address_bin")]
    pub pending: Address,
    /// The block time of the `transferAdmin` that nominated it.
    pub nominated_at: u64,
}

impl PendingAdmin {
    /// The last second the nomination may be accepted (inclusive):
    /// `nominated_at + ADMIN_NOMINATION_TTL_SECS`, saturating (a clock near `u64::MAX` gives a
    /// nomination that never expires, never a wrap that expires at once). Not stored — derived.
    #[inline]
    pub fn expires_at(&self) -> u64 {
        self.nominated_at.saturating_add(ADMIN_NOMINATION_TTL_SECS)
    }

    /// Whether the nomination has expired at block time `now`: `now > expires_at` (the boundary
    /// second itself still accepts, the vault's convention).
    #[inline]
    pub fn is_expired(&self, now: u64) -> bool {
        now > self.expires_at()
    }
}

/// A proposed insurance-fund withdrawal, waiting out [`ADMIN_DELAY_SECS`] (owner decision O16): ONE
/// small blob under `pifw` (`keys::pending_if_withdrawal_key`); absent = none pending.
///
/// Executable by the ADMIN AT EXECUTION (who receives the amount) from `executable_at` through
/// [`Self::expires_at`] inclusive. Like [`PendingVaultChange`], one that expired untouched stays
/// stored (and reported by `getPendingInsuranceFundWithdrawal`) until the next proposal replaces it
/// or a cancel clears it. Positional msgpack fixarray(2): fields may only ever be appended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingIfWithdrawal {
    /// The amount to move from the fund to the admin's perp wallet. Never 0 and at most
    /// `i64::MAX` (checked at the proposal); re-checked against the fund at execution.
    pub amount: u64,
    /// The proposal's block time + [`ADMIN_DELAY_SECS`] ([`admin_delay_executable_at`]).
    pub executable_at: u64,
}

impl PendingIfWithdrawal {
    /// The last second this withdrawal may be executed ([`admin_delay_expires_at`]).
    #[inline]
    pub fn expires_at(&self) -> u64 {
        admin_delay_expires_at(self.executable_at)
    }
}

// ── Global withdrawal limit (`docs/perpdex-freeze-round-spec.md` D2, Q11–Q19, §10 H1) ─────────

/// The width of one withdrawal-window bucket: one hour (spec Q11).
pub const WITHDRAWAL_BUCKET_SECS: u64 = 3_600;

/// How many hourly buckets the window holds: the current hour and the 25 before it (spec Q11). The
/// oldest, hour `c − 25` at block time `T` in hour `c`, is the window's BASE hour
/// ([`withdrawal_base_hour`]): it counts only what happened after its LOW (its bucket's
/// [`WithdrawalBucket::peak`]); the 25 newer hours count in full. So a withdrawal of hour `h`
/// counts in full through the last second of hour `h + 24` — at least 24 hours, less than 25 —
/// and a deposit of hour `h` through hour `h + 25` whenever it came after hour `h`'s low.
///
/// Why the base hour is measured from its low (spec §6.4): measured from one INSTANT — its
/// opening — the window could be kept full by an account that deposits capital `C ≈ limit` at
/// `hh:59:59` and withdraws it at `(hh+1):00:00` every hour: each withdrawal outlives the deposit
/// before it by an hour, so the window would hold `C` all but one second an hour, and nobody else
/// could withdraw. Against the hour's low the capital must stay in the exchange for the whole base
/// hour to count. Why 26, not 25: the base hour ends at `(c − 24)·3600 ≤ T − 86_400`, so the low
/// is MORE than 24 hours before `T`; with 25 buckets it could be only 23 hours and 1 second back,
/// and twice the limit could leave within 23 hours and 1 second with no deposit at all.
///
/// Deposits and withdrawals share the window (spec §10 H1 as decided — net outflow): a deposit and
/// a withdrawal of the same hour share a bucket and leave the window together, so a
/// deposit → withdraw loop cancels for the whole time either counts. (Counting deposits for only
/// 23–24 hours — the §10 H1 sketch — would let the loop's withdrawals outlive its deposits by an
/// hour: `n` loops of `C` in hour `h` would show `n·C` of outflow all through hour `h + 24`.)
pub const WITHDRAWAL_WINDOW_BUCKETS: u64 = 26;

/// The limit that means "no limit": `type(uint128).max` (spec Q12). Never a special case: a
/// saturating `used + x` is at most `u128::MAX`, so it can never exceed it.
pub const WITHDRAWAL_UNLIMITED: u128 = u128::MAX;

/// The window hour of block time `now` (`⌊now / 3600⌋`).
#[inline]
pub fn withdrawal_hour(now: u64) -> u64 {
    now / WITHDRAWAL_BUCKET_SECS
}

/// The OLDEST hour still in the window at block time `now`: `hour(now) − 25`, saturating at the
/// chain's start (spec §6.4).
#[inline]
fn withdrawal_window_start(now: u64) -> u64 {
    withdrawal_hour(now).saturating_sub(WITHDRAWAL_WINDOW_BUCKETS - 1)
}

/// The window's BASE hour at block time `now`: `hour(now) − 25`, measured from its low (see
/// [`WITHDRAWAL_WINDOW_BUCKETS`]). `None` in the chain's first 25 hours: the window then reaches
/// back to hour 0, all of it counted in full (the custody before the chain's first record is the
/// reference).
#[inline]
pub fn withdrawal_base_hour(now: u64) -> Option<u64> {
    withdrawal_hour(now).checked_sub(WITHDRAWAL_WINDOW_BUCKETS - 1)
}

/// What crossed the custody boundary in one window hour, as recorded. Positional msgpack
/// fixarray(4) `[uint hour, compact u128 withdrawn, compact u128 deposited, compact u128 peak]`;
/// never both amounts 0 (a bucket exists only once a withdrawal or a deposit, neither ever 0,
/// landed in it), and always `withdrawn − deposited ≤ peak ≤ withdrawn`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WithdrawalBucket {
    /// The window hour ([`withdrawal_hour`]).
    pub hour: u64,
    /// The withdrawals recorded in that hour, summed (saturating — unreachable: each is at most
    /// `i64::MAX`).
    #[serde(serialize_with = "crate::as_bin::compact_u128")]
    pub withdrawn: u128,
    /// The deposits recorded in that hour, summed (saturating — unreachable, as above).
    #[serde(serialize_with = "crate::as_bin::compact_u128")]
    pub deposited: u128,
    /// The hour's PEAK net outflow: the highest its running `withdrawn − deposited` reached, record
    /// by record in order, floored at 0 (the hour opens at 0) — how far the recorded custody fell
    /// below the hour's opening at its LOW. Read only while the bucket is the window's base hour.
    #[serde(serialize_with = "crate::as_bin::compact_u128")]
    pub peak: u128,
}

/// **The global rolling withdrawal limit on the NET OUTFLOW** (freeze-round spec D2, §10 H1 as
/// decided by the owner on 2026-12-09: 「改成净流出吧」): ONE small blob under `wdlm`
/// (`keys::withdrawal_limit_key`) holding the limit and its window of hourly buckets, each with
/// what was withdrawn and deposited in that hour and the hour's peak net outflow.
///
/// ABSENT means the default — no limit ([`WITHDRAWAL_UNLIMITED`]) and nothing recorded; the storage
/// layer writes the empty value (a delete) whenever the window returns to that state, the `gsts`
/// way. Both kinds are recorded WHETHER OR NOT a limit is set (spec Q12), so a limit set or
/// lowered today judges the last day's real net outflow at once.
///
/// # The rule
///
/// At block time `T` in hour `c`, over the hours `[c − 25, c]` (base hour `b = c − 25`):
/// * `W` = the recorded withdrawals, `D` = the recorded deposits, `P` = hour `b`'s peak;
/// * [`Self::used`] `= max(0, W − D − P)`; a withdrawal of `x` is admitted iff `used + x ≤ limit`
///   ([`Self::admits`]).
///
/// With `R(t)` the recorded custody (recorded deposits minus recorded withdrawals up to `t`),
/// `W − D = R(start of b) − R(T)` and `P = R(start of b) − min R over b`, so `W − D − P` is how far
/// `R` now sits below its LOW during hour `b` (its opening included). The clamp at 0 keeps three
/// things exact: `limit = 0` admits nothing however much was deposited (Q12); no single withdrawal
/// exceeds the limit; and `remaining = limit − used` never exceeds the limit. It never loosens the
/// bound below.
///
/// # The guarantee (spec §6.4)
///
/// Right after any withdrawal the limit admits at `T`, the custody (the tokens the vaults hold) is
/// at least its LOWEST point during hour `b` — more than 24 and at most 26 hours earlier — minus
/// the limit. Block time never decreasing, the buckets `[b, c]` hold exactly the records since
/// hour `b` began, so admitting `x` means `min_b R − R(T) ≤ limit` after it; outside the vault-change
/// exemption every flow is recorded and the custody moves with `R`. In consequence, the
/// withdrawals admitted within any 86_400 seconds total at most the limit plus the deposits
/// recorded since the start of the base hour of the last of them (25 to 26 hours before it) —
/// with no deposit, at most the limit in any 24 hours.
///
/// The vault-change exemption (spec Q18; `vaultDeposit` / `vaultWithdraw` decide it): while it is
/// in force the limit refuses nothing and the window only ever TIGHTENS — deposits are not
/// recorded, and a withdrawal records only the part the window's surplus covers
/// ([`Self::record_exempt_withdrawal`]). So nothing done during it moves `used`, and nothing done
/// during it loosens the limit afterwards: with `E(t)` the exemption's net outflow up to `t`
/// (exempt withdrawals minus exempt deposits), the custody plus `E` obeys the guarantee above —
/// only what actually left during the exemption is outside it.
///
/// What it is NOT: "the net outflow of EVERY 24 hours is at most the limit". No net reading can
/// give that — a deposit made just before a span starts can leave inside it (the owner's accepted
/// cost: an engine-bug exploiter can take the limit plus the other users' deposits of the
/// window); and measured from the base hour's low, an outflow that came back within that hour
/// (withdraw, then re-deposit) counts as inflow once more. Nor does `used` stay within the limit:
/// once deposits leave the window before the withdrawals they offset, it can exceed it (then
/// `remaining` is 0), and every withdrawal waits until those leave too or new deposits come in.
///
/// Positional msgpack fixarray(2) `[compact u128 limit, [[hour, compact u128 withdrawn, compact
/// u128 deposited, compact u128 peak], …]]`: the buckets ascending by `hour`, at most
/// [`WITHDRAWAL_WINDOW_BUCKETS`] of them, one per hour. Fields may only ever be appended. Every
/// operation here is pure integer arithmetic on the block time it is given — no wall clock, no map
/// order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WithdrawalWindow {
    /// The limit on the window's net outflow; [`WITHDRAWAL_UNLIMITED`] = none, `0` = no withdrawal
    /// at all (spec Q12). Any value is accepted by `setWithdrawalLimit`.
    #[serde(serialize_with = "crate::as_bin::compact_u128")]
    pub limit: u128,
    /// The recorded hours, ascending; see the type docs.
    pub buckets: Vec<WithdrawalBucket>,
}

impl Default for WithdrawalWindow {
    /// No limit, nothing recorded — what an absent key reads as.
    fn default() -> Self {
        Self { limit: WITHDRAWAL_UNLIMITED, buckets: Vec::new() }
    }
}

impl WithdrawalWindow {
    /// Whether this is the default state (no limit, no bucket) — stored as an absent key.
    #[inline]
    pub fn is_default(&self) -> bool {
        // Destructured, so an appended field must be considered here: a default is stored as an
        // absent key, which would drop it.
        let Self { limit, buckets } = self;
        *limit == WITHDRAWAL_UNLIMITED && buckets.is_empty()
    }

    /// Drops every bucket older than the window at `now` (`hour < hour(now) − 25`). A bucket NEWER
    /// than `now`'s hour — only an `eth_call` at an older block time sees one — is kept.
    pub fn prune(&mut self, now: u64) {
        let start = withdrawal_window_start(now);
        self.buckets.retain(|b| b.hour >= start);
    }

    /// `W`: the withdrawals recorded in the window at `now` — the buckets of the last 26 hours,
    /// plus any newer than `now`'s hour (counted, never an error: stricter — spec §6.4 "时间倒退").
    /// Saturating, so total; it reads, never prunes.
    pub fn withdrawn(&self, now: u64) -> u128 {
        let start = withdrawal_window_start(now);
        self.buckets
            .iter()
            .filter(|b| b.hour >= start)
            .fold(0u128, |sum, b| sum.saturating_add(b.withdrawn))
    }

    /// `D`: the deposits recorded in the window at `now` — the buckets of the last 26 hours, but
    /// NOT one newer than `now`'s hour (a deposit counted early would loosen the check; stricter
    /// both ways). Saturating, so total; it reads, never prunes.
    pub fn deposited(&self, now: u64) -> u128 {
        let (start, hour) = (withdrawal_window_start(now), withdrawal_hour(now));
        self.buckets
            .iter()
            .filter(|b| b.hour >= start && b.hour <= hour)
            .fold(0u128, |sum, b| sum.saturating_add(b.deposited))
    }

    /// `P`: the base hour's peak at `now` ([`withdrawal_base_hour`]) — 0 with no bucket in that
    /// hour, and in the chain's first 25 hours.
    pub fn base_peak(&self, now: u64) -> u128 {
        withdrawal_base_hour(now)
            .and_then(|base| self.buckets.iter().find(|b| b.hour == base))
            .map_or(0, |b| b.peak)
    }

    /// **The net outflow the limit counts at `now`**: `max(0, W − D − P)` (see the type docs).
    #[inline]
    pub fn used(&self, now: u64) -> u128 {
        self.withdrawn(now).saturating_sub(self.deposited(now).saturating_add(self.base_peak(now)))
    }

    /// The window's SURPLUS at `now`: `max(0, D + P − W)` — the recorded inflow beyond the
    /// outflow, which keeps offsetting withdrawals while it counts. At most one of `used` and
    /// `surplus` is non-zero.
    #[inline]
    pub fn surplus(&self, now: u64) -> u128 {
        self.deposited(now).saturating_add(self.base_peak(now)).saturating_sub(self.withdrawn(now))
    }

    /// Whether the limit admits withdrawing `amount` at `now`: `used + amount ≤ limit`, with a
    /// SATURATING sum — saturated, it exceeds any finite limit and equals the unlimited one, so the
    /// unlimited window admits everything with no special case (spec §6.4 "溢出").
    #[inline]
    pub fn admits(&self, now: u64, amount: u128) -> bool {
        self.used(now).saturating_add(amount) <= self.limit
    }

    /// The headroom left at `now`: `limit − used`, at least 0 and at most the limit;
    /// [`WITHDRAWAL_UNLIMITED`] while there is no limit. Exactly the largest amount
    /// [`Self::admits`].
    #[inline]
    pub fn remaining(&self, now: u64) -> u128 {
        if self.limit == WITHDRAWAL_UNLIMITED {
            return WITHDRAWAL_UNLIMITED;
        }
        self.limit.saturating_sub(self.used(now))
    }

    /// Records a withdrawal of `amount` (never 0) at `now`, pruning first, and raises its hour's
    /// peak to the running net outflow it reaches. Saturating, so total.
    pub fn record_withdrawal(&mut self, now: u64, amount: u128) {
        debug_assert!(amount > 0, "a withdrawal of 0 is refused before it is recorded");
        let b = self.bucket_at(now);
        b.withdrawn = b.withdrawn.saturating_add(amount);
        b.peak = b.peak.max(b.withdrawn.saturating_sub(b.deposited));
    }

    /// Records a deposit of `amount` (never 0) at `now`, pruning first. A deposit only lowers the
    /// running net outflow, so the peak stays. Saturating, so total.
    pub fn record_deposit(&mut self, now: u64, amount: u128) {
        debug_assert!(amount > 0, "a deposit of 0 is refused before it is recorded");
        let b = self.bucket_at(now);
        b.deposited = b.deposited.saturating_add(amount);
    }

    /// Records a withdrawal of `amount` that the vault-change EXEMPTION lets through (spec Q18):
    /// only the part the window's [`Self::surplus`] covers, `min(amount, surplus)`, so `used` stays
    /// where it was (0) — the exemption adds nothing to it — while an inflow already credited is
    /// used up by the money that really left and cannot be spent again once the exemption ends.
    /// Returns whether anything was recorded (`false`: the window is unchanged, nothing to write).
    pub fn record_exempt_withdrawal(&mut self, now: u64, amount: u128) -> bool {
        let covered = amount.min(self.surplus(now));
        if covered == 0 {
            return false;
        }
        self.record_withdrawal(now, covered);
        true
    }

    /// Prunes to `now`, then returns the bucket of `now`'s OWN hour, inserted in hour order when
    /// absent — so the buckets stay ascending, and nothing is ever dated later than it happened
    /// (a deposit dated later would count longer: looser). With block time never decreasing on a
    /// write path that is always the last bucket or a new one pushed after it.
    fn bucket_at(&mut self, now: u64) -> &mut WithdrawalBucket {
        self.prune(now);
        let hour = withdrawal_hour(now);
        let i = match self.buckets.binary_search_by_key(&hour, |b| b.hour) {
            Ok(i) => i,
            Err(i) => {
                self.buckets
                    .insert(i, WithdrawalBucket { hour, withdrawn: 0, deposited: 0, peak: 0 });
                i
            }
        };
        &mut self.buckets[i]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The wire codes are ABI: pinned literally, and every other byte is refused.
    #[test]
    fn trading_status_codes_are_pinned_and_validated() {
        assert_eq!(TRADING_STATUS_NORMAL, 0);
        assert_eq!(TRADING_STATUS_REDUCE_ONLY, 1);
        assert_eq!(TRADING_STATUS_HALTED, 2);
        for s in [TradingStatus::Normal, TradingStatus::ReduceOnly, TradingStatus::Halted] {
            assert_eq!(TradingStatus::from_code(s.code()), Some(s));
        }
        for code in 3..=u8::MAX {
            assert_eq!(TradingStatus::from_code(code), None, "{code}");
            assert_eq!(TradingStatus::from_stored(code), TradingStatus::Halted, "{code}");
        }
    }

    /// The effective status is the stricter of the two, whichever side holds it.
    #[test]
    fn the_effective_status_is_the_stricter_of_market_and_global() {
        for m in 0..=2u8 {
            for g in 0..=2u8 {
                assert_eq!(TradingStatus::effective(m, g).code(), m.max(g), "({m}, {g})");
            }
        }
        // A corrupt stored byte on either side reads as halted.
        assert!(TradingStatus::effective(7, 0).is_halted());
        assert!(TradingStatus::effective(0, 7).is_halted());
    }

    /// The default state is all-zero, and the positional blob round-trips.
    #[test]
    fn global_trading_state_round_trips_and_defaults_to_open() {
        let d = GlobalTradingState::default();
        assert!(d.is_default());
        assert_eq!((d.global_status, d.withdrawals_paused), (TRADING_STATUS_NORMAL, false));
        for s in [
            GlobalTradingState { global_status: 2, ..Default::default() },
            GlobalTradingState { withdrawals_paused: true, ..Default::default() },
            #[allow(clippy::needless_update)] // a field more under `test-fork`
            GlobalTradingState { global_status: 1, withdrawals_paused: true, ..Default::default() },
        ] {
            assert!(!s.is_default());
            let bytes = crate::codec::encode(&s).unwrap();
            assert_eq!(crate::codec::decode::<GlobalTradingState>(&bytes).unwrap(), s);
        }
    }

    /// The timelock constants are the spec's (72 h, 7 d), and both derived times saturate.
    #[test]
    fn the_admin_delay_is_72_hours_and_expires_7_days_later() {
        assert_eq!(ADMIN_DELAY_SECS, 72 * 3_600);
        assert_eq!(ADMIN_DELAY_EXPIRY_SECS, 7 * 24 * 3_600);
        assert_eq!(admin_delay_executable_at(1_000), 1_000 + 259_200);
        assert_eq!(admin_delay_expires_at(5_000), 5_000 + 604_800);
        assert_eq!(admin_delay_executable_at(u64::MAX - 1), u64::MAX);
        assert_eq!(admin_delay_expires_at(u64::MAX - 1), u64::MAX);
        let p = PendingVaultChange { new_vault: Address::ZERO, executable_at: 7 };
        assert_eq!(p.expires_at(), 7 + ADMIN_DELAY_EXPIRY_SECS);
        let p = PendingIfWithdrawal { amount: 1, executable_at: 7 };
        assert_eq!(p.expires_at(), 7 + ADMIN_DELAY_EXPIRY_SECS);
        let p = PendingIfWithdrawal { amount: 1, executable_at: u64::MAX - 1 };
        assert_eq!(p.expires_at(), u64::MAX);
    }

    /// The pending insurance-fund withdrawal is a positional fixarray(2) — `[uint, uint]` — and
    /// round-trips.
    #[test]
    fn a_pending_if_withdrawal_encodes_positionally_and_round_trips() {
        for (amount, executable_at) in [
            (1u64, 0u64),
            (127, 128),
            (1_000_000, 259_200),
            (u64::MAX >> 1, 1_700_259_200),
            (u64::MAX, u64::MAX),
        ] {
            let p = PendingIfWithdrawal { amount, executable_at };
            let bytes = crate::codec::encode(&p).unwrap();
            assert_eq!(bytes[0], 0x92, "fixarray(2)");
            let mut want = vec![0x92];
            want.extend(crate::codec::encode(&amount).unwrap());
            want.extend(crate::codec::encode(&executable_at).unwrap());
            assert_eq!(bytes, want);
            assert_eq!(crate::codec::decode::<PendingIfWithdrawal>(&bytes).unwrap(), p);
        }
    }

    // ── The withdrawal window (net outflow) ───────────────────────────────────────────────────

    const H: u64 = WITHDRAWAL_BUCKET_SECS;

    fn window(limit: u128) -> WithdrawalWindow {
        WithdrawalWindow { limit, buckets: Vec::new() }
    }

    fn bucket(hour: u64, withdrawn: u128, deposited: u128, peak: u128) -> WithdrawalBucket {
        WithdrawalBucket { hour, withdrawn, deposited, peak }
    }

    /// The spec's constants (Q11, Q12), the base hour, and the default: no limit, nothing
    /// recorded.
    #[test]
    fn the_withdrawal_window_constants_and_default() {
        assert_eq!((WITHDRAWAL_BUCKET_SECS, WITHDRAWAL_WINDOW_BUCKETS), (3_600, 26));
        assert_eq!(WITHDRAWAL_UNLIMITED, u128::MAX);
        let d = WithdrawalWindow::default();
        assert!(d.is_default());
        assert_eq!((d.limit, d.used(0), d.remaining(0)), (u128::MAX, 0, u128::MAX));
        assert!(d.admits(0, u128::MAX), "unlimited admits even a saturating sum");
        // Not the default: a limit, or a bucket of either kind under no limit.
        assert!(!window(0).is_default());
        let mut w = WithdrawalWindow::default();
        w.record_withdrawal(0, 1);
        assert!(!w.is_default());
        let mut w = WithdrawalWindow::default();
        w.record_deposit(0, 1);
        assert!(!w.is_default());
        assert_eq!(w.buckets, vec![bucket(0, 0, 1, 0)]);
        assert_eq!(withdrawal_hour(H - 1), 0);
        assert_eq!(withdrawal_hour(H), 1);
        // The base hour: 25 hours back, none in the chain's first 25 hours.
        assert_eq!(withdrawal_base_hour(25 * H - 1), None);
        assert_eq!(withdrawal_base_hour(25 * H), Some(0));
        assert_eq!(withdrawal_base_hour(100 * H + 7), Some(75));
    }

    /// The encoding (spec §4): fixarray(2) `[compact limit, [[hour, compact withdrawn, compact
    /// deposited, compact peak], …]]`, each bucket a fixarray(4) — a `u64`-range value a plain
    /// uint, past it the 16-byte bin — and it round-trips.
    #[test]
    fn a_withdrawal_window_encodes_positionally_and_round_trips() {
        use crate::codec::{decode, encode, encode_compact_u128};
        let w = WithdrawalWindow {
            limit: 1_000_000,
            buckets: vec![
                bucket(472_222, 5, 0, 5),
                bucket(472_223, u128::from(u64::MAX) + 1, 7, u128::from(u64::MAX) + 1),
                bucket(472_224, 0, u128::MAX, 0),
            ],
        };
        let bytes = encode(&w).unwrap();
        let mut want = vec![0x92];
        want.extend(encode_compact_u128(1_000_000).unwrap());
        want.push(0x93);
        for b in &w.buckets {
            want.push(0x94);
            want.extend(encode(&b.hour).unwrap());
            want.extend(encode_compact_u128(b.withdrawn).unwrap());
            want.extend(encode_compact_u128(b.deposited).unwrap());
            want.extend(encode_compact_u128(b.peak).unwrap());
        }
        assert_eq!(bytes, want);
        assert_eq!(decode::<WithdrawalWindow>(&bytes).unwrap(), w);
        // The unlimited limit is the 16-byte bin; an empty window an empty array.
        let d = WithdrawalWindow::default();
        let bytes = encode(&d).unwrap();
        assert_eq!(bytes.len(), 1 + 18 + 1);
        assert_eq!(*bytes.last().unwrap(), 0x90, "fixarray(0)");
        assert_eq!(decode::<WithdrawalWindow>(&bytes).unwrap(), d);
        // A two- or three-field bucket (the earlier layouts) is not this type.
        for old in [&[0x92, 0x01, 0x05][..], &[0x93, 0x01, 0x05, 0x02][..]] {
            let mut blob = vec![0x92];
            blob.extend(encode_compact_u128(1).unwrap());
            blob.push(0x91);
            blob.extend(old);
            assert!(decode::<WithdrawalWindow>(&blob).is_err());
        }
    }

    /// The edges to the second. A withdrawal of hour `h` counts in full through the last second of
    /// hour `h + 24` (at least 24 h, less than 25 h); at the first second of hour `h + 25` its hour
    /// is the base hour and, with nothing after its low, counts 0; its bucket is pruned at hour
    /// `h + 26`. A deposit that came after its hour's low still counts in the base hour — through
    /// the last second of hour `h + 25`.
    #[test]
    fn the_window_edges_to_the_second() {
        let t = 1_700_000_000u64;
        let h = withdrawal_hour(t);
        let mut w = window(100);
        w.record_withdrawal(t, 60);
        assert_eq!(w.buckets, vec![bucket(h, 60, 0, 60)]);
        assert_eq!(w.used(t), 60);
        assert_eq!(w.used(t + 86_400 - 1), 60, "at least 24 h");
        assert_eq!(w.used((h + 25) * H - 1), 60);
        assert!(!w.admits((h + 25) * H - 1, 41) && w.admits((h + 25) * H - 1, 40));
        assert_eq!(w.used((h + 25) * H), 0, "the base hour: nothing after its low");
        assert!(w.admits((h + 25) * H, 100));
        // Pruning drops the bucket at hour h + 26, never earlier.
        let mut kept = w.clone();
        kept.prune((h + 26) * H - 1);
        assert_eq!(kept.buckets.len(), 1);
        let mut gone = w.clone();
        gone.prune((h + 26) * H);
        assert!(gone.buckets.is_empty());
        // A deposit of hour h offsets a withdrawal three hours later through hour h + 25; at hour
        // h + 26 it is gone while the withdrawal still counts in full (until hour h + 28).
        let mut d = window(100);
        d.record_deposit(t, 30);
        d.record_withdrawal(t + 3 * H, 61);
        for now in [(h + 24) * H, (h + 25) * H, (h + 26) * H - 1] {
            assert_eq!(d.used(now), 31, "at {now}");
        }
        assert_eq!(d.used((h + 26) * H), 61);
        assert_eq!(d.used((h + 28) * H - 1), 61);
        assert_eq!(d.used((h + 28) * H), 0);
        // A record prunes first: the next bucket starts a fresh window.
        d.record_deposit((h + 29) * H, 7);
        assert_eq!(d.buckets, vec![bucket(h + 29, 0, 7, 0)]);
    }

    /// The base hour counts from its LOW, so ORDER within it matters: a withdrawal there is
    /// forgiven, a deposit after it credited (withdraw → deposit gives credit); a deposit before
    /// a withdrawal only offsets it (deposit → withdraw gives none beyond the net surplus). The
    /// first is the accepted looseness of measuring from the low: an outflow that came back within
    /// the base hour counts once more as inflow — `limit` out and back in hour `h`, then twice
    /// the limit out in hour `h + 25`, still exactly the limit below hour `h`'s low.
    #[test]
    fn the_base_hour_counts_from_its_low() {
        let t = 1_700_000_000u64;
        let h = withdrawal_hour(t);
        let base = (h + 25) * H;
        let mut wd = window(100);
        wd.record_withdrawal(t, 100);
        wd.record_deposit(t + 1, 100);
        assert_eq!(wd.buckets, vec![bucket(h, 100, 100, 100)]);
        assert_eq!((wd.used(base - 1), wd.surplus(base - 1)), (0, 0));
        assert_eq!((wd.used(base), wd.surplus(base)), (0, 100), "the re-deposit is credited");
        let mut out = 0u128;
        while wd.admits(base, 50) {
            wd.record_withdrawal(base, 50);
            out += 50;
        }
        assert_eq!(out, 200, "twice the limit — the limit below the low of hour h");
        let mut dw = window(100);
        dw.record_deposit(t, 100);
        dw.record_withdrawal(t + 1, 70);
        assert_eq!(dw.buckets, vec![bucket(h, 70, 100, 0)]);
        assert_eq!((dw.used(base), dw.surplus(base)), (0, 30), "only the net surplus");
    }

    /// **An hour-edge straddle cannot keep the window full** (the reason for the base hour's low):
    /// an account with capital `C = limit` deposits it at `hh:59:59` and withdraws it at
    /// `(hh+1):00:00`, every hour for two weeks. Measured from the base hour's opening, the window
    /// would hold `C` at every moment but the last second of each hour and nobody else could
    /// withdraw; measured from its low it holds nothing — every withdrawal has its deposit one
    /// second before it, and the base hour forgives the one whose deposit already left. The same
    /// for a market maker moving `≥ limit` in at `hh:59` and out at `hh+1:00` once: nothing is
    /// held against anybody the next day.
    #[test]
    fn an_hour_edge_straddle_cannot_keep_the_window_full() {
        let limit = 100u128;
        let mut w = window(limit);
        let t0 = 472_222 * H;
        w.record_deposit(t0 - 1, limit);
        let per_hour = (1..H - 1).step_by(97).count() as u64;
        let (mut sampled, mut opening_full) = (0u64, 0u64);
        for k in 0..24 * 14 {
            let hh = t0 + k * H;
            assert!(w.admits(hh, limit), "hour {k}: the straddle's own withdrawal");
            w.record_withdrawal(hh, limit);
            for s in (1..H - 1).step_by(97) {
                assert_eq!(w.used(hh + s), 0, "hour {k} + {s}s");
                assert!(w.admits(hh + s, limit), "hour {k} + {s}s: an honest withdrawal refused");
                sampled += 1;
                // The base hour measured from its opening instead (no peak): full.
                let opening = w.withdrawn(hh + s).saturating_sub(w.deposited(hh + s));
                if k >= 25 && opening >= limit {
                    opening_full += 1;
                }
            }
            w.record_deposit(hh + H - 1, limit);
            assert!(w.buckets.len() <= 26);
        }
        assert!(sampled > 10_000);
        assert_eq!(opening_full, (24 * 14 - 25) * per_hour, "every sample after 25 hours");
        // The market maker: 1_000 in at hh:59, out at hh+1:00, once.
        let mut m = window(limit);
        m.record_deposit(t0 + H - 60, 1_000);
        m.record_withdrawal(t0 + H, 1_000);
        for now in (t0 + H..t0 + 30 * H).step_by(601) {
            assert_eq!(m.used(now), 0, "at {now}");
        }
    }

    /// Twice the limit needs MORE than 24 hours with no deposit (the reason for 26 buckets, not
    /// 25): the limit taken at the last second of hour `h` holds the window full through the last
    /// second of hour `h + 24` — exactly 24 hours later — and frees it one second after.
    #[test]
    fn twice_the_limit_needs_more_than_24_hours() {
        let h = 472_222u64;
        let mut w = window(100);
        let first = (h + 1) * H - 1;
        w.record_withdrawal(first, 100);
        assert!(!w.admits(first + 86_400, 1), "24 hours later");
        assert!(w.admits(first + 86_400 + 1, 100), "24 hours and 1 second later");
    }

    /// **Same-hour amounts cancel for the WHOLE time either counts** — the reason deposits and
    /// withdrawals share the window: a deposit → withdraw loop (or withdraw → deposit) leaves
    /// `used` where it was at every second until the base hour forgives it. Had deposits counted
    /// only 23–24 h, the loop's withdrawals would stand alone through hour `h + 24` (the sketch's
    /// flaw).
    #[test]
    fn a_same_hour_deposit_withdraw_loop_never_consumes_the_limit() {
        let t = 1_700_000_123u64;
        let h = withdrawal_hour(t);
        let mut w = window(100);
        w.record_withdrawal(t - 10, 30);
        for _ in 0..1_000 {
            w.record_deposit(t, 50);
            assert!(w.admits(t, 50));
            w.record_withdrawal(t, 50);
        }
        assert_eq!(w.buckets, vec![bucket(h, 50_030, 50_000, 30)]);
        for now in [t, (h + 1) * H, (h + 24) * H, (h + 25) * H - 1] {
            assert_eq!(w.used(now), 30, "at {now}");
            assert_eq!(w.remaining(now), 70);
        }
        assert_eq!(w.used((h + 25) * H), 0);
        // The other order: a withdrawal paid back by a deposit frees its room at once.
        let mut w = window(100);
        w.record_withdrawal(t, 100);
        assert!(!w.admits(t, 1));
        w.record_deposit(t, 40);
        assert_eq!((w.used(t), w.remaining(t)), (60, 40));
        assert!(w.admits(t, 40) && !w.admits(t, 41));
    }

    /// Exactly the limit is admitted; one more unit is not. The clamp at 0: deposits beyond the
    /// withdrawals never lift the headroom past the limit — `0` still admits nothing however much
    /// came in (Q12), and no single withdrawal passes the limit — yet the surplus is not lost: it
    /// keeps offsetting later withdrawals while it counts.
    #[test]
    fn the_limit_is_inclusive_and_deposits_never_lift_the_headroom_past_it() {
        let mut w = window(10);
        assert!(w.admits(0, 10) && !w.admits(0, 11));
        w.record_withdrawal(0, 10);
        assert!(!w.admits(1, 1));
        assert_eq!(w.remaining(1), 0);
        let mut z = window(0);
        assert!(!z.admits(0, 1));
        z.record_deposit(0, 1_000);
        assert!(!z.admits(0, 1), "a limit of 0 admits nothing, deposits or not");
        assert_eq!((z.used(0), z.remaining(0), z.surplus(0)), (0, 0, 1_000));
        // A surplus of 1_000 over a limit of 10: one withdrawal is still at most 10 …
        let mut s = window(10);
        s.record_deposit(0, 1_000);
        assert_eq!((s.used(0), s.remaining(0)), (0, 10));
        assert!(s.admits(0, 10) && !s.admits(0, 11));
        // … but 1_010 in all may leave before the window holds 10 of net outflow.
        let mut out = 0u128;
        while s.admits(0, 10) {
            s.record_withdrawal(0, 10);
            out += 10;
        }
        assert_eq!(out, 1_010);
        assert_eq!((s.used(0), s.remaining(0), s.surplus(0)), (10, 0, 0));
        // The sum saturates: a finite limit refuses it, the unlimited one admits it.
        let mut big = window(u128::MAX - 1);
        big.record_withdrawal(0, u128::MAX - 1);
        assert!(!big.admits(0, 2));
        big.limit = WITHDRAWAL_UNLIMITED;
        assert!(big.admits(0, 2));
        assert_eq!(big.remaining(0), u128::MAX);
    }

    /// One bucket per hour holding both kinds and the peak, ascending; several records in one hour
    /// (several blocks in one second included) share it; at most 26 buckets.
    #[test]
    fn buckets_are_hourly_ascending_and_at_most_26() {
        let mut w = WithdrawalWindow::default();
        let t0 = 1_000 * H;
        w.record_withdrawal(t0, 1);
        w.record_deposit(t0, 4);
        w.record_withdrawal(t0, 2);
        w.record_withdrawal(t0 + H - 1, 3);
        // Running net outflow: 1, −3, −1, 2 — the peak is 2.
        assert_eq!(w.buckets, vec![bucket(1_000, 6, 4, 2)]);
        for k in 1..60u64 {
            if k % 2 == 0 {
                w.record_withdrawal(t0 + k * H, 1);
            } else {
                w.record_deposit(t0 + k * H, 1);
            }
            assert!(w.buckets.len() <= 26);
            assert!(w.buckets.windows(2).all(|p| p[0].hour < p[1].hour));
        }
        assert_eq!(w.buckets.len(), 26);
        assert_eq!(w.buckets[0].hour, 1_059 - 25);
        // Hours 1_034..=1_059: 13 withdrawal hours (even k), 13 deposit hours (odd k); the base
        // hour 1_034 is a withdrawal hour, its peak 1.
        let now = t0 + 59 * H;
        assert_eq!((w.withdrawn(now), w.deposited(now), w.base_peak(now)), (13, 13, 1));
        assert_eq!((w.used(now), w.surplus(now)), (0, 1));
    }

    /// The chain's first hours: the window start saturates at hour 0 and there is no base hour
    /// before hour 25 — the window counts everything since hour 0 in full.
    #[test]
    fn the_window_start_saturates_at_the_chain_start() {
        let mut w = window(5);
        w.record_withdrawal(0, 2);
        w.record_deposit(H, 1);
        w.record_withdrawal(3 * H, 3);
        assert_eq!(w.used(3 * H), 4);
        assert!(!w.admits(3 * H, 2) && w.admits(3 * H, 1));
        assert_eq!(w.used(25 * H - 1), 4, "hour 24: no base hour yet, hour 0 counts in full");
        assert_eq!(w.used(25 * H), 2, "hour 25: hour 0 is the base hour, its withdrawal forgiven");
        assert_eq!(w.used(26 * H), 2, "hour 26: hour 1 is the base hour, its deposit credited");
        assert_eq!(w.used(27 * H), 3, "hour 27: hour 1 is gone");
        assert_eq!(w.used(28 * H), 0, "hour 28: hour 3 is the base hour");
    }

    /// A bucket NEWER than `now` (an `eth_call` at an older block time; never on a write path,
    /// block time not decreasing): its withdrawals count, its deposits do not — stricter both ways
    /// — `prune` keeps it, and a record at the older time goes into its OWN hour, inserted before
    /// it, so the buckets stay ascending and nothing is dated later than it happened.
    #[test]
    fn a_bucket_newer_than_now_counts_its_withdrawals_only_and_records_go_to_their_own_hour() {
        let mut w = window(100);
        w.record_withdrawal(50 * H, 30);
        w.record_deposit(50 * H, 20);
        assert_eq!((w.withdrawn(50 * H), w.deposited(50 * H), w.used(50 * H)), (30, 20, 10));
        assert_eq!((w.withdrawn(40 * H), w.deposited(40 * H), w.used(40 * H)), (30, 0, 30));
        let mut p = w.clone();
        p.prune(40 * H);
        assert_eq!(p, w);
        w.record_withdrawal(40 * H, 5);
        w.record_deposit(45 * H, 1);
        assert_eq!(
            w.buckets,
            vec![bucket(40, 5, 0, 5), bucket(45, 0, 1, 0), bucket(50, 30, 20, 30)]
        );
        assert_eq!(w.used(45 * H), 35 - 1);
    }

    /// The accepted cost of the net reading (spec §10 H1): a deposit made just before a span
    /// starts can leave inside it, so a span can see more than the limit go — here 1_000 + 100 in
    /// one second, none of it paid back within the span. What holds is the bound against the
    /// base hour's low: the custody never sits more than the limit below it.
    #[test]
    fn a_deposit_just_before_a_span_can_leave_inside_it() {
        let limit = 100u128;
        let mut w = window(limit);
        let t = 1_700_000_000u64;
        w.record_deposit(t, 1_000);
        let mut out = 0u128;
        while w.admits(t + 1, 50) {
            w.record_withdrawal(t + 1, 50);
            out += 50;
        }
        assert_eq!(out, 1_100, "the span (t, t + 86_400] sees 1_100 leave");
        // Against the window's start (before the deposit): exactly the limit.
        assert_eq!(out - 1_000, limit);
        assert_eq!(w.remaining(t + 1), 0);
    }

    /// The vault-change exemption's record (spec Q18): an exempt withdrawal records only what the
    /// surplus covers, so `used` never moves — a surplus is used up by the money that really left
    /// (it cannot be spent again afterwards), and with no surplus nothing is recorded (the window
    /// unchanged, `false`). With deposits unrecorded during the exemption (the caller's rule), a
    /// deposit → withdraw loop of ANY size leaves the window exactly as it was.
    #[test]
    fn an_exempt_withdrawal_records_only_what_the_surplus_covers() {
        let t = 1_700_000_000u64;
        let h = withdrawal_hour(t);
        let mut w = window(100);
        w.record_deposit(t, 250);
        w.record_withdrawal(t, 40);
        assert_eq!((w.used(t), w.surplus(t)), (0, 210));
        assert!(w.record_exempt_withdrawal(t, 150));
        assert_eq!((w.used(t), w.surplus(t)), (0, 60));
        assert!(w.record_exempt_withdrawal(t, 500), "the rest of the surplus");
        assert_eq!(w.buckets, vec![bucket(h, 250, 250, 0)]);
        assert_eq!((w.used(t), w.surplus(t)), (0, 0));
        let before = w.clone();
        assert!(!w.record_exempt_withdrawal(t, 1_000), "no surplus: nothing recorded");
        assert_eq!(w, before);
        // A window over 0: nothing recorded, `used` stays.
        let mut o = window(100);
        o.record_withdrawal(t, 80);
        assert!(!o.record_exempt_withdrawal(t + 1, 1));
        assert_eq!(o.used(t + 1), 80);
        // A loop of 150 under a limit of 100, a thousand times — the deposit unrecorded, the
        // withdrawal exempt: the window is untouched, so only the limit leaves afterwards.
        let mut l = window(100);
        l.record_withdrawal(t - 5, 30);
        let before = l.clone();
        for _ in 0..1_000 {
            assert!(!l.record_exempt_withdrawal(t, 150));
        }
        assert_eq!(l, before);
        assert_eq!(l.remaining(t + 600), 70);
    }

    /// **The guarantee (spec §6.4), on random traffic of both kinds**: block times that never go
    /// back (several blocks per second included), random deposits and withdrawals — same-hour
    /// loops, hour-edge straddles and vault-change exemptions among them — and random limits.
    /// While an exemption is in force deposits are not recorded and every withdrawal goes through
    /// [`WithdrawalWindow::record_exempt_withdrawal`] (the engine's rule). For every withdrawal
    /// the limit decides:
    /// 1. the window's decision is EXACTLY the rule on the full recorded history: with `R` the
    ///    recorded custody, admitted iff `max(0, min_b R − R) + x ≤ limit`, `min_b R` its low over
    ///    the base hour `b = hour(T) − 25`, opening included (so the buckets lose nothing, invent
    ///    nothing, and the peak is that low);
    /// 2. right after an admitted one, the custody plus the exemption's net outflow `E` is at
    ///    least its low over hour `b` minus the limit — nothing done during an exemption loosens
    ///    the limit afterwards;
    /// 3. the withdrawals admitted (outside exemptions) within the 86_400 seconds up to it total at
    ///    most the limit plus the deposits recorded since the start of hour `b`.
    ///
    /// And neither a loop nor anything done during an exemption moves `used`.
    #[test]
    fn the_custody_never_falls_more_than_the_limit_below_the_base_hour_low() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut rnd = move |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        /// The low of a time-ordered `(t, value)` history over hour `b`, the value before the
        /// hour (or `opening` with none) included.
        fn low_over(hist: &[(u64, i128)], b: u64, opening: i128) -> i128 {
            let mut low = i128::MAX;
            for &(s, v) in hist.iter().rev() {
                if s >= (b + 1) * H {
                    continue;
                }
                if s < b * H {
                    return low.min(v);
                }
                low = low.min(v);
            }
            low.min(opening)
        }
        // Custody starts high so it never needs to go below 0; only differences matter.
        const V0: i128 = 1 << 80;
        let (mut admitted_n, mut refused_n, mut loops, mut exempt_n, mut straddles) =
            (0, 0, 0, 0, 0);
        for round in 0..60 {
            let lim = 1 + rnd(1_000);
            let limit = u128::from(lim);
            let mut w = window(limit);
            let mut t = 1_700_000_000 + rnd(H);
            let mut exempt = false;
            // The recorded custody R after each record; the custody plus E after each event;
            // every recorded deposit; every withdrawal the limit admitted.
            let (mut r, mut ve) = (V0, V0);
            let mut rec: Vec<(u64, i128)> = Vec::new();
            let mut hist: Vec<(u64, i128)> = Vec::new();
            let mut deps: Vec<(u64, u128)> = Vec::new();
            let mut outs: Vec<(u64, u128)> = Vec::new();
            for step in 0..1_500 {
                t += match rnd(5) {
                    0 => 0,
                    1 => rnd(60),
                    2 => rnd(H),
                    3 => rnd(3 * H),
                    _ => rnd(9 * H),
                };
                // The invariants, and the histories kept to the last 30 hours (plus the value
                // before them).
                assert!(w.buckets.len() <= 26);
                assert!(w.buckets.windows(2).all(|p| p[0].hour < p[1].hour));
                assert!(w.buckets.iter().all(|b| {
                    b.peak <= b.withdrawn && b.withdrawn.saturating_sub(b.deposited) <= b.peak
                }));
                let cut = t.saturating_sub(30 * H);
                for v in [&mut rec, &mut hist] {
                    let keep = v.iter().position(|(s, _)| *s >= cut).unwrap_or(v.len());
                    v.drain(..keep.saturating_sub(1));
                }
                deps.retain(|(s, _)| *s >= cut);
                outs.retain(|(s, _)| *s >= cut);
                // An exemption now and then, for a while (about an eighth of the steps).
                if rnd(if exempt { 30 } else { 200 }) == 0 {
                    exempt = !exempt;
                }
                let before = w.used(t);
                match rnd(8) {
                    // A deposit, sometimes much larger than the limit.
                    0 | 1 => {
                        let span = if rnd(4) == 0 { 5 * lim } else { lim / 2 + 1 };
                        let d = u128::from(1 + rnd(span));
                        // During an exemption it is not recorded, and custody + E stays.
                        if !exempt {
                            w.record_deposit(t, d);
                            r += d as i128;
                            ve += d as i128;
                            rec.push((t, r));
                            deps.push((t, d));
                        }
                        hist.push((t, ve));
                    }
                    // A same-hour loop: deposit C, then withdraw C (exempt or not) — `used` must
                    // not move.
                    2 => {
                        let c = u128::from(1 + rnd(3 * lim));
                        if exempt {
                            // The deposit unrecorded, the withdrawal recorded only as far as the
                            // surplus covers it; custody + E stays.
                            let covered = c.min(w.surplus(t));
                            assert_eq!(w.record_exempt_withdrawal(t, c), covered > 0);
                            if covered > 0 {
                                r -= covered as i128;
                                rec.push((t, r));
                            }
                            assert_eq!(w.used(t), before, "round {round} step {step}: exempt loop");
                            hist.push((t, ve));
                            exempt_n += 1;
                            continue;
                        }
                        w.record_deposit(t, c);
                        r += c as i128;
                        rec.push((t, r));
                        deps.push((t, c));
                        ve += c as i128;
                        hist.push((t, ve));
                        assert_eq!(w.admits(t, c), c.max(before) <= limit, "round {round}");
                        if w.admits(t, c) {
                            w.record_withdrawal(t, c);
                            r -= c as i128;
                            rec.push((t, r));
                            outs.push((t, c));
                            ve -= c as i128;
                            hist.push((t, ve));
                            assert_eq!(w.used(t), before, "round {round} step {step}: a loop moved");
                            loops += 1;
                        }
                    }
                    // An hour-edge straddle: deposit at hh:59:59, withdraw at (hh+1):00:00.
                    3 if !exempt => {
                        let c = u128::from(1 + rnd(lim));
                        t = (withdrawal_hour(t) + 1) * H - 1;
                        w.record_deposit(t, c);
                        r += c as i128;
                        rec.push((t, r));
                        deps.push((t, c));
                        ve += c as i128;
                        hist.push((t, ve));
                        t += 1;
                        if w.admits(t, c) {
                            w.record_withdrawal(t, c);
                            r -= c as i128;
                            rec.push((t, r));
                            outs.push((t, c));
                            ve -= c as i128;
                            hist.push((t, ve));
                            straddles += 1;
                        }
                    }
                    // A withdrawal.
                    _ => {
                        let x = u128::from(1 + rnd(if exempt { 4 * lim } else { lim / 2 + 1 }));
                        if exempt {
                            let covered = x.min(w.surplus(t));
                            assert_eq!(w.record_exempt_withdrawal(t, x), covered > 0);
                            assert_eq!(w.used(t), before, "round {round} step {step}: exempt");
                            if covered > 0 {
                                r -= covered as i128;
                                rec.push((t, r));
                            }
                            // custody −x, E +x: custody + E unchanged.
                            hist.push((t, ve));
                            exempt_n += 1;
                            continue;
                        }
                        // (1) The rule on the full recorded history.
                        let b = withdrawal_hour(t) - 25;
                        let low = low_over(&rec, b, V0);
                        let used = u128::try_from((low - r).max(0)).unwrap();
                        assert_eq!(w.used(t), used, "round {round} step {step}: used");
                        let rule = used + x <= limit;
                        assert_eq!(w.admits(t, x), rule, "round {round} step {step}: the rule");
                        if !rule {
                            refused_n += 1;
                            continue;
                        }
                        w.record_withdrawal(t, x);
                        r -= x as i128;
                        rec.push((t, r));
                        outs.push((t, x));
                        ve -= x as i128;
                        hist.push((t, ve));
                        admitted_n += 1;
                        // (2) The custody plus E against the base hour's low.
                        let low_ve = low_over(&hist[..hist.len() - 1], b, V0);
                        assert!(
                            ve >= low_ve - limit as i128,
                            "round {round} step {step}: {ve} < {low_ve} − {limit}"
                        );
                        // (3) The 86_400 seconds up to it.
                        let out_24h: u128 =
                            outs.iter().filter(|(s, _)| *s + 86_400 > t).map(|(_, v)| v).sum();
                        let dep_b: u128 =
                            deps.iter().filter(|(s, _)| *s >= b * H).map(|(_, v)| v).sum();
                        assert!(out_24h <= limit + dep_b, "round {round} step {step}: 24 h");
                    }
                }
            }
        }
        println!(
            "net-outflow fuzz: {admitted_n} admitted, {refused_n} refused, {loops} loops, \
             {straddles} straddles, {exempt_n} exempt"
        );
        assert!(
            admitted_n > 10_000
                && refused_n > 1_000
                && loops > 2_000
                && straddles > 1_000
                && exempt_n > 1_000,
            "{admitted_n} admitted, {refused_n} refused, {loops} loops, {straddles} straddles, \
             {exempt_n} exempt"
        );
    }

    /// v44 V2c (Q13): the nomination lives 7 days — deliberately the timelocks' expiry window,
    /// under its own name — inclusive at its last second, and the derived time saturates.
    #[test]
    fn an_admin_nomination_expires_7_days_after_it_is_made() {
        assert_eq!(ADMIN_NOMINATION_TTL_SECS, 604_800);
        assert_eq!(ADMIN_NOMINATION_TTL_SECS, ADMIN_DELAY_EXPIRY_SECS);
        let p = PendingAdmin { pending: Address::from([0xab; 20]), nominated_at: 1_000 };
        assert_eq!(p.expires_at(), 1_000 + 604_800);
        assert!(!p.is_expired(1_000));
        assert!(!p.is_expired(1_000 + 604_800), "the last second still accepts");
        assert!(p.is_expired(1_000 + 604_801));
        let p = PendingAdmin { pending: Address::from([0xab; 20]), nominated_at: u64::MAX - 1 };
        assert_eq!(p.expires_at(), u64::MAX);
        assert!(!p.is_expired(u64::MAX), "saturated: never expires, never wraps");
    }

    /// The admin nomination is a positional fixarray(2) — `[bin8(20) address, uint]`, like `pvlt`
    /// — and round-trips; its address field is the bytes a bare address blob carries.
    #[test]
    fn an_admin_nomination_encodes_positionally_and_round_trips() {
        let nominee = Address::from([0xcd; 20]);
        for nominated_at in [0u64, 127, 128, 1_700_000_000, u64::MAX] {
            let p = PendingAdmin { pending: nominee, nominated_at };
            let bytes = crate::codec::encode(&p).unwrap();
            assert_eq!(&bytes[..3], &[0x92, 0xc4, 0x14], "fixarray(2), then bin8(20)");
            assert_eq!(&bytes[3..23], nominee.as_slice());
            assert_eq!(&bytes[23..], crate::codec::encode(&nominated_at).unwrap().as_slice());
            assert_eq!(crate::codec::decode::<PendingAdmin>(&bytes).unwrap(), p);
        }
        // The address part is the bytes v43's bare-address `padm` blob carried: bin8(20).
        let bare: Vec<u8> = [&[0xc4, 0x14][..], nominee.as_slice()].concat();
        let rec = crate::codec::encode(&PendingAdmin { pending: nominee, nominated_at: 0 }).unwrap();
        assert_eq!(&rec[1..23], &bare[..]);
    }

    /// The pending vault change is a positional fixarray(2) — `[bin8(20) address, uint]` — and
    /// round-trips; its address field is the bytes a bare address blob carries.
    #[test]
    fn a_pending_vault_change_encodes_positionally_and_round_trips() {
        let vault = Address::from([0xab; 20]);
        for executable_at in [0u64, 127, 259_200, 1_700_259_200, u64::MAX] {
            let p = PendingVaultChange { new_vault: vault, executable_at };
            let bytes = crate::codec::encode(&p).unwrap();
            assert_eq!(&bytes[..3], &[0x92, 0xc4, 0x14], "fixarray(2), then bin8(20)");
            assert_eq!(&bytes[3..23], vault.as_slice());
            assert_eq!(&bytes[23..], crate::codec::encode(&executable_at).unwrap().as_slice());
            assert_eq!(crate::codec::decode::<PendingVaultChange>(&bytes).unwrap(), p);
        }
    }
}
