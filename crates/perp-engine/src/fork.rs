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
