//! Which rule version a block runs under: [`PerpFork::active_at`], plus a per-thread schedule
//! override for tests (hardfork spec §4).

pub use perp_core::fork::PerpFork;

/// The version in force on `chain_id` at `timestamp`. Read through
/// [`PerpHost::fork`](crate::host::PerpHost::fork).
#[inline]
pub(crate) fn active(chain_id: u64, timestamp: u64) -> PerpFork {
    #[cfg(any(test, feature = "test-fork"))]
    if let Some(fork) = testing::overridden(timestamp) {
        return fork;
    }
    PerpFork::active_at(chain_id, timestamp)
}

/// Runs a test under a schedule of its own. The chain id cannot select it: signed messages contain
/// the id, so the goldens' bytes would change with it.
#[cfg(any(test, feature = "test-fork"))]
pub mod testing {
    use std::{cell::RefCell, vec::Vec};

    use super::PerpFork;

    std::thread_local! {
        static SCHEDULE: RefCell<Option<Vec<(PerpFork, u64)>>> = const { RefCell::new(None) };
    }

    pub(super) fn overridden(timestamp: u64) -> Option<PerpFork> {
        SCHEDULE.with_borrow(|s| s.as_deref().map(|s| PerpFork::active_in(s, timestamp)))
    }

    /// Puts this thread's engine on `schedule`, on every chain id, until the guard drops. An empty
    /// schedule pins `Launch`.
    #[must_use = "the schedule holds only while the guard is alive"]
    pub fn schedule(schedule: &[(PerpFork, u64)]) -> Guard {
        Guard(SCHEDULE.replace(Some(schedule.to_vec())))
    }

    /// Restores the schedule in force before [`schedule`].
    #[derive(Debug)]
    pub struct Guard(Option<Vec<(PerpFork, u64)>>);

    impl Drop for Guard {
        fn drop(&mut self) {
            SCHEDULE.set(self.0.take());
        }
    }
}

/// The rules of [`PerpFork::TestNext`]: one of each kind a real fork brings — a changed formula
/// that feeds stored sums, a new selector writing a new key, and appended fields on a typed struct
/// (`MarketHot::test_trades`) and on a byte-tier one (`GlobalTradingState::test_note`).
#[cfg(feature = "test-fork")]
#[allow(missing_docs)]
pub mod test_rules {
    use alloy_sol_types::{sol, SolCall};
    use perp_core::{
        codec::encode,
        error::{perp_err, PerpError},
    };
    use primitives::{Bytes, B256};

    use super::PerpFork;
    use crate::{host::PerpHost, storage};

    sol! {
        function testForkNote(uint8 note) external;
    }

    /// The key `testForkNote` writes.
    pub const NOTE_KEY: B256 = {
        let mut k = [0u8; 32];
        [k[0], k[1], k[2], k[3]] = *b"tfrk";
        B256::new(k)
    };

    /// What the fork adds to every taker rate, in ppm.
    pub const TAKER_SURCHARGE_PPM: u64 = 150;

    pub(crate) fn taker_fee_ppm(fork: PerpFork, launch: u64) -> u64 {
        if fork.is_active(PerpFork::TestNext) {
            launch + TAKER_SURCHARGE_PPM
        } else {
            launch
        }
    }

    pub(crate) fn run_test_fork_note<H: PerpHost>(
        input: &[u8],
        context: &mut H,
    ) -> Result<Bytes, PerpError> {
        let note = testForkNoteCall::abi_decode_validate(input)
            .map_err(|_| perp_err("testForkNote: invalid calldata"))?
            .note;
        let mut state = storage::load_global_trading_state(context)?;
        state.test_note = note;
        storage::save_global_trading_state(context, &state)?;
        storage::store_blob(context, NOTE_KEY, &encode(&note)?)?;
        Ok(Bytes::new())
    }
}
