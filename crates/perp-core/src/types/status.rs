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
            GlobalTradingState { global_status: 2, withdrawals_paused: false },
            GlobalTradingState { global_status: 0, withdrawals_paused: true },
            GlobalTradingState { global_status: 1, withdrawals_paused: true },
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
