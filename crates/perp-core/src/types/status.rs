//! The emergency stop: a market's TRADING STATUS, the exchange-wide one, and the withdrawal pause
//! (`docs/perpdex-emergency-stop-spec.md`).
//!
//! Three levels, each strictly tighter than the one before it, so the status IN FORCE for a market
//! is just the larger code of its own status and the global one ([`TradingStatus::effective`]).
//! The withdrawal pause is independent of both: a separate global bool.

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
    /// `withdraw` is refused while this is set. Independent of the trading status.
    pub withdrawals_paused: bool,
}

impl GlobalTradingState {
    /// Whether this is the default state (normal, withdrawals open) — stored as an absent key.
    #[inline]
    pub fn is_default(&self) -> bool {
        *self == Self::default()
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
}
