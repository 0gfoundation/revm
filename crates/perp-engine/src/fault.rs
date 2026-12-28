//! **Test-only failpoint** after every perp state write — what the fault sweeps use to prove the
//! undo backstop: an error injected after ANY write of a call must leave nothing of that call
//! behind (a `Reject` → a clean revert, a `Fatal` → `Err(Fatal)` and a discarded transaction).
//!
//! The hooks sit in `storage.rs`, right after every typed-store mutator and every host write
//! (byte overlay, sticky overlay), and in the call shell after the success-path drain
//! ([`check`]), so a fault after a call's LAST write is covered too.
//!
//! # Gating — the `fault-inject` cargo feature, and nothing else
//!
//! Without the feature every hook is an `#[inline(always)]` `Ok(())`: a node build, and every
//! perf binary, compiles the exact same code as if the hooks were not there. The feature is NOT
//! implied by `cfg(test)` either, so a release `cargo test` perf A/B measures the shipped code;
//! the engine's own sweeps are `#[cfg(feature = "fault-inject")]` and run with
//! `cargo test -p perp-engine --lib --features fault-inject`.
//!
//! **Never enable it in a node build.** Note how cargo unifies features: any build that compiles
//! a crate dev-depending on `perp-engine/fault-inject` (`revm-ee-tests`, e.g. under
//! `cargo test --workspace`) compiles perp-engine ONCE, with the feature on, for every crate of
//! that build. That is harmless for tests — an un-armed failpoint never fires — but it is why
//! the feature must stay out of every non-dev dependency edge.
//!
//! # Semantics (thread-local, so parallel tests do not see each other)
//!
//! * `arm(k, kind)` resets the counters and arms the failpoint: the `k`-th hooked write from
//!   now on fails with `kind`. It returns an `Armed` guard whose `Drop` disarms — including on
//!   unwinding — so a trial that did not reach its `k`-th write, or panicked, can never leave the
//!   failpoint armed for the next (real) call.
//! * A fallible site ([`after_write`]) returns the error itself. An infallible one
//!   ([`after_write_deferred`], the batch working-set flush) leaves it PENDING, and the next
//!   fallible hook or the shell's [`check`] returns it.
//! * `take_tripped` says whether the failpoint fired since the last `arm`; `hits` counts the
//!   hooked writes seen while armed. (These exist only with the feature.)
//!
//! # The READ failpoint (T4 P0, amendment A10)
//!
//! A separate, independent failpoint sits at the host's read boundary: with `arm_read(k)` the
//! `k`-th host read — `perp_load`, `perp_load_arc` or `code_kind`, on either host — fails
//! with a storage error (`host::db_err`, the very path a real node-local read failure takes). A
//! storage error is `Fatal`: whatever handler it passes through, the call must come back
//! `Err(Fatal)` — never a revert, a skipped sweep item, a per-item batch `Rejected` or a
//! `TriggerRejected`, each of which would fork the state between the node that could not read and
//! the ones that could. The fault sweeps run it over the pinned scenarios
//! (`tests::fault_sweep::reads`). [`before_read`] is an inlined `Ok(())` without the feature.
//!
//! # System-loop items (T4)
//!
//! A system loop (the liquidation sweep, a trigger fire, an out-of-band expiry) marks the region
//! of one ITEM ([`note_item`]), so a sweep can tell a fault that landed inside an item
//! (`tripped_in_item`, snapshotted at the trip like `tripped_in_batch`) — one the loop must absorb
//! as a skip, rolled back by the item's own checkpoint. A step of a price batch is such a region
//! too ([`note_step`]), around the items of its sweep: a fault outside every item belongs to the
//! step. Every skip the loop records (`sweep_skip::record_sweep_skip`) lands in a thread-local SKIP
//! LOG ([`note_skip`], `take_skip_log`), which the sweep checks against what it injected.
//!
//! The FORCED-SKIP REFERENCE is how a sweep verifies a skip EXACTLY: `force_skip(&record)` makes
//! the loop skip that same item at its very start (right after its checkpoint opens —
//! [`take_forced_skip`]), charging the same steps, without running any of it. A trial whose fault
//! was absorbed must then equal that reference in everything — output, logs, state, cache —
//! because the item's partial writes and logs were rolled back exactly and every LATER item ran
//! the same. Without the feature [`take_forced_skip`] is an inlined `None`.

#[cfg(feature = "fault-inject")]
pub use imp::{
    arm, arm_read, armed, disarm, force_skip, forced_skip_consumed, hits, read_hits, take_skip_log,
    take_read_tripped, take_tripped, tripped_in_batch, tripped_in_item, Armed, ArmedRead, FaultKind,
    Forced, SkipRecord,
};

use crate::{sweep_skip::SkipKind, PerpError};

/// The revert reason of an injected `Reject` (and the message of an injected `Fatal`), and the
/// reason a forced skip ([`take_forced_skip`]) fails its item with.
pub const FAULT_REASON: &str = "perpdex: fault-inject";

/// The storage error an armed READ failpoint injects (through `host::db_err`).
pub const READ_FAULT: &str = "perpdex: fault-inject read";

/// The READ failpoint, before every host read (`perp_load`, `perp_load_arc`,
/// `code_kind`): `Err` — a storage error, `Fatal` — when the armed read failpoint fires
/// here. A no-op `Ok(())` without the `fault-inject` feature.
#[inline(always)]
pub(crate) fn before_read() -> Result<(), PerpError> {
    #[cfg(feature = "fault-inject")]
    if imp::count_read() {
        return Err(crate::host::db_err(READ_FAULT));
    }
    Ok(())
}

/// Marks the region of one system-loop item: `Some(kind)` as the item starts (right after its
/// checkpoint opens), `None` once its result is in. A no-op without the `fault-inject` feature.
#[inline(always)]
pub(crate) fn note_item(kind: Option<SkipKind>) {
    #[cfg(feature = "fault-inject")]
    imp::note_item(kind);
    #[cfg(not(feature = "fault-inject"))]
    let _ = kind;
}

/// Marks the region of one step of a price batch, as [`note_item`] does an item's. An item inside
/// the step takes precedence. A no-op without the `fault-inject` feature.
#[inline(always)]
pub(crate) fn note_step(kind: Option<SkipKind>) {
    #[cfg(feature = "fault-inject")]
    imp::note_step(kind);
    #[cfg(not(feature = "fault-inject"))]
    let _ = kind;
}

/// The forced-skip reference: `Some(spent)` when the sweep forced THIS item to be skipped at its
/// start (`force_skip`) — the caller charges `spent` steps of its budget and fails the item with
/// [`FAULT_REASON`]. Consumed on the first match. Always `None` without the `fault-inject`
/// feature.
#[inline(always)]
pub(crate) fn take_forced_skip(
    kind: SkipKind,
    user: primitives::Address,
    market_id: u64,
    item_id: [u8; 32],
) -> Option<u32> {
    #[cfg(feature = "fault-inject")]
    return imp::take_forced_skip(kind, user, market_id, item_id);
    #[cfg(not(feature = "fault-inject"))]
    {
        let _ = (kind, user, market_id, item_id);
        None
    }
}

/// Appends a recorded skip to the thread's skip log. A no-op without the `fault-inject` feature.
#[inline(always)]
pub(crate) fn note_skip(skip: &crate::sweep_skip::Skip<'_>) {
    #[cfg(feature = "fault-inject")]
    imp::note_skip(skip);
    #[cfg(not(feature = "fault-inject"))]
    let _ = skip;
}

/// Failpoint after a perp write at a FALLIBLE site: `Err` when the armed failpoint fires here (or
/// a deferred one is pending). A no-op `Ok(())` without the `fault-inject` feature.
#[inline(always)]
pub(crate) fn after_write() -> Result<(), PerpError> {
    #[cfg(feature = "fault-inject")]
    return imp::after_write();
    #[cfg(not(feature = "fault-inject"))]
    Ok(())
}

/// Failpoint after a perp write at an INFALLIBLE site: when the armed failpoint fires here, the
/// error is left pending for the next [`after_write`] / [`check`]. A no-op without the feature.
#[inline(always)]
pub(crate) fn after_write_deferred() {
    #[cfg(feature = "fault-inject")]
    imp::after_write_deferred();
}

/// Notes a batch working set being attached (`true`) or flushed (`false`), so a sweep can tell a
/// fault that landed INSIDE a batch (`tripped_in_batch`). A no-op without the feature.
#[inline(always)]
pub(crate) fn note_batch(attached: bool) {
    #[cfg(feature = "fault-inject")]
    imp::note_batch(attached);
    #[cfg(not(feature = "fault-inject"))]
    let _ = attached;
}

/// The shell's last failpoint, after the call's success-path drain: returns a pending deferred
/// fault. A no-op `Ok(())` without the `fault-inject` feature.
#[inline(always)]
pub(crate) fn check() -> Result<(), PerpError> {
    #[cfg(feature = "fault-inject")]
    return imp::check();
    #[cfg(not(feature = "fault-inject"))]
    Ok(())
}

/// Every write site in `storage.rs` — and in `storage/seen_log.rs`, the replay guard's module,
/// which must write only through `storage.rs`'s hooked sticky helpers — carries its failpoint: a
/// mutator call on the typed store, or a host write, with no `after_write` hook before the
/// function's next write or its end is a site a fault sweep cannot reach. "Next write" skips only
/// an exclusive branch's (past an `} else`, or a sibling `match` arm), so a fast path's dropped hook
/// is not masked by its fallback's. Compiled with or without the feature (it reads the source).
#[cfg(test)]
mod hook_coverage {
    /// The seen log writes nothing directly: every one of its writes goes through
    /// `store_blob_sticky(_owned)` (hooked in `storage.rs`), so the scan of its source finds no
    /// write site — and it would find, and require a hook for, any direct host write added there.
    #[test]
    fn the_seen_log_writes_only_through_the_hooked_sticky_helpers() {
        let src = include_str!("storage/seen_log.rs");
        assert!(src.contains("store_blob_sticky(context,") && src.contains("store_blob_sticky_owned("));
        for direct in ["context.perp_store(", "context.perp_store_sticky(", "typed_store_mut("] {
            assert!(!src.contains(direct), "storage/seen_log.rs writes directly: `{direct}`");
        }
    }

    #[test]
    fn every_storage_write_site_is_followed_by_its_failpoint() {
        let mut missing = Vec::new();
        let mut sites = scan("storage.rs", include_str!("storage.rs"), &mut missing);
        sites += scan("storage/seen_log.rs", include_str!("storage/seen_log.rs"), &mut missing);
        assert!(sites > 40, "the scan found only {sites} write sites — did the pattern rot?");
        assert!(missing.is_empty(), "write sites without a failpoint:\n{}", missing.join("\n"));
    }

    /// Scans one source; returns its write-site count and pushes every unhooked site to
    /// `missing`. The typed store's field mutators must all be FOUND in `storage.rs`.
    fn scan(file: &str, src: &str, missing: &mut Vec<String>) -> usize {
        // Call-scoped scratch, not perp state: never in the delta (a rollback clears it).
        const NOT_STATE: [&str; 1] = ["cross_health_memo_mut("];
        // The typed store's narrow field mutators. Their names fit no prefix rule (only
        // `account_totals_mut` ends in `_mut`), so they are matched by name and by their `_set`
        // shape, and each must be FOUND as a write site below: a rename that escapes both rules
        // fails the scan instead of silently dropping its sites from it.
        const FIELD_WRITES: [&str; 4] =
            ["account_set_nonce", "account_totals_mut", "position_set_sides", "cross_legs_set"];
        let lines: Vec<&str> = src.lines().collect();
        let is_write = |l: &str| {
            let typed = l.find("typed_store_mut(context).").map(|at| {
                let op = &l[at + "typed_store_mut(context).".len()..];
                let name = op.split('(').next().unwrap_or("");
                !NOT_STATE.iter().any(|n| op.starts_with(n))
                    && (name.starts_with("set_")
                        || name.starts_with("remove_")
                        || name.ends_with("_mut")
                        || name.starts_with("prices_")
                        || name.starts_with("level_")
                        || name.starts_with("orders_")
                        || name == "flush_batch"
                        || FIELD_WRITES.contains(&name)
                        || name.contains("_set_")
                        || name.ends_with("_set"))
            });
            typed == Some(true)
                || l.contains("context.perp_store(")
                || l.contains("context.perp_store_sticky(")
        };
        let indent = |s: &str| s.len() - s.trim_start().len();
        let mut sites = 0;
        for (i, l) in lines.iter().enumerate() {
            if !is_write(l) {
                continue;
            }
            sites += 1;
            // The hook must come before the function ends and before any other write — except
            // one in an exclusive branch: past an `} else` (where only a hook after the whole
            // if/else covers this write, not the else branch's own) or in a sibling match arm.
            let mut hooked = false;
            let mut else_at: Option<usize> = None;
            for n in lines[i + 1..].iter().take(11) {
                let t = n.trim_start();
                if t.starts_with("pub fn ") || t.starts_with("fn ") {
                    break;
                }
                if n.contains("crate::fault::after_write") {
                    if else_at.is_none_or(|e| indent(n) <= e) {
                        hooked = true;
                        break;
                    }
                } else if t.starts_with("} else") {
                    else_at = Some(indent(n));
                } else if is_write(n) {
                    let sibling_arm = l.contains("=>") && n.contains("=>");
                    if else_at.is_none() && !sibling_arm {
                        break; // another write first: this one has no failpoint of its own
                    }
                }
            }
            if !hooked {
                missing.push(format!("{file}:{}: {}", i + 1, l.trim()));
            }
        }
        if file == "storage.rs" {
            for name in FIELD_WRITES {
                let call = format!("typed_store_mut(context).{name}(");
                assert!(
                    lines.iter().any(|l| l.contains(&call) && is_write(l)),
                    "no write site of the field mutator `{name}` in storage.rs — renamed?"
                );
            }
        }
        sites
    }
}

#[cfg(feature = "fault-inject")]
mod imp {
    use core::cell::{Cell, RefCell};

    use primitives::Address;

    use super::FAULT_REASON;
    use crate::{sweep_skip::SkipKind, PerpError};

    /// What an armed failpoint injects.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub enum FaultKind {
        /// A business-style reject: the call must come back as a clean revert.
        Reject,
        /// A halt-class error: the call must come back as `Err(Fatal)`, never swallowed.
        Fatal,
    }

    impl FaultKind {
        fn error(self) -> PerpError {
            match self {
                FaultKind::Reject => PerpError::Reject(FAULT_REASON.into()),
                FaultKind::Fatal => PerpError::Fatal(FAULT_REASON.into()),
            }
        }
    }

    std::thread_local! {
        /// `(k, kind)` while armed.
        static ARMED: Cell<Option<(u64, FaultKind)>> = const { Cell::new(None) };
        /// Hooked writes seen since [`arm`], while armed.
        static COUNT: Cell<u64> = const { Cell::new(0) };
        /// A fault an infallible site left for the next fallible hook.
        static PENDING: Cell<Option<FaultKind>> = const { Cell::new(None) };
        /// The failpoint fired since [`arm`].
        static TRIPPED: Cell<bool> = const { Cell::new(false) };
        /// A batch working set is attached (since [`arm`]).
        static BATCH: Cell<bool> = const { Cell::new(false) };
        /// … it was when the failpoint fired.
        static TRIPPED_IN_BATCH: Cell<bool> = const { Cell::new(false) };
        /// The system-loop item running now ([`note_item`]).
        static ITEM: Cell<Option<SkipKind>> = const { Cell::new(None) };
        /// The price batch's step running now ([`note_step`]).
        static STEP: Cell<Option<SkipKind>> = const { Cell::new(None) };
        /// … the item running when the failpoint fired, else the step.
        static TRIPPED_IN_ITEM: Cell<Option<SkipKind>> = const { Cell::new(None) };
        /// The skips recorded since the last [`arm`] / [`force_skip`] / [`take_skip_log`].
        static SKIP_LOG: RefCell<Vec<SkipRecord>> = const { RefCell::new(Vec::new()) };
        /// The item [`force_skip`] asked to be skipped, until a loop consumes it.
        static FORCED: RefCell<Option<SkipRecord>> = const { RefCell::new(None) };
        /// … and whether it was consumed.
        static FORCED_CONSUMED: Cell<bool> = const { Cell::new(false) };
        /// The READ failpoint: `k` while armed.
        static READ_ARMED: Cell<Option<u64>> = const { Cell::new(None) };
        /// Host reads seen since [`arm_read`], while armed.
        static READ_COUNT: Cell<u64> = const { Cell::new(0) };
        /// The read failpoint fired since [`arm_read`].
        static READ_TRIPPED: Cell<bool> = const { Cell::new(false) };
    }

    /// One recorded skip (`sweep_skip::record_sweep_skip`).
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct SkipRecord {
        /// What the loop skipped.
        pub kind: SkipKind,
        /// The item's user (a liquidation candidate, a trigger's or an order's owner).
        pub user: Address,
        /// The market whose sweep ran.
        pub market_id: u64,
        /// Zero for a liquidation candidate, the algoId / orderId otherwise.
        pub item_id: [u8; 32],
        /// Steps of the shared sweep budget the attempt had spent before it failed.
        pub spent: u32,
        /// The skip quarantined the candidate.
        pub quarantined: bool,
        /// The full error text.
        pub reason: String,
        /// The liquidation sweep's shared ADL budget before the attempt (0 for other kinds).
        pub adl_before: u32,
        /// … and at the fault, before the restore.
        pub adl_at_fault: u32,
        /// The sweep's `deferred` before the attempt (false for other kinds).
        pub deferred_before: bool,
        /// … and at the fault, before the restore.
        pub deferred_at_fault: bool,
    }

    impl SkipRecord {
        /// The item's identity and what the skip did — everything a forced-skip reference of the
        /// same item must reproduce. (The locals at the fault are the TRIAL's: a forced skip
        /// faults before the attempt spends anything.)
        pub fn outcome(&self) -> (SkipKind, Address, u64, [u8; 32], u32, bool, &str) {
            (
                self.kind,
                self.user,
                self.market_id,
                self.item_id,
                self.spent,
                self.quarantined,
                &self.reason,
            )
        }
    }

    /// RAII guard of [`arm`]: dropping it (unwinding included) disarms the failpoint.
    #[must_use = "the failpoint is disarmed when the guard drops"]
    #[derive(Debug)]
    pub struct Armed(());

    impl Drop for Armed {
        fn drop(&mut self) {
            disarm();
        }
    }

    /// Arms the failpoint on this thread: the `k`-th hooked write from now on (`k >= 1`) fails
    /// with `kind`. Resets the write count, any pending fault and the tripped flag.
    pub fn arm(k: u64, kind: FaultKind) -> Armed {
        assert!(k >= 1, "fault::arm: k counts writes from 1");
        ARMED.set(Some((k, kind)));
        COUNT.set(0);
        PENDING.set(None);
        TRIPPED.set(false);
        BATCH.set(false);
        TRIPPED_IN_BATCH.set(false);
        ITEM.set(None);
        STEP.set(None);
        TRIPPED_IN_ITEM.set(None);
        SKIP_LOG.with(|l| l.borrow_mut().clear());
        Armed(())
    }

    /// Disarms the failpoint and drops any pending fault. Keeps [`take_tripped`] and [`hits`].
    pub fn disarm() {
        ARMED.set(None);
        PENDING.set(None);
    }

    /// The failpoint is armed, or a fault is pending.
    pub fn armed() -> bool {
        ARMED.get().is_some() || PENDING.get().is_some()
    }

    /// Whether the failpoint fired since the last [`arm`]; clears the flag.
    pub fn take_tripped() -> bool {
        TRIPPED.replace(false)
    }

    /// Whether a batch working set was attached when the failpoint last fired.
    pub fn tripped_in_batch() -> bool {
        TRIPPED_IN_BATCH.get()
    }

    pub(super) fn note_batch(attached: bool) {
        BATCH.set(attached);
    }

    /// The system-loop item running when the failpoint last fired, or the price batch's step around
    /// it (`None`: outside both).
    pub fn tripped_in_item() -> Option<SkipKind> {
        TRIPPED_IN_ITEM.get()
    }

    pub(super) fn note_item(kind: Option<SkipKind>) {
        ITEM.set(kind);
    }

    pub(super) fn note_step(kind: Option<SkipKind>) {
        STEP.set(kind);
    }

    pub(super) fn note_skip(skip: &crate::sweep_skip::Skip<'_>) {
        let rec = SkipRecord {
            kind: skip.kind,
            user: skip.user,
            market_id: skip.market_id,
            item_id: skip.item_id,
            spent: skip.spent,
            quarantined: skip.quarantined,
            reason: skip.reason.to_owned(),
            adl_before: skip.locals.adl_before,
            adl_at_fault: skip.locals.adl_at_fault,
            deferred_before: skip.locals.deferred_before,
            deferred_at_fault: skip.locals.deferred_at_fault,
        };
        SKIP_LOG.with(|l| l.borrow_mut().push(rec));
    }

    /// The skips recorded on this thread since the last [`arm`] / [`force_skip`] / call of this;
    /// clears the log.
    pub fn take_skip_log() -> Vec<SkipRecord> {
        SKIP_LOG.with(|l| core::mem::take(&mut *l.borrow_mut()))
    }

    /// RAII guard of [`force_skip`]: dropping it clears a force no loop consumed.
    #[must_use = "the force lasts only while the guard lives"]
    #[derive(Debug)]
    pub struct Forced(());

    impl Drop for Forced {
        fn drop(&mut self) {
            FORCED.with(|f| f.borrow_mut().take());
        }
    }

    /// Forces the system loop to skip the item `rec` names (`kind`, `user`, `market_id`,
    /// `item_id`) at its start, charging `rec.spent` steps, the next time it reaches it on this
    /// thread — the forced-skip reference (module docs). Clears the skip log and the consumed flag.
    pub fn force_skip(rec: &SkipRecord) -> Forced {
        FORCED.with(|f| *f.borrow_mut() = Some(rec.clone()));
        FORCED_CONSUMED.set(false);
        SKIP_LOG.with(|l| l.borrow_mut().clear());
        Forced(())
    }

    /// Whether a loop consumed the force of the last [`force_skip`].
    pub fn forced_skip_consumed() -> bool {
        FORCED_CONSUMED.get()
    }

    pub(super) fn take_forced_skip(
        kind: SkipKind,
        user: Address,
        market_id: u64,
        item_id: [u8; 32],
    ) -> Option<u32> {
        FORCED.with(|f| {
            let mut f = f.borrow_mut();
            let hit = f.as_ref().is_some_and(|r| {
                (r.kind, r.user, r.market_id, r.item_id) == (kind, user, market_id, item_id)
            });
            if !hit {
                return None;
            }
            FORCED_CONSUMED.set(true);
            f.take().map(|r| r.spent)
        })
    }

    /// Hooked writes seen since the last [`arm`] while it was armed (up to and including the one
    /// it fired at).
    pub fn hits() -> u64 {
        COUNT.get()
    }

    /// RAII guard of [`arm_read`]: dropping it (unwinding included) disarms the read failpoint.
    #[must_use = "the read failpoint is disarmed when the guard drops"]
    #[derive(Debug)]
    pub struct ArmedRead(());

    impl Drop for ArmedRead {
        fn drop(&mut self) {
            READ_ARMED.set(None);
        }
    }

    /// Arms the READ failpoint on this thread: the `k`-th host read from now on (`k >= 1`) fails
    /// with a storage error (module docs). Resets the read count and the tripped flag, and the skip
    /// log (a read fault must leave it empty).
    pub fn arm_read(k: u64) -> ArmedRead {
        assert!(k >= 1, "fault::arm_read: k counts reads from 1");
        READ_ARMED.set(Some(k));
        READ_COUNT.set(0);
        READ_TRIPPED.set(false);
        SKIP_LOG.with(|l| l.borrow_mut().clear());
        ArmedRead(())
    }

    /// Whether the read failpoint fired since the last [`arm_read`]; clears the flag.
    pub fn take_read_tripped() -> bool {
        READ_TRIPPED.replace(false)
    }

    /// Host reads seen since the last [`arm_read`] while it was armed (up to and including the one
    /// it fired at).
    pub fn read_hits() -> u64 {
        READ_COUNT.get()
    }

    /// Counts one host read; `true` when this is the armed one (and disarms).
    pub(super) fn count_read() -> bool {
        let Some(k) = READ_ARMED.get() else { return false };
        let n = READ_COUNT.get() + 1;
        READ_COUNT.set(n);
        if n == k {
            READ_ARMED.set(None);
            READ_TRIPPED.set(true);
            true
        } else {
            false
        }
    }

    /// Counts one write; `Some(kind)` when this is the armed one (and disarms).
    fn count() -> Option<FaultKind> {
        let (k, kind) = ARMED.get()?;
        let n = COUNT.get() + 1;
        COUNT.set(n);
        if n == k {
            ARMED.set(None);
            TRIPPED.set(true);
            TRIPPED_IN_BATCH.set(BATCH.get());
            TRIPPED_IN_ITEM.set(ITEM.get().or(STEP.get()));
            Some(kind)
        } else {
            None
        }
    }

    pub(super) fn after_write() -> Result<(), PerpError> {
        if let Some(kind) = PENDING.take() {
            return Err(kind.error());
        }
        match count() {
            Some(kind) => Err(kind.error()),
            None => Ok(()),
        }
    }

    pub(super) fn after_write_deferred() {
        if PENDING.get().is_some() {
            return;
        }
        if let Some(kind) = count() {
            PENDING.set(Some(kind));
        }
    }

    pub(super) fn check() -> Result<(), PerpError> {
        match PENDING.take() {
            Some(kind) => Err(kind.error()),
            None => Ok(()),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn fires_once_at_the_kth_write_and_the_guard_disarms() {
            {
                let _g = arm(3, FaultKind::Reject);
                assert!(after_write().is_ok());
                assert!(after_write().is_ok());
                assert!(armed());
                assert_eq!(after_write(), Err(PerpError::Reject(FAULT_REASON.into())));
                assert!(!armed(), "a fired failpoint is disarmed");
                assert!(after_write().is_ok(), "and fires once");
                assert_eq!(hits(), 3);
                assert!(take_tripped());
                assert!(!take_tripped());
            }
            // An un-reached arm is disarmed by the guard.
            {
                let _g = arm(10, FaultKind::Fatal);
                assert!(after_write().is_ok());
            }
            assert!(!armed());
            for _ in 0..20 {
                assert!(after_write().is_ok());
            }
            assert!(!take_tripped());
        }

        #[test]
        fn a_deferred_fault_surfaces_at_the_next_fallible_hook_or_the_check() {
            {
                let _g = arm(1, FaultKind::Fatal);
                after_write_deferred();
                assert!(armed(), "pending");
                assert!(take_tripped());
                assert_eq!(after_write(), Err(PerpError::Fatal(FAULT_REASON.into())));
                assert!(!armed());
                assert!(check().is_ok());
            }
            {
                let _g = arm(2, FaultKind::Reject);
                after_write_deferred();
                after_write_deferred();
                assert_eq!(check(), Err(PerpError::Reject(FAULT_REASON.into())));
                assert!(check().is_ok());
            }
            // The guard drops a still-pending fault.
            {
                let _g = arm(1, FaultKind::Reject);
                after_write_deferred();
            }
            assert!(!armed());
            assert!(check().is_ok());
            // `arm` resets the count.
            let _g = arm(2, FaultKind::Reject);
            assert!(after_write().is_ok());
            let _g2 = arm(2, FaultKind::Reject);
            assert!(after_write().is_ok());
            assert!(after_write().is_err());
        }

        #[test]
        fn a_trip_inside_an_item_is_snapshotted_and_arm_resets_it() {
            {
                let _g = arm(2, FaultKind::Reject);
                assert!(after_write().is_ok());
                note_item(Some(SkipKind::TriggerFire));
                assert!(after_write().is_err());
                note_item(None);
                assert_eq!(tripped_in_item(), Some(SkipKind::TriggerFire));
            }
            // Outside every item.
            {
                let _g = arm(1, FaultKind::Fatal);
                assert_eq!(tripped_in_item(), None, "arm resets the snapshot");
                assert!(after_write().is_err());
                assert_eq!(tripped_in_item(), None);
            }
            // `arm` clears an item left open by a panicking trial.
            note_item(Some(SkipKind::BandExpiry));
            let _g = arm(1, FaultKind::Reject);
            assert!(after_write().is_err());
            assert_eq!(tripped_in_item(), None);
        }

        #[test]
        fn the_read_failpoint_fails_the_kth_read_once_with_a_fatal_storage_error() {
            {
                let _g = arm_read(3);
                assert!(super::super::before_read().is_ok());
                assert!(super::super::before_read().is_ok());
                let e = super::super::before_read().unwrap_err();
                assert!(matches!(e, PerpError::Fatal(_)), "a read error is Fatal: {e:?}");
                assert!(e.to_string().starts_with("Storage Error: "), "{e}");
                assert!(super::super::before_read().is_ok(), "and fires once");
                assert_eq!(read_hits(), 3);
                assert!(take_read_tripped());
                assert!(!take_read_tripped());
            }
            // An un-reached arm is disarmed by its guard; the write failpoint is independent.
            {
                let _g = arm_read(5);
                let _w = arm(1, FaultKind::Reject);
                assert!(super::super::before_read().is_ok());
                assert!(after_write().is_err());
            }
            for _ in 0..10 {
                assert!(super::super::before_read().is_ok());
            }
            assert!(!take_read_tripped());
        }

        fn rec(kind: SkipKind, user: u8, spent: u32) -> SkipRecord {
            SkipRecord {
                kind,
                user: Address::repeat_byte(user),
                market_id: 1,
                item_id: [0; 32],
                spent,
                quarantined: true,
                reason: FAULT_REASON.into(),
                adl_before: 128,
                adl_at_fault: 100,
                deferred_before: false,
                deferred_at_fault: true,
            }
        }

        #[test]
        fn the_skip_log_records_what_the_loop_reported() {
            let _g = arm(1, FaultKind::Reject);
            assert!(take_skip_log().is_empty());
            let r = rec(SkipKind::CrossLiquidation, 3, 2);
            note_skip(&crate::sweep_skip::Skip {
                kind: r.kind,
                user: r.user,
                market_id: r.market_id,
                item_id: r.item_id,
                spent: r.spent,
                quarantined: r.quarantined,
                reason: &r.reason,
                locals: crate::sweep_skip::SkipLocals {
                    adl_before: 128,
                    adl_at_fault: 100,
                    deferred_before: false,
                    deferred_at_fault: true,
                },
            });
            assert_eq!(take_skip_log(), vec![r]);
            assert!(take_skip_log().is_empty(), "taking clears it");
        }

        #[test]
        fn a_forced_skip_fires_once_at_its_item_and_the_guard_clears_it() {
            let r = rec(SkipKind::IsolatedLiquidation, 5, 0);
            {
                let _f = force_skip(&r);
                assert!(!forced_skip_consumed());
                // Another item, another kind: not it.
                assert_eq!(take_forced_skip(SkipKind::IsolatedLiquidation, r.user, 2, [0; 32]), None);
                assert_eq!(take_forced_skip(SkipKind::CrossLiquidation, r.user, 1, [0; 32]), None);
                assert_eq!(
                    take_forced_skip(SkipKind::IsolatedLiquidation, Address::repeat_byte(6), 1, [0; 32]),
                    None
                );
                assert!(!forced_skip_consumed());
                assert_eq!(take_forced_skip(SkipKind::IsolatedLiquidation, r.user, 1, [0; 32]), Some(0));
                assert!(forced_skip_consumed());
                assert_eq!(
                    take_forced_skip(SkipKind::IsolatedLiquidation, r.user, 1, [0; 32]),
                    None,
                    "consumed once"
                );
            }
            // An unconsumed force dies with its guard.
            {
                let _f = force_skip(&rec(SkipKind::TriggerFire, 7, 3));
            }
            assert_eq!(take_forced_skip(SkipKind::TriggerFire, Address::repeat_byte(7), 1, [0; 32]), None);
            // And the public no-op wrapper agrees.
            {
                let _f = force_skip(&rec(SkipKind::BandExpiry, 8, 4));
                assert_eq!(
                    super::super::take_forced_skip(
                        SkipKind::BandExpiry,
                        Address::repeat_byte(8),
                        1,
                        [0; 32]
                    ),
                    Some(4)
                );
            }
        }
    }
}
