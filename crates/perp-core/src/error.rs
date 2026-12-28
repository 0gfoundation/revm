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
//!
//! # The two `Reject` sub-kinds (T2)
//!
//! A `Reject` is one variant; two of its kinds are tagged by a PREFIX of the text, never by a new
//! enum variant, so every handler that acts on a `Reject` treats them like any other refusal:
//!
//! - `[INVARIANT] ` ([`perp_invariant_err`]): a condition that is impossible under correct operation
//!   — a bug;
//! - `arithmetic overflow (` ([`perp_overflow`], [`OVERFLOW_REJECT_PREFIX`]): a checked result did
//!   not fit its type (owner rule 2026-11-24: an overflow fails only its own transaction — a clean
//!   revert, never a halt, never a wrap). The text names the site:
//!   `arithmetic overflow (<module or selector>: <quantity>)`.
//!
//! Both are consensus data like every `Reject` text: either can land in a `SweepItemSkipped.reason`
//! or an `IndexPriceStepSkipped.reason`. Only a `Fatal` is node-local (T4 P0), and no overflow is
//! ever `Fatal`.

/// PerpDEX engine error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PerpError {
    /// Clean reject: invalid input, insufficient funds, business-rule violation — and every engine
    /// fault that is a property of the STATE: an `[INVARIANT] `-prefixed bug, an arithmetic
    /// overflow (`arithmetic overflow (<site>)`, [`perp_overflow`]), a blob that read fine but does
    /// not decode (`msgpack decode error`). See the module docs for the two prefix sub-kinds.
    /// Becomes a REVERT with an `Error(string)` payload at the precompile boundary.
    ///
    /// ⚠️ **The text is consensus data.** A system-tx sweep that skips a faulted item, and a price
    /// batch that skips a faulted step, publish the `Reject` text in the skip's event, i.e. in the
    /// receipts root. So the message must be a deterministic function of the transaction and the
    /// state: never format a std hash collection (`HashMap` / `HashSet` iteration order is
    /// per-process), a pointer, a timing, or any other node-local value into it.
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

impl PerpError {
    /// An arithmetic-overflow reject ([`perp_overflow`]): a `Reject` whose text starts with
    /// [`OVERFLOW_REJECT_PREFIX`].
    pub fn is_overflow(&self) -> bool {
        matches!(self, PerpError::Reject(m) if m.starts_with(OVERFLOW_REJECT_PREFIX))
    }

    /// An `[INVARIANT] ` reject ([`perp_invariant_err`]): a bug, not a refusal.
    pub fn is_invariant(&self) -> bool {
        matches!(self, PerpError::Reject(m) if m.starts_with("[INVARIANT] "))
    }
}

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

/// Prefix of every arithmetic-overflow reject (owner rule 2026-11-24, T2 decision 1): the text is
/// `arithmetic overflow (<site>)`. [`PerpError::is_overflow`] tests it; the batch layer maps it to
/// `PerpBatchReason::ArithmeticGuard`.
pub const OVERFLOW_REJECT_PREFIX: &str = "arithmetic overflow (";

/// An arithmetic result did not fit its type, so THIS call fails with a clean revert that names
/// `site` — `arithmetic overflow (<site>)`, where `site` is `<module or selector>: <quantity>`
/// (`"settlement: realized PnL"`, `"placeOrder: total buy qty"`), with no trailing "overflow".
///
/// A [`PerpError::Reject`] SUB-KIND, tagged by [`OVERFLOW_REJECT_PREFIX`]:
/// - never `[INVARIANT] `, never `Fatal`, never a new enum variant;
/// - so every Reject-only catch treats it as the item's own refusal: the maker `trial!`, T4's
///   sweep / trigger-fire / expiry arms, the batch per-item arm and the fire's write-clean arm.
///
/// Consensus data: it can land in `SweepItemSkipped.reason`. So `site` must be a literal, or built
/// from deterministic values only. Never `{:?}` of a hash collection.
#[cold]
#[inline(never)]
pub fn perp_overflow(site: impl core::fmt::Display) -> PerpError {
    PerpError::Reject(format!("{OVERFLOW_REJECT_PREFIX}{site})"))
}

/// Fatal invariant violation (accounting failure): discards the transaction instead of reverting.
/// A new producer is a review point — `perp-engine`'s `fatal_scan` test allowlists every one.
pub fn perp_fatal_invariant_err(msg: impl Into<String>) -> PerpError {
    PerpError::Fatal(format!("[INVARIANT] {}", msg.into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn perp_overflow_is_a_named_reject_sub_kind() {
        let e = perp_overflow("x: y");
        assert_eq!(e, PerpError::Reject("arithmetic overflow (x: y)".into()));
        assert!(e.is_overflow());
        assert_eq!(e.to_string(), "arithmetic overflow (x: y)");
        // Built from deterministic format arguments, the same text.
        let label = "buy";
        assert_eq!(
            perp_overflow(format_args!("placeOrder: total {label} qty")),
            PerpError::Reject("arithmetic overflow (placeOrder: total buy qty)".into())
        );
    }

    #[test]
    fn only_the_prefix_makes_an_overflow() {
        // A legacy text that merely ENDS in "overflow" is not the sub-kind.
        assert!(!perp_err("a overflow").is_overflow());
        assert!(!perp_invariant_err("b").is_overflow());
        // An invariant that mentions an overflow keeps the invariant kind.
        assert!(!perp_invariant_err("arithmetic overflow (c)").is_overflow());
        assert!(!PerpError::OutOfGas.is_overflow());
        // The two sub-kinds exclude each other.
        assert!(perp_invariant_err("b").is_invariant());
        assert!(!perp_overflow("a: b").is_invariant() && !perp_err("b").is_invariant());
        // (A `Fatal` is never an overflow either: pinned in perp-engine's relabel test, so this
        // file's producer count stays at its `fatal_scan` allowance.)
    }
}
