//! The engine⇄host seam.
//!
//! Everything the matching engine needs from its execution environment is behind
//! [`PerpHost`]: the typed live store, the byte-tier off-trie overlay with committed
//! fall-through, event emission, the block timestamp, a read of an account's code kind (the
//! custody-vault checks of `initVault` / `proposeVaultChange`), scoped checkpoints (the call
//! shell's undo backstop and the liquidation sweep's per-candidate scope) that roll back perp
//! writes on both tiers and logs, and the write witnesses. The engine moves no tokens: custody
//! lives in the PerpDexVault contract.
//!
//! Two host implementations ship here:
//!
//! - a **blanket impl for every `CTX: ContextTr`** (the revm context) — engine entry
//!   points keep their historical `(input, caller, &mut ctx)` call shape, so the
//!   precompile shell, the engine tests (against a real `Journal`), and the bench
//!   harness need no adapter;
//! - [`InMemoryHost`] — a self-contained host (typed store + byte overlay + committed
//!   map + log sink) for standalone use and perf benches, mirroring reth's
//!   `canonical_perp` cold-read shape. It rolls back like the journal does
//!   ([`MemCheckpoint`], [`InMemoryHost::commit_tx`], [`InMemoryHost::discard_tx`]).

use std::sync::Arc;

use context_interface::{
    journaled_state::{JournalCheckpoint, PerpBlob, PerpByteOverlay, PerpDelta},
    Block, Cfg, ContextTr, JournalTr,
};
use perp_core::{error::PerpError, fork::PerpFork, typed_store::TypedPerpStore};
use primitives::{Address, Log, B256};

/// What an address holds as code, as [`PerpHost::code_kind`] reports it — the custody vault's
/// "is it a contract, and is that code final" check (spec Q3).
///
/// # Assumptions
///
/// * **Cancun or later (EIP-6780).** "Code present between transactions is final" holds only
///   while SELFDESTRUCT deletes nothing but same-transaction creations; before Cancun it deletes
///   any contract, and [`Self::Contract`] would not mean final. The old stack's genesis has
///   `cancunTime` 0, and the new chain enables Cancun from genesis too.
/// * **The EVM journal is finalized per transaction**, as in production (the block executor runs
///   `transact` = `transact_one` + `finalize` for every transaction, so the journal's
///   `transaction_id` is always 0 and every account is loaded afresh in each transaction). In a
///   long-lived journal advanced with `commit_tx` only (`transaction_id` > 0, as some tests run
///   it), an account that already existed in the DATABASE (a pre-funded CREATE2 address, say)
///   keeps `transaction_id` 0 from its database load; created in that transaction, it loses its
///   `CreatedLocal` mark on its next load in the same transaction (the differing id reads as a
///   cold load) and reads as [`Self::Contract`]. revm's own EIP-6780 SELFDESTRUCT reads the same
///   mark and diverges the same way in that mode (it would no longer delete the account), so this
///   check adds no divergence of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodeKind {
    /// No code: an EOA, or an address nothing was ever deployed to.
    Empty,
    /// An EIP-7702 delegation designator (`0xef0100 ‖ address`, 23 bytes): an EOA whose
    /// delegation its key can change at any time — never a contract, whatever it delegates to.
    Eip7702Delegation,
    /// Any other code: a deployed contract, created in an EARLIER transaction. Its code is final:
    /// since Cancun (EIP-6780) SELFDESTRUCT deletes only an account created in the same
    /// transaction, and EIP-7702 never delegates an account that holds code.
    Contract,
    /// An account CREATED in the current transaction (revm's `CreatedLocal`), whatever it holds
    /// now — a contract mid-construction holds nothing yet. Its code is NOT final: EIP-6780 still
    /// lets a SELFDESTRUCT later in this same transaction delete it, after which CREATE2 can put
    /// any other code at the same address. From the next transaction on it reads as
    /// [`Self::Contract`] (or [`Self::Empty`]).
    CreatedThisTx,
}

/// The first three bytes of an EIP-7702 delegation designator (`0xef01` magic + version `0x00`).
pub const EIP7702_DESIGNATOR_PREFIX: [u8; 3] = [0xef, 0x01, 0x00];

impl CodeKind {
    /// The kind of an account: [`Self::CreatedThisTx`] if it was created in the current
    /// transaction — first, whatever its code — otherwise [`Self::classify`] of its original code
    /// bytes. The one classification both hosts use.
    pub fn of(code: &[u8], created_this_tx: bool) -> Self {
        if created_this_tx {
            CodeKind::CreatedThisTx
        } else {
            Self::classify(code)
        }
    }

    /// Classifies raw (original) code bytes alone: empty, a 7702 designator (any code starting
    /// `0xef0100`, whatever its length — only a designator may, since EIP-3541 refuses new code
    /// starting `0xef`), or a contract.
    pub fn classify(code: &[u8]) -> Self {
        if code.is_empty() {
            CodeKind::Empty
        } else if code.starts_with(&EIP7702_DESIGNATOR_PREFIX) {
            CodeKind::Eip7702Delegation
        } else {
            CodeKind::Contract
        }
    }
}

/// Host services required by the PerpDEX matching engine.
///
/// Engine functions are generic over `H: PerpHost`; parameter names keep the historical
/// `context` so the engine body reads unchanged.
pub trait PerpHost {
    /// Opaque token of a scoped checkpoint ([`Self::checkpoint`]).
    type Checkpoint;

    /// The strongly-typed live store for hot namespaces (installed lazily on first touch).
    fn live(&mut self) -> &mut TypedPerpStore;

    /// Byte-tier off-trie read: in-block overlay first, then the committed cross-block
    /// store. Empty bytes = absent.
    fn perp_load(&mut self, key: B256) -> Result<Vec<u8>, PerpError>;

    /// Byte-tier off-trie write into the in-block overlay. Empty bytes = delete.
    fn perp_store(&mut self, key: B256, value: Vec<u8>);

    /// Byte-tier STICKY write: [`Self::perp_store`], except that the write survives every
    /// rollback inside the current transaction and is lost only with the whole transaction — the
    /// signed-call replay guard (its `seen` markers and the seen log that indexes them:
    /// `storage::mark_signature_seen` / `gc_seen_buckets`), so a rejected signed call keeps its
    /// signature burned.
    ///
    /// REQUIRED, with no default: a silent non-sticky default on some host would make a rejected
    /// signature replayable once failed calls are rolled back.
    fn perp_store_sticky(&mut self, key: B256, value: Vec<u8>);

    /// Cross-block cold read of an already-decoded blob (skips deserialization when the
    /// committed store holds the decoded `Arc`). `None` → fall back to [`Self::perp_load`].
    ///
    /// CONTRACT: a key with any in-block overlay write must return `None` — the committed
    /// store is stale for that key within this block, and only the byte path
    /// ([`Self::perp_load`]) sees the overlay value. (The journal impl enforces this.)
    fn perp_load_arc(&mut self, key: B256) -> Result<Option<Arc<PerpBlob>>, PerpError>;

    /// Emits an engine event (EVM log at the precompile boundary).
    fn log(&mut self, log: Log);

    /// Current block timestamp (seconds).
    fn timestamp(&self) -> u64;

    /// The EVM chain id of THIS deployment.
    ///
    /// Read for two purposes: it selects the fork schedule ([`Self::fork`]), and it goes into every
    /// signed-call message so a signature is bound to the chain it was signed for. Without it a payload valid on one deployment is
    /// byte-identically valid on every other — see `trading::signed_message_header`.
    fn chain_id(&self) -> u64;

    /// The version of the rules in force in this block. Every call of a block and its block-end
    /// commitment see one timestamp, hence one version.
    ///
    /// Gate a change of result with `if context.fork().is_active(PerpFork::X) { new } else { old }`.
    #[inline]
    fn fork(&self) -> PerpFork {
        crate::fork::active(self.chain_id(), self.timestamp())
    }

    /// The kind of code `addr` holds (spec Q3): read for exactly one purpose, the check of
    /// `initVault` / `proposeVaultChange` that the (new) vault is a contract, not an
    /// EIP-7702-delegated EOA, and not created in the current transaction (whose code a
    /// same-transaction SELFDESTRUCT could still delete — [`CodeKind::CreatedThisTx`]), and its
    /// re-read by `executeVaultChange` (defence in depth). A host READ — it passes the read
    /// failpoint, and a storage error is `Fatal` like every other read. Writes nothing (the
    /// blanket host's account warm mark is EVM-journal state, reverted with the frame).
    ///
    /// Relies on Cancun (EIP-6780) semantics and, for [`CodeKind::CreatedThisTx`] on the blanket
    /// host, on a journal finalized per transaction — see [`CodeKind`]'s assumptions.
    fn code_kind(&mut self, addr: Address) -> Result<CodeKind, PerpError>;

    /// Opens a scoped checkpoint. Reverting to it ([`Self::checkpoint_revert`]) undoes every perp
    /// write made since on BOTH tiers (typed store and byte overlay, sticky writes re-applied),
    /// truncates the logs, and — for the blanket host — reverts the EVM journal (warmed
    /// accounts).
    ///
    /// Used by the call shell (its own savepoint, the undo backstop of every failed call) and the
    /// liquidation sweep (one per candidate; a no-write candidate is reverted, a no-op for perp
    /// state by construction). Checkpoints nest; each must be closed by exactly one
    /// commit/revert, innermost first.
    fn checkpoint(&mut self) -> Self::Checkpoint;
    /// Closes the innermost checkpoint, keeping its changes (an enclosing revert still undoes
    /// them).
    fn checkpoint_commit(&mut self);
    /// Reverts to `cp` and closes it.
    fn checkpoint_revert(&mut self, cp: Self::Checkpoint);

    /// Count of perp writes (typed store + byte overlay) over the host's (journal's) life — the
    /// write witness the call shell and the batch driver diff. Rollbacks never decrement it, and
    /// sticky writes a rollback re-applies are not counted again. Monotonic except across a batch
    /// working-set detach (its flush, or a rollback past its attach): diff it only within one
    /// batch item, or across a whole call sampled before any revert.
    fn perp_write_count(&self) -> u64;

    /// Monotonic count of the sticky writes ([`Self::perp_store_sticky`]) among
    /// [`Self::perp_write_count`]'s. REQUIRED, like `perp_store_sticky`.
    fn perp_sticky_write_count(&self) -> u64;

    /// Total length of the current transaction's perp undo logs (byte overlay + typed store): a
    /// revert to a checkpoint opened at this length is a no-op for perp state. Asserts and perf
    /// stats only.
    fn perp_undo_len(&self) -> usize;

    /// Call-frame depth of the current execution, read once by the entry shell BEFORE it opens
    /// its own checkpoint: 1 for a transaction's own call (0 when a test invokes the entry
    /// directly), deeper for a call a contract makes. The shell refuses a signed selector from a
    /// contract, and every call from a contract when [`Self::call_target`] is unknown.
    fn call_depth(&self) -> usize;

    /// The current call's `target_address` as the EVM handler recorded it, read once by the entry
    /// shell with [`Self::call_depth`]: [`crate::PERP_DEX_ADDRESS`] for a direct call (CALL /
    /// STATICCALL), the calling contract for a DELEGATECALL / CALLCODE into the engine's code —
    /// which the shell refuses. `None` = this host cannot tell; the shell then falls back to
    /// EOA-direct only (refuses any call from a contract). Default: `None`.
    fn call_target(&self) -> Option<Address> {
        None
    }
}

// ── Blanket host: any revm context ────────────────────────────────────────────

/// Maps a journal/database error into [`PerpError::Fatal`] — never a revert (T4 P0).
///
/// A storage-layer failure is a NODE fault (an unreadable trie or perp-store page, an I/O error),
/// not a property of the transaction: another node running the same code on the same state reads
/// the value. Surfaced as a `Reject` it would become a clean revert — or, inside a system-tx sweep
/// or a batch, a skipped item or a per-item `Rejected` — on this node only, and the receipts and
/// state would fork. As `Fatal` it is what revm's own `EVMError::Database` is: the handler discards
/// the whole transaction and the node fails the block, the same on every node that cannot read.
///
/// What stays a `Reject`: a blob that READ fine but does not decode (`msgpack decode error`). That
/// is a property of the state, identical on every node, so it is deterministic. The reason text
/// keeps the historical `Storage Error: …` prefix.
pub(crate) fn db_err<E: core::fmt::Debug>(e: E) -> PerpError {
    PerpError::Fatal(format!("Storage Error: {e:?}"))
}

impl<CTX: ContextTr> PerpHost for CTX {
    type Checkpoint = JournalCheckpoint;

    fn live(&mut self) -> &mut TypedPerpStore {
        let journal = self.journal_mut();
        if journal.perp_live_get_mut().is_none() {
            journal.perp_live_init(std::boxed::Box::new(TypedPerpStore::default()));
        }
        journal
            .perp_live_get_mut()
            .expect("perp live store just initialized")
            .as_any_mut()
            .downcast_mut::<TypedPerpStore>()
            .expect("perp live store is TypedPerpStore")
    }

    fn perp_load(&mut self, key: B256) -> Result<Vec<u8>, PerpError> {
        crate::fault::before_read()?;
        self.journal_mut().perp_load(key).map_err(db_err)
    }

    fn perp_store(&mut self, key: B256, value: Vec<u8>) {
        self.journal_mut().perp_store(key, value);
    }

    fn perp_store_sticky(&mut self, key: B256, value: Vec<u8>) {
        self.journal_mut().perp_store_sticky(key, value);
    }

    fn perp_load_arc(&mut self, key: B256) -> Result<Option<Arc<PerpBlob>>, PerpError> {
        crate::fault::before_read()?;
        self.journal_mut().perp_load_arc(key).map_err(db_err)
    }

    fn log(&mut self, log: Log) {
        crate::events::observe_log_for_group_invariant(&log);
        self.journal_mut().log(log);
    }

    fn timestamp(&self) -> u64 {
        self.block().timestamp().saturating_to()
    }

    fn chain_id(&self) -> u64 {
        self.cfg().chain_id()
    }

    fn code_kind(&mut self, addr: Address) -> Result<CodeKind, PerpError> {
        crate::fault::before_read()?;
        // Loads (warms) the account and its code in the EVM journal — never touches it, so
        // nothing reaches the state. `CreatedLocal` is set by this transaction's CREATE / CREATE2
        // (unset again if that frame reverted) and cleared on the account's first load in a later
        // transaction — exact with a journal finalized per transaction (production); in a
        // `commit_tx`-only journal a pre-existing database account can lose it early (see
        // `CodeKind`'s assumptions). The ORIGINAL bytes: a 7702 account reads as its 23-byte
        // designator (`load_account_code` always fills `code`; none would read as empty).
        let account = self.journal_mut().load_account_code(addr).map_err(db_err)?.data;
        let code = account.info.code.as_ref().map_or(&[][..], |c| c.original_byte_slice());
        Ok(CodeKind::of(code, account.is_created_locally()))
    }

    fn checkpoint(&mut self) -> JournalCheckpoint {
        self.journal_mut().checkpoint()
    }

    fn checkpoint_commit(&mut self) {
        self.journal_mut().checkpoint_commit();
    }

    fn checkpoint_revert(&mut self, cp: JournalCheckpoint) {
        self.journal_mut().checkpoint_revert(cp);
    }

    fn perp_write_count(&self) -> u64 {
        JournalTr::perp_write_count(self.journal_ref())
    }

    fn perp_sticky_write_count(&self) -> u64 {
        JournalTr::perp_sticky_write_count(self.journal_ref())
    }

    fn perp_undo_len(&self) -> usize {
        JournalTr::perp_undo_len(self.journal_ref())
    }

    fn call_depth(&self) -> usize {
        self.journal_ref().depth()
    }

    fn call_target(&self) -> Option<Address> {
        self.journal_ref().precompile_call_target()
    }
}

// ── In-memory host ────────────────────────────────────────────────────────────

/// Self-contained [`PerpHost`]: typed live store + byte overlay + committed cross-block
/// map (bytes + decoded-Arc, mirroring reth's `canonical_perp`) + log sink. Intended for
/// standalone engine use and perf benches; block boundaries are driven explicitly via
/// [`InMemoryHost::end_block`], transaction boundaries via [`InMemoryHost::commit_tx`] /
/// [`InMemoryHost::discard_tx`].
///
/// It rolls back like the journal: [`PerpHost::checkpoint`] returns a [`MemCheckpoint`] and a
/// revert undoes the perp writes on both tiers and the logs made since.
/// One perp call is one transaction on chain, so a driver calls [`Self::commit_tx`] after every
/// call; without it the undo logs only grow until [`Self::end_block`] (correct, just memory).
///
/// ⚠️ The fields are public for drivers and tests, but mutating `logs`, `overlay` or `live`
/// directly bypasses the undo logs: do it only at a transaction boundary (right after
/// [`Self::commit_tx`] or on a fresh host), never while a checkpoint is open, and never shrink
/// `logs` below the current transaction's start.
#[derive(Debug, Default, Clone)]
pub struct InMemoryHost {
    /// Hot typed state (what the journal would hold on-chain).
    pub live: TypedPerpStore,
    /// In-block byte overlay for cold namespaces (the journal's own overlay type, so both roll
    /// back identically).
    pub overlay: PerpByteOverlay,
    /// Committed cross-block store: canonical bytes + optional decoded Arc.
    pub committed: std::collections::HashMap<B256, (Vec<u8>, Option<Arc<PerpBlob>>)>,
    /// The code each address holds, as [`PerpHost::code_kind`] classifies it (absent = no code).
    /// Set by drivers and tests ([`Self::set_code`], [`Self::create_in_tx`]) — the engine never
    /// writes code, so this has no undo log.
    pub code: std::collections::HashMap<Address, primitives::Bytes>,
    /// The addresses [`Self::create_in_tx`] created in the CURRENT transaction (revm's
    /// `CreatedLocal`): [`PerpHost::code_kind`] reads them as [`CodeKind::CreatedThisTx`]. Emptied
    /// at every transaction boundary ([`Self::commit_tx`] keeps their code, [`Self::discard_tx`]
    /// removes it).
    pub created_this_tx: std::collections::HashSet<Address>,
    /// Emitted events.
    pub logs: Vec<Log>,
    /// Block timestamp returned by [`PerpHost::timestamp`].
    pub now: u64,
    /// Chain id returned by [`PerpHost::chain_id`] — the domain a signed message is bound to.
    pub chain_id: u64,
    /// `logs.len()` at the last transaction boundary — what [`Self::discard_tx`] truncates to.
    tx_log_start: usize,
}

/// [`InMemoryHost`]'s checkpoint token: the length of each of its undo logs (and of the log
/// stream) when the checkpoint was opened.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemCheckpoint {
    /// `logs.len()`.
    pub logs: usize,
    /// The byte overlay's undo position.
    pub overlay_undo: usize,
    /// The typed store's savepoint.
    pub live_undo: usize,
}

impl InMemoryHost {
    /// Fresh host with the given block timestamp.
    pub fn new(now: u64) -> Self {
        Self { now, ..Self::default() }
    }

    /// Sets the chain id this host reports — the domain every signed message is bound to.
    /// Defaults to 0, which is honest for a host that is not standing in for any chain.
    pub fn with_chain_id(mut self, chain_id: u64) -> Self {
        self.chain_id = chain_id;
        self
    }

    /// Sets the code `addr` holds (empty bytes = no code) — what [`PerpHost::code_kind`] reads.
    /// A test/driver setup at a transaction boundary, like a contract deployed in an earlier
    /// transaction (it clears a [`Self::create_in_tx`] mark).
    pub fn set_code(&mut self, addr: Address, code: impl Into<primitives::Bytes>) {
        let code = code.into();
        self.created_this_tx.remove(&addr);
        if code.is_empty() {
            self.code.remove(&addr);
        } else {
            self.code.insert(addr, code);
        }
    }

    /// CREATEs `addr` with `code` INSIDE the current transaction, as a factory contract would
    /// before calling the engine in the same transaction: until the transaction ends,
    /// [`PerpHost::code_kind`] reads it as [`CodeKind::CreatedThisTx`]. [`Self::commit_tx`] keeps
    /// the code (from then on a [`CodeKind::Contract`]); [`Self::discard_tx`] undoes the creation.
    ///
    /// # Panics
    ///
    /// If `addr` already holds code — a CREATE collision.
    pub fn create_in_tx(&mut self, addr: Address, code: impl Into<primitives::Bytes>) {
        assert!(!self.code.contains_key(&addr), "CREATE collision at {addr}");
        let code = code.into();
        if !code.is_empty() {
            self.code.insert(addr, code);
        }
        self.created_this_tx.insert(addr);
    }

    /// Transaction boundary, like the journal's `commit_tx`: keeps every value and releases the
    /// undo logs (byte overlay, typed store); the next transaction's logs start here. One perp call
    /// is one transaction on chain, so a driver calls this after every call.
    ///
    /// The perf drivers (`hl_replay`, `cross_bench`) call it inside their timed regions: releasing
    /// the snapshotted pre-images is work the undo log moved from write time to the tx end.
    #[inline]
    pub fn commit_tx(&mut self) {
        self.overlay.release_tx();
        self.live.release_tx();
        self.tx_log_start = self.logs.len();
        if !self.created_this_tx.is_empty() {
            self.created_this_tx.clear();
        }
    }

    /// Discards the current transaction, like the journal's `discard_tx`: every perp write since
    /// the last [`Self::commit_tx`] is undone (sticky writes included — only a discarded
    /// transaction loses the signed-call replay burn), the transaction's logs are dropped, and its
    /// [`Self::create_in_tx`] creations are undone. Idempotent.
    pub fn discard_tx(&mut self) {
        self.overlay.discard_tx();
        self.live.rollback_to(0);
        self.live.release_tx();
        self.logs.truncate(self.tx_log_start);
        self.tx_log_start = self.logs.len();
        for addr in self.created_this_tx.drain() {
            self.code.remove(&addr);
        }
    }

    /// Ends the simulated block: closes the open transaction ([`Self::commit_tx`]), harvests the
    /// net perp delta (typed-store dirty set + byte overlay), merges it into the committed store,
    /// and resets the live store — the same lifecycle the block executor drives on-chain. Returns
    /// the delta so the caller can fold it into a chained commitment
    /// (`perp_core::compute_block_commitment`).
    pub fn end_block(&mut self) -> PerpDelta {
        use context_interface::journaled_state::PerpStore;
        self.commit_tx();
        let mut delta = PerpStore::take_delta(&mut self.live);
        for (k, e) in self.overlay.take_delta() {
            delta.insert(k, e);
        }
        for (k, e) in &delta {
            if e.bytes.is_empty() {
                self.committed.remove(k);
            } else {
                self.committed.insert(*k, (e.bytes.clone(), e.decoded.clone()));
            }
        }
        self.live = TypedPerpStore::default();
        delta
    }
}

impl PerpHost for InMemoryHost {
    type Checkpoint = MemCheckpoint;

    fn live(&mut self) -> &mut TypedPerpStore {
        &mut self.live
    }

    fn perp_load(&mut self, key: B256) -> Result<Vec<u8>, PerpError> {
        crate::fault::before_read()?;
        if let Some(v) = self.overlay.get(&key) {
            return Ok(v.to_vec());
        }
        Ok(self.committed.get(&key).map(|(b, _)| b.clone()).unwrap_or_default())
    }

    fn perp_store(&mut self, key: B256, value: Vec<u8>) {
        self.overlay.store(key, value);
    }

    fn perp_store_sticky(&mut self, key: B256, value: Vec<u8>) {
        self.overlay.store_sticky(key, value);
    }

    fn perp_load_arc(&mut self, key: B256) -> Result<Option<Arc<PerpBlob>>, PerpError> {
        crate::fault::before_read()?;
        // Overlay precedence (trait contract): an in-block write makes the committed
        // decoded Arc stale for this key — the byte path serves the overlay value.
        if self.overlay.contains(&key) {
            return Ok(None);
        }
        Ok(self.committed.get(&key).and_then(|(_, d)| d.clone()))
    }

    fn log(&mut self, log: Log) {
        crate::events::observe_log_for_group_invariant(&log);
        self.logs.push(log);
    }

    fn timestamp(&self) -> u64 {
        self.now
    }

    fn chain_id(&self) -> u64 {
        self.chain_id
    }

    fn code_kind(&mut self, addr: Address) -> Result<CodeKind, PerpError> {
        crate::fault::before_read()?;
        let code = self.code.get(&addr).map_or(&[][..], |c| &c[..]);
        Ok(CodeKind::of(code, self.created_this_tx.contains(&addr)))
    }

    fn checkpoint(&mut self) -> MemCheckpoint {
        MemCheckpoint {
            logs: self.logs.len(),
            overlay_undo: self.overlay.undo_len(),
            live_undo: self.live.savepoint(),
        }
    }

    fn checkpoint_commit(&mut self) {}

    fn checkpoint_revert(&mut self, cp: MemCheckpoint) {
        self.logs.truncate(cp.logs);
        // Undo, then re-apply the sticky writes made since `cp` (the replay burn survives).
        self.overlay.rollback_to(cp.overlay_undo);
        self.live.rollback_to(cp.live_undo);
    }

    fn perp_write_count(&self) -> u64 {
        use context_interface::journaled_state::PerpStore;
        self.overlay.write_count() + self.live.write_count()
    }

    fn perp_sticky_write_count(&self) -> u64 {
        self.overlay.sticky_write_count()
    }

    fn perp_undo_len(&self) -> usize {
        self.overlay.undo_len() + self.live.undo_len()
    }

    fn call_depth(&self) -> usize {
        // Standalone host: always a top-level call (the depth gate never fires).
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// T4 P0: a storage-layer error is `Fatal` — the handler discards the transaction — and keeps
    /// the historical `Storage Error: ` reason text. A `Reject` here would be a revert, a skipped
    /// sweep item or a per-item batch `Rejected` on the one node that could not read.
    #[test]
    fn a_database_error_is_fatal() {
        let e = db_err("x");
        assert!(matches!(e, PerpError::Fatal(_)), "a database error must be Fatal, got {e:?}");
        assert_eq!(e.to_string(), "Storage Error: \"x\"");
    }

    /// Q3: the one classification both hosts use — empty, a 7702 designator (any code starting
    /// `0xef0100`), any other code a contract.
    #[test]
    fn code_kind_classifies_empty_designator_and_contract() {
        assert_eq!(CodeKind::classify(&[]), CodeKind::Empty);
        let mut designator = vec![0xef, 0x01, 0x00];
        designator.extend_from_slice(&[0x42; 20]);
        assert_eq!(designator.len(), 23);
        assert_eq!(CodeKind::classify(&designator), CodeKind::Eip7702Delegation);
        assert_eq!(CodeKind::classify(&[0xef, 0x01, 0x00]), CodeKind::Eip7702Delegation);
        // `0xef01` with another version byte is not a designator this engine knows: a contract
        // (unreachable on chain — EIP-3541 refuses any new code starting `0xef`).
        assert_eq!(CodeKind::classify(&[0xef, 0x01, 0x01]), CodeKind::Contract);
        assert_eq!(CodeKind::classify(&[0x60, 0x00]), CodeKind::Contract);
        assert_eq!(CodeKind::classify(&[0x00]), CodeKind::Contract);

        let a = Address::repeat_byte(0x11);
        let mut h = InMemoryHost::new(0);
        assert_eq!(h.code_kind(a).unwrap(), CodeKind::Empty);
        h.set_code(a, designator.clone());
        assert_eq!(h.code_kind(a).unwrap(), CodeKind::Eip7702Delegation);
        h.set_code(a, vec![0x60, 0x00]);
        assert_eq!(h.code_kind(a).unwrap(), CodeKind::Contract);
        h.set_code(a, Vec::<u8>::new());
        assert_eq!(h.code_kind(a).unwrap(), CodeKind::Empty);
    }

    /// Q3 (EIP-6780): an account created in the current transaction is `CreatedThisTx` whatever
    /// its code — mid-construction it holds none — and only that transaction's end makes it a
    /// `Contract` (kept) or nothing (discarded). `set_code` is a deployment at a boundary.
    #[test]
    fn code_kind_reads_a_creation_of_this_transaction_until_the_transaction_ends() {
        for code in [&[][..], &[0x60, 0x00][..], &[0xef, 0x01, 0x00][..]] {
            assert_eq!(CodeKind::of(code, true), CodeKind::CreatedThisTx);
            assert_eq!(CodeKind::of(code, false), CodeKind::classify(code));
        }

        let (a, b, c) =
            (Address::repeat_byte(0x11), Address::repeat_byte(0x22), Address::repeat_byte(0x33));
        let mut h = InMemoryHost::new(0);
        h.create_in_tx(a, vec![0x60, 0x00]);
        h.create_in_tx(b, Vec::<u8>::new());
        assert_eq!(h.code_kind(a).unwrap(), CodeKind::CreatedThisTx);
        assert_eq!(h.code_kind(b).unwrap(), CodeKind::CreatedThisTx);
        assert_eq!(h.code_kind(c).unwrap(), CodeKind::Empty, "only the created addresses");
        h.commit_tx();
        assert_eq!(h.code_kind(a).unwrap(), CodeKind::Contract, "kept: final from now on");
        assert_eq!(h.code_kind(b).unwrap(), CodeKind::Empty);

        h.create_in_tx(c, vec![0x60, 0x00]);
        assert_eq!(h.code_kind(c).unwrap(), CodeKind::CreatedThisTx);
        h.discard_tx();
        assert_eq!(h.code_kind(c).unwrap(), CodeKind::Empty, "discarded: never created");
        assert_eq!(h.code_kind(a).unwrap(), CodeKind::Contract, "an earlier creation stays");

        h.create_in_tx(c, vec![0x60, 0x00]);
        h.set_code(c, vec![0x60, 0x01]);
        assert_eq!(h.code_kind(c).unwrap(), CodeKind::Contract, "set_code is a boundary deploy");
    }

    /// The blanket host reads revm's `CreatedLocal`: set by a CREATE in this transaction (kept
    /// when its frame commits, cleared when it reverts) and cleared by the account's first load
    /// in a later transaction — the code stays. Also a PRE-FUNDED target (an account already in
    /// the database, as a CREATE2 address someone paid first is) at `transaction_id` 0, the
    /// finalize-per-transaction mode of production: it reads as created too (see [`CodeKind`]'s
    /// assumptions for the `commit_tx`-only mode).
    #[test]
    fn the_journal_host_reads_created_local_until_the_next_transaction() {
        use context::{BlockEnv, CfgEnv, Context, Journal, TxEnv};
        use database::InMemoryDB;
        use primitives::{hardfork::SpecId, U256};
        type Ctx = Context<BlockEnv, TxEnv, CfgEnv, InMemoryDB, Journal<InMemoryDB>, ()>;

        let (factory, kept, reverted, old, prefunded) = (
            Address::repeat_byte(0xfa),
            Address::repeat_byte(0x11),
            Address::repeat_byte(0x22),
            Address::repeat_byte(0x33),
            Address::repeat_byte(0x44),
        );
        let mut db = InMemoryDB::default();
        let paid = state::AccountInfo { balance: U256::from(7), ..Default::default() };
        db.insert_account_info(prefunded, paid);
        let mut ctx: Ctx = Context::new(db, SpecId::PRAGUE);
        assert_eq!(ctx.journal_ref().inner.transaction_id, 0, "finalize-per-transaction mode");
        let code = state::Bytecode::new_raw(vec![0x60, 0x00].into());
        let j = ctx.journal_mut();
        j.load_account(factory).unwrap();
        j.load_account(old).unwrap();
        j.set_code(old, code.clone());
        for (addr, commit) in [(kept, true), (reverted, false), (prefunded, true)] {
            j.load_account(addr).unwrap();
            let cp = j.create_account_checkpoint(factory, addr, U256::ZERO, SpecId::PRAGUE);
            let cp = cp.unwrap();
            j.set_code(addr, code.clone());
            if commit {
                j.checkpoint_commit();
            } else {
                j.checkpoint_revert(cp);
            }
        }
        assert_eq!(ctx.code_kind(kept).unwrap(), CodeKind::CreatedThisTx);
        assert_eq!(ctx.code_kind(reverted).unwrap(), CodeKind::Empty, "the CREATE reverted");
        assert_eq!(ctx.code_kind(old).unwrap(), CodeKind::Contract);
        // A second load in the same transaction keeps the mark too.
        for _ in 0..2 {
            assert_eq!(ctx.code_kind(prefunded).unwrap(), CodeKind::CreatedThisTx, "pre-funded");
        }
        let balance = ctx.journal_mut().load_account(prefunded).unwrap().data.info.balance;
        assert_eq!(balance, U256::from(7), "the database account, created over its balance");

        JournalTr::commit_tx(ctx.journal_mut());
        assert_eq!(ctx.code_kind(kept).unwrap(), CodeKind::Contract, "final from the next tx");
        assert_eq!(ctx.code_kind(old).unwrap(), CodeKind::Contract);
        assert_eq!(ctx.code_kind(prefunded).unwrap(), CodeKind::Contract);
    }
}
