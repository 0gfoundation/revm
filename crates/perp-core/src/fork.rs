//! Rule versions of the engine, activated by block timestamp (hardfork spec §3).
//!
//! One binary holds the old and the new rules. Before a fork's activation time it must be
//! indistinguishable from the binary that did not know the fork; from the first block whose
//! `timestamp >= T`, every node applies the new rules. The block timestamp is in the header and
//! never decreases, so all nodes switch at the same block and a fork never deactivates.
//!
//! # Adding a fork
//!
//! 1. Append a variant to [`PerpFork`] (declaration order is activation order) and move
//!    [`PerpFork::LATEST`] to it.
//! 2. Give it a new [`PerpFork::commitment_version`] byte.
//! 3. Schedule it on each chain in [`SCHEDULES`]. The time must lie in the future when the release
//!    ships: a node that installs it late has already executed blocks under the old rules.
//! 4. Gate every change of result with [`PerpFork::is_active`].
//!
//! Once its time has passed on a chain that cannot be wiped, a fork is frozen: neither its time nor
//! its rules may change. A mistake in it is fixed by the next fork. While a chain may still be
//! wiped, a wipe folds its forks into `Launch` and clears its row.

/// A version of the engine's rules. Ordered: a later fork includes every earlier one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PerpFork {
    /// The rules a chain starts with.
    Launch,
    /// TEST-ONLY, never in a node build: exercises the fork machinery before a real fork exists.
    /// Gated by the feature alone, never by `cfg(test)`: other crates' tests link this one without
    /// it, and would then disagree with the engine about the variants.
    #[cfg(feature = "test-fork")]
    TestNext,
}

impl PerpFork {
    /// The newest REAL fork this binary knows. Written out, not derived from the variants: cargo
    /// unifies `test-fork` across a build, which would silently move every test onto the test fork.
    pub const LATEST: Self = Self::Launch;

    /// Whether the rules of `fork` are in force when `self` is the active version.
    #[inline]
    pub const fn is_active(self, fork: Self) -> bool {
        self as u8 >= fork as u8
    }

    /// The version byte mixed into the block commitment. Distinct for EVERY fork, even one that
    /// leaves the hash scheme alone: a node that missed the upgrade then diverges at the first block
    /// that writes perp state, not hours later at the first call that meets a changed rule.
    #[inline]
    pub const fn commitment_version(self) -> u8 {
        match self {
            Self::Launch => crate::commitment::LAUNCH_COMMITMENT_VERSION,
            #[cfg(feature = "test-fork")]
            Self::TestNext => 0xFF,
        }
    }

    /// The version in force on chain `chain_id` in a block with this timestamp (seconds).
    ///
    /// An unlisted chain stays on [`Self::Launch`]: it fails CLOSED. A forgotten row then means the
    /// fork activates nowhere, the same on every node, instead of on each node as it is upgraded.
    #[inline]
    pub fn active_at(chain_id: u64, timestamp: u64) -> Self {
        match SCHEDULES.iter().find(|(id, _)| *id == chain_id) {
            Some((_, Schedule::AlwaysLatest)) => Self::LATEST,
            Some((_, Schedule::At(forks))) => Self::active_in(forks, timestamp),
            None => Self::Launch,
        }
    }

    /// The last of `forks` (ascending) activated at `timestamp`, [`Self::Launch`] if none.
    #[inline]
    pub fn active_in(forks: &[(Self, u64)], timestamp: u64) -> Self {
        forks
            .iter()
            .rev()
            .find(|(_, at)| *at <= timestamp)
            .map_or(Self::Launch, |(fork, _)| *fork)
    }
}

/// How a chain's version follows its clock.
#[derive(Clone, Copy, Debug)]
pub enum Schedule {
    /// The newest rules from the first block: test and bench environments, never a deployment.
    AlwaysLatest,
    /// Each fork with its activation time in seconds, both strictly ascending.
    At(&'static [(PerpFork, u64)]),
}

/// The schedule of every chain that has one. List a new deployment as soon as its chain id is
/// chosen, with an empty row until its first fork.
pub const SCHEDULES: &[(u64, Schedule)] = &[
    // The defaults of the standalone host and of revm's `CfgEnv`, which the engine's tests and
    // benches run on. No deployment may use either id.
    (0, Schedule::AlwaysLatest),
    (1, Schedule::AlwaysLatest),
    // The PerpDEX devnet.
    (1337, Schedule::At(&[])),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_schedules_are_well_formed() {
        for (i, (id, schedule)) in SCHEDULES.iter().enumerate() {
            assert!(SCHEDULES[..i].iter().all(|(other, _)| other != id), "chain {id} twice");
            let Schedule::At(forks) = schedule else {
                assert!(*id <= 1, "chain {id}: a deployment needs an explicit schedule");
                continue;
            };
            for (fork, at) in *forks {
                assert!(*fork > PerpFork::Launch, "chain {id}: Launch is never scheduled");
                assert!(*fork <= PerpFork::LATEST, "chain {id}: {fork:?} is not a real fork");
                assert!(*at > 0, "chain {id}: {fork:?} has no time");
            }
            assert!(
                forks.windows(2).all(|w| w[0].0 < w[1].0 && w[0].1 < w[1].1),
                "chain {id}: forks and times must both ascend"
            );
        }
    }

    #[test]
    fn an_unlisted_chain_fails_closed() {
        for ts in [0, 1_800_000_000, u64::MAX] {
            assert_eq!(PerpFork::active_at(987_654_321, ts), PerpFork::Launch);
            assert_eq!(PerpFork::active_at(0, ts), PerpFork::LATEST);
            assert_eq!(PerpFork::active_at(1, ts), PerpFork::LATEST);
        }
    }

    /// The byte the running devnet hashes; moving it needs a wipe or a fork.
    #[test]
    fn launch_commits_with_byte_46() {
        assert_eq!(PerpFork::Launch.commitment_version(), 46);
    }

    #[cfg(feature = "test-fork")]
    #[test]
    fn a_fork_activates_at_the_first_block_at_or_after_its_time() {
        let forks = [(PerpFork::TestNext, 1_000)];
        for (ts, want) in [
            (0, PerpFork::Launch),
            (999, PerpFork::Launch),
            (1_000, PerpFork::TestNext),
            (1_001, PerpFork::TestNext),
            (u64::MAX, PerpFork::TestNext),
        ] {
            assert_eq!(PerpFork::active_in(&forks, ts), want, "at {ts}");
        }
        assert!(PerpFork::TestNext.is_active(PerpFork::Launch));
        assert!(!PerpFork::Launch.is_active(PerpFork::TestNext));
        assert_ne!(
            PerpFork::TestNext.commitment_version(),
            PerpFork::Launch.commitment_version()
        );
        assert_ne!(PerpFork::LATEST, PerpFork::TestNext);
    }
}
