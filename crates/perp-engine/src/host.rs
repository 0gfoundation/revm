//! The engine⇄host seam.
//!
//! Everything the matching engine needs from its execution environment is behind
//! [`PerpHost`]: the typed live store, the byte-tier off-trie overlay with committed
//! fall-through, event emission, the block timestamp, the external (ERC20) balance
//! bridge used by deposit/withdraw, scoped checkpoints (the call shell's undo backstop and the
//! liquidation sweep's per-candidate scope) that roll back perp writes on both tiers, logs and
//! the external balances, and the write witnesses.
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
use perp_core::{
    error::PerpError,
    keys::erc20_balance_slot,
    typed_store::TypedPerpStore,
};
use primitives::{Address, Log, B256, U256};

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
    /// Read for exactly one purpose: it goes into every signed-call message so a signature is
    /// bound to the chain it was signed for. Without it a payload valid on one deployment is
    /// byte-identically valid on every other — see `trading::signed_message_header`.
    fn chain_id(&self) -> u64;

    /// External (ERC20) balance read for the deposit/withdraw bridge.
    fn external_balance(&mut self, token: Address, owner: Address) -> Result<U256, PerpError>;

    /// External (ERC20) balance write for the deposit/withdraw bridge.
    fn set_external_balance(
        &mut self,
        token: Address,
        owner: Address,
        value: U256,
    ) -> Result<(), PerpError>;

    /// Opens a scoped checkpoint. Reverting to it ([`Self::checkpoint_revert`]) undoes every perp
    /// write made since on BOTH tiers (typed store and byte overlay, sticky writes re-applied),
    /// truncates the logs, and reverts the external side: the EVM journal for the blanket host
    /// (ERC-20 slots, warmed accounts), the external balances for [`InMemoryHost`].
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

    fn external_balance(&mut self, token: Address, owner: Address) -> Result<U256, PerpError> {
        crate::fault::before_read()?;
        let slot = erc20_balance_slot(owner);
        // Warm the token account first — sload panics on a journal-absent account.
        self.journal_mut().warm_account(token).map_err(db_err)?;
        Ok(self
            .journal_mut()
            .sload(token, slot.into())
            .map_err(db_err)?
            .data)
    }

    fn set_external_balance(
        &mut self,
        token: Address,
        owner: Address,
        value: U256,
    ) -> Result<(), PerpError> {
        let slot = erc20_balance_slot(owner);
        self.journal_mut().warm_account(token).map_err(db_err)?;
        self.journal_mut()
            .sstore(token, slot.into(), value)
            .map_err(db_err)?;
        // Touch so the storage change enters the BundleState transition — untouched
        // accounts are skipped by apply_account_state() and the sstore is silently lost.
        self.journal_mut().touch_account(token);
        Ok(())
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
/// revert undoes the perp writes on both tiers, the logs and the external balances made since.
/// One perp call is one transaction on chain, so a driver calls [`Self::commit_tx`] after every
/// call; without it the undo logs only grow until [`Self::end_block`] (correct, just memory).
///
/// ⚠️ The fields are public for drivers and tests, but mutating `logs`, `balances`, `overlay` or
/// `live` directly bypasses the undo logs: do it only at a transaction boundary (right after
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
    /// External (ERC20) balances keyed by (token, owner).
    pub balances: std::collections::HashMap<(Address, Address), U256>,
    /// Emitted events.
    pub logs: Vec<Log>,
    /// Block timestamp returned by [`PerpHost::timestamp`].
    pub now: u64,
    /// Chain id returned by [`PerpHost::chain_id`] — the domain a signed message is bound to.
    pub chain_id: u64,
    /// Tx-scoped undo of [`PerpHost::set_external_balance`]: `(key, value before the write)`,
    /// `None` = the key was absent.
    balance_undo: Vec<((Address, Address), Option<U256>)>,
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
    /// The external-balance undo position.
    pub balance_undo: usize,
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

    /// Transaction boundary, like the journal's `commit_tx`: keeps every value and releases the
    /// undo logs (byte overlay, typed store, external balances); the next transaction's logs start
    /// here. One perp call is one transaction on chain, so a driver calls this after every call.
    ///
    /// The perf drivers (`hl_replay`, `cross_bench`) call it inside their timed regions: releasing
    /// the snapshotted pre-images is work the undo log moved from write time to the tx end.
    #[inline]
    pub fn commit_tx(&mut self) {
        self.overlay.release_tx();
        self.live.release_tx();
        self.balance_undo.clear();
        self.tx_log_start = self.logs.len();
    }

    /// Discards the current transaction, like the journal's `discard_tx`: every perp write since
    /// the last [`Self::commit_tx`] is undone (sticky writes included — only a discarded
    /// transaction loses the signed-call replay burn), the external balances are restored, and the
    /// transaction's logs are dropped. Idempotent.
    pub fn discard_tx(&mut self) {
        self.overlay.discard_tx();
        self.live.rollback_to(0);
        self.live.release_tx();
        self.restore_balances(0);
        self.logs.truncate(self.tx_log_start);
        self.tx_log_start = self.logs.len();
    }

    /// Restores the external balances written at undo index `>= pos`, newest first.
    fn restore_balances(&mut self, pos: usize) {
        while self.balance_undo.len() > pos {
            let (k, prev) = self.balance_undo.pop().expect("len > pos");
            match prev {
                Some(v) => {
                    self.balances.insert(k, v);
                }
                None => {
                    self.balances.remove(&k);
                }
            }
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

    fn external_balance(&mut self, token: Address, owner: Address) -> Result<U256, PerpError> {
        crate::fault::before_read()?;
        Ok(self.balances.get(&(token, owner)).copied().unwrap_or_default())
    }

    fn set_external_balance(
        &mut self,
        token: Address,
        owner: Address,
        value: U256,
    ) -> Result<(), PerpError> {
        let k = (token, owner);
        let prev = self.balances.insert(k, value);
        self.balance_undo.push((k, prev));
        Ok(())
    }

    fn checkpoint(&mut self) -> MemCheckpoint {
        MemCheckpoint {
            logs: self.logs.len(),
            overlay_undo: self.overlay.undo_len(),
            live_undo: self.live.savepoint(),
            balance_undo: self.balance_undo.len(),
        }
    }

    fn checkpoint_commit(&mut self) {}

    fn checkpoint_revert(&mut self, cp: MemCheckpoint) {
        self.logs.truncate(cp.logs);
        self.restore_balances(cp.balance_undo);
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
}
