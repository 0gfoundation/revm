//! Engine-level error type.
//!
//! Mirrors the two `PrecompileError` shapes the perp code actually uses: a clean,
//! user-attributable reject (surfaced as an ABI-encoded revert by the precompile shell)
//! and a fatal error (a node fault or an accounting failure: the transaction is discarded, never
//! reverted). The shell converts via its `From<PerpError> for PrecompileError` impl, so engine code
//! keeps using plain `?`.
//!
//! # Which is which (T4)
//!
//! The split is DETERMINISM, not severity. A `Reject` must be a function of the transaction and the
//! state alone — identical on every node running the same code — because the engine may act on it:
//! the call shell turns it into a revert, a batch into a per-item `Rejected` (write-clean) or a
//! whole-transaction revert (after a write), and a system-tx sweep into a skipped item. A `Fatal` is
//! anything a node may see that another does not — a storage-layer read error (`host::db_err`) — or
//! a state that must not be continued from; it is caught NOWHERE, so every handler that acts on an
//! engine error acts on `Reject` alone.

/// PerpDEX engine error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PerpError {
    /// Clean reject: invalid input, insufficient funds, business-rule violation — and every engine
    /// fault that is a property of the STATE: an `[INVARIANT] `-prefixed bug, an arithmetic guard,
    /// a blob that read fine but does not decode (`msgpack decode error`).
    /// Becomes a REVERT with an `Error(string)` payload at the precompile boundary.
    ///
    /// ⚠️ **The text is consensus data.** A system-tx sweep that skips a faulted item publishes the
    /// item's `Reject` text in its skip event, i.e. in the receipts root. So the message must be a
    /// deterministic function of the transaction and the state: never format a std hash collection
    /// (`HashMap` / `HashSet` iteration order is per-process), a pointer, a timing, or any other
    /// node-local value into it.
    Reject(String),
    /// Fatal: a storage-layer failure (T4 P0: `host::db_err`, a node fault another node need not
    /// share) or an accounting failure that makes the state unsafe to continue from. Propagates as
    /// a halt-class error, never a revert: the call shell rolls the call back and the handler
    /// discards the whole transaction. NEVER caught — not by a batch item, not by a sweep item, not
    /// by a best-effort housekeeping step.
    Fatal(String),
    /// Call-shell error: the selector's flat gas exceeds the provided gas limit.
    OutOfGas,
    /// Call-shell error: a state-mutating selector was invoked in a static context.
    StaticRestrictionViolation,
    /// Call-shell error: missing/unknown selector or malformed stateful-call input.
    StatefulInvalidInput,
}

impl core::fmt::Display for PerpError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            PerpError::Reject(m) => f.write_str(m),
            PerpError::Fatal(m) => f.write_str(m),
            PerpError::OutOfGas => f.write_str("out of gas"),
            PerpError::StaticRestrictionViolation => f.write_str("static restriction violated"),
            PerpError::StatefulInvalidInput => f.write_str("invalid stateful-call input"),
        }
    }
}

impl std::error::Error for PerpError {}

/// Convenience constructor for clean rejects (same call shape as the old `perp_err`).
pub fn perp_err(msg: impl Into<String>) -> PerpError {
    PerpError::Reject(msg.into())
}

/// Invariant violation: a condition that should be impossible under correct system
/// operation — indicates a bug in the matching engine or state management. Still a
/// reject at the boundary; tests treat the `[INVARIANT]` prefix as a hard failure.
pub fn perp_invariant_err(msg: impl Into<String>) -> PerpError {
    PerpError::Reject(format!("[INVARIANT] {}", msg.into()))
}

/// Fatal invariant violation (accounting failure): discards the transaction instead of reverting.
/// A new producer is a review point — `perp-engine`'s `fatal_scan` test allowlists every one.
pub fn perp_fatal_invariant_err(msg: impl Into<String>) -> PerpError {
    PerpError::Fatal(format!("[INVARIANT] {}", msg.into()))
}
