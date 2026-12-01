//! Journaled state trait [`JournalTr`] and related types.
use crate::context::{SStoreResult, SelfDestructResult};
use core::ops::{Deref, DerefMut};
use database_interface::Database;
use primitives::{
    hardfork::SpecId, Address, Bytes, HashMap, HashSet, Log, StorageKey, StorageValue, B256, U256,
};
use state::{Account, Bytecode};
use std::vec::Vec;

mod perp_overlay;
pub use perp_overlay::PerpByteOverlay;

/// Net off-trie PerpDEX writes produced during execution, keyed by domain key.
///
/// This is the channel by which the in-memory orderbook ("PerpState") leaves the EVM:
/// it is drained via [`JournalTr::take_perp_delta`] and is deliberately NOT folded into
/// the [`JournalTr::State`] returned by [`JournalTr::finalize`], so perp data never enters
/// the state trie. An empty value means the key is absent/deleted. Carries no pre-images
/// (single-node, no-reorg scope). See `docs/perpstate-journal集成方案.md`.
pub type PerpDelta = HashMap<B256, PerpDeltaEntry>;

/// One net off-trie PerpDEX write drained at block end (选项A: delta carries the decoded struct).
///
/// `bytes` is the canonical serialization — the ONLY input to the block commitment fold and disk
/// persistence, byte-identical to the pre-Arc pipeline. `decoded` rides along so the committed
/// in-memory store (`canonical_perp`) can retain the already-decoded struct across blocks and hand
/// it back to future cold reads (`Database::perp_load_arc`) without re-deserializing; it never
/// feeds the commitment. `None` for raw-byte writes and deletes.
#[derive(Clone)]
pub struct PerpDeltaEntry {
    /// Decoded struct for the cross-block committed store (`None` = raw bytes / delete).
    pub decoded: Option<std::sync::Arc<PerpBlob>>,
    /// Canonical bytes: commitment fold + persistence. Empty = delete the key.
    pub bytes: Vec<u8>,
}

impl core::fmt::Debug for PerpDeltaEntry {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "PerpDeltaEntry {{ decoded: {}, bytes: {} }}",
            if self.decoded.is_some() {
                "Some(..)"
            } else {
                "None"
            },
            self.bytes.len()
        )
    }
}

// `decoded` is a byte-derived cache (`decoded == deserialize(bytes)`), so canonical `bytes`
// equality IS semantic equality — compare bytes only. This keeps `PerpDelta` and the reth
// execution-output types that embed it `PartialEq`/`Eq` (Arc<dyn Any> is neither).
impl PartialEq for PerpDeltaEntry {
    fn eq(&self, other: &Self) -> bool {
        self.bytes == other.bytes
    }
}
impl Eq for PerpDeltaEntry {}

/// Type-erased off-trie PerpDEX blob value; defined at the `Database` layer and re-exported here so
/// the journal/precompile share one type with the DB cold-read seam. See [`database_interface::PerpBlob`].
pub use database_interface::PerpBlob;

/// Opaque handle to a strongly-typed off-trie PerpDEX store (live-struct swap, Stage A).
///
/// Type erasure at WHOLE-STORE granularity: the journal holds ONE `Box<dyn PerpStore>` and never
/// names the perp entity types; the precompile owns the concrete store (typed per-namespace
/// sub-maps) and downcasts once per operation via [`PerpStore::as_any_mut`]. This replaces the
/// per-blob `dyn Any` overlay tier (downcast + multi-probe per access) without moving perp types
/// into this crate or changing the DB/reth seam.
///
/// Lifecycle mirrors the block-scoped overlay: the store lives in the journal, accumulates writes
/// across the block's transactions, and its dirty set is drained into a [`PerpDelta`] at the
/// block-end [`JournalTr::take_perp_delta`] harvest. The store object itself persists (it is the
/// within-block working set; cross-block reuse still flows through `Database::perp_load_arc`).
///
/// It is rolled back with the rest of the journal: every [`JournalCheckpoint`] opens a
/// [`PerpStore::savepoint`] and records its position, `checkpoint_revert` calls
/// [`PerpStore::rollback_to`] with it, `discard_tx` rolls the store back to the start of the
/// transaction, and `commit_tx` / `finalize` [`PerpStore::release_tx`] the transaction's undo log.
pub trait PerpStore: core::fmt::Debug + core::any::Any + Send + Sync {
    /// Drains the store's dirty set into net `(key, canonical bytes)` writes — same contract as
    /// the overlay drain: one entry per touched key, final value, empty bytes = delete. Encode
    /// failure is a bug (panics), matching the overlay's `ser` fn-pointer convention.
    ///
    /// Also releases the undo log ([`Self::release_tx`]): the block boundary is a tx boundary.
    fn take_delta(&mut self) -> PerpDelta;

    /// Clones the store into a fresh box (`JournalInner` is `Clone`; e.g. `Journal::to_inner`).
    fn clone_box(&self) -> std::boxed::Box<dyn PerpStore>;

    /// Upcast for the precompile's per-op `downcast_mut` to the concrete typed store.
    fn as_any_mut(&mut self) -> &mut dyn core::any::Any;

    /// Write counter — the typed-store half of [`JournalTr::perp_write_count`] (the journal SUMS
    /// it with the overlay's counter, so namespaces cut over to the typed store stay visible to
    /// the precompile's write witnesses). A rollback never decrements it; see
    /// [`JournalTr::perp_write_count`] for the one exception to "monotonic" (a batch working set
    /// detaching).
    fn write_count(&self) -> u64;

    /// Opens a savepoint: starts a new dedup epoch and returns the undo position to roll back to.
    /// Called by every journal checkpoint; closing one without rolling back needs no call.
    fn savepoint(&mut self) -> usize;

    /// Undoes every write recorded at index `>= pos`, newest first, restoring values, residency
    /// and the dirty set exactly. `pos >= undo_len()` is a no-op.
    fn rollback_to(&mut self, pos: usize);

    /// The transaction boundary: drops the undo log and keeps every value.
    fn release_tx(&mut self);

    /// Length of the undo log (asserts and perf stats); `0` right after a tx boundary.
    fn undo_len(&self) -> usize;
}

impl Clone for std::boxed::Box<dyn PerpStore> {
    fn clone(&self) -> Self {
        self.clone_box()
    }
}

/// Trait that contains database and journal of all changes that were made to the state.
pub trait JournalTr {
    /// Database type that is used in the journal.
    type Database: Database;
    /// State type that is returned by the journal after finalization.
    type State;

    /// Creates new Journaled state.
    ///
    /// Dont forget to set spec_id.
    fn new(database: Self::Database) -> Self;

    /// Returns a mutable reference to the database.
    fn db_mut(&mut self) -> &mut Self::Database;

    /// Returns an immutable reference to the database.
    fn db(&self) -> &Self::Database;

    /// Returns the storage value from Journal state.
    ///
    /// Loads the storage from database if not found in Journal state.
    fn sload(
        &mut self,
        address: Address,
        key: StorageKey,
    ) -> Result<StateLoad<StorageValue>, <Self::Database as Database>::Error>;

    /// Stores the storage value in Journal state.
    fn sstore(
        &mut self,
        address: Address,
        key: StorageKey,
        value: StorageValue,
    ) -> Result<StateLoad<SStoreResult>, <Self::Database as Database>::Error>;

    /// Loads transient storage value.
    fn tload(&mut self, address: Address, key: StorageKey) -> StorageValue;

    /// Stores transient storage value.
    fn tstore(&mut self, address: Address, key: StorageKey, value: StorageValue);

    /// Logs the log in Journal state.
    fn log(&mut self, log: Log);

    /// Marks the account for selfdestruction and transfers all the balance to the target.
    fn selfdestruct(
        &mut self,
        address: Address,
        target: Address,
    ) -> Result<StateLoad<SelfDestructResult>, <Self::Database as Database>::Error>;

    /// Warms the account and storage.
    fn warm_account_and_storage(
        &mut self,
        address: Address,
        storage_keys: impl IntoIterator<Item = StorageKey>,
    ) -> Result<(), <Self::Database as Database>::Error>;

    /// Warms the account. Internally calls [`JournalTr::warm_account_and_storage`] with empty storage keys.
    fn warm_account(
        &mut self,
        address: Address,
    ) -> Result<(), <Self::Database as Database>::Error> {
        self.warm_account_and_storage(address, [])
    }

    /// Warms the coinbase account.
    fn warm_coinbase_account(&mut self, address: Address);

    /// Warms the precompiles.
    fn warm_precompiles(&mut self, addresses: HashSet<Address>);

    /// Returns the addresses of the precompiles.
    fn precompile_addresses(&self) -> &HashSet<Address>;

    /// Sets the spec id.
    fn set_spec_id(&mut self, spec_id: SpecId);

    /// Touches the account.
    fn touch_account(&mut self, address: Address);

    /// Transfers the balance from one account to another.
    fn transfer(
        &mut self,
        from: Address,
        to: Address,
        balance: U256,
    ) -> Result<Option<TransferError>, <Self::Database as Database>::Error>;

    /// Increments the balance of the account.
    fn caller_accounting_journal_entry(
        &mut self,
        address: Address,
        old_balance: U256,
        bump_nonce: bool,
    );

    /// Increments the balance of the account.
    fn balance_incr(
        &mut self,
        address: Address,
        balance: U256,
    ) -> Result<(), <Self::Database as Database>::Error>;

    /// Decrease the balance of the account.
    fn balance_decr(
        &mut self,
        address: Address,
        balance: U256,
    ) -> Result<Option<TransferError>, <Self::Database as Database>::Error>;

    /// Increments the nonce of the account.
    fn nonce_bump_journal_entry(&mut self, address: Address);

    /// Loads the account.
    fn load_account(
        &mut self,
        address: Address,
    ) -> Result<StateLoad<&mut Account>, <Self::Database as Database>::Error>;

    /// Loads the account code.
    fn load_account_code(
        &mut self,
        address: Address,
    ) -> Result<StateLoad<&mut Account>, <Self::Database as Database>::Error>;

    /// Loads the account delegated.
    fn load_account_delegated(
        &mut self,
        address: Address,
    ) -> Result<StateLoad<AccountLoad>, <Self::Database as Database>::Error>;

    /// Sets bytecode with hash. Assume that account is warm.
    fn set_code_with_hash(&mut self, address: Address, code: Bytecode, hash: B256);

    /// Sets bytecode and calculates hash.
    ///
    /// Assume account is warm.
    #[inline]
    fn set_code(&mut self, address: Address, code: Bytecode) {
        let hash = code.hash_slow();
        self.set_code_with_hash(address, code, hash);
    }

    /// Returns account code bytes and if address is cold loaded.
    #[inline]
    fn code(
        &mut self,
        address: Address,
    ) -> Result<StateLoad<Bytes>, <Self::Database as Database>::Error> {
        let a = self.load_account_code(address)?;
        // SAFETY: Safe to unwrap as load_code will insert code if it is empty.
        let code = a.info.code.as_ref().unwrap();
        let code = code.original_bytes();

        Ok(StateLoad::new(code, a.is_cold))
    }

    /// Gets code hash of account.
    fn code_hash(
        &mut self,
        address: Address,
    ) -> Result<StateLoad<B256>, <Self::Database as Database>::Error> {
        let acc = self.load_account_code(address)?;
        if acc.is_empty() {
            return Ok(StateLoad::new(B256::ZERO, acc.is_cold));
        }
        // SAFETY: Safe to unwrap as load_code will insert code if it is empty.
        let _code = acc.info.code.as_ref().unwrap();

        let hash = acc.info.code_hash;

        Ok(StateLoad::new(hash, acc.is_cold))
    }

    /// Called at the end of the transaction to clean all residue data from journal.
    fn clear(&mut self) {
        let _ = self.finalize();
    }

    /// Creates a checkpoint of the current state. State can be revert to this point
    /// if needed.
    fn checkpoint(&mut self) -> JournalCheckpoint;

    /// Commits the changes made since the last checkpoint.
    fn checkpoint_commit(&mut self);

    /// Reverts the changes made since the last checkpoint.
    fn checkpoint_revert(&mut self, checkpoint: JournalCheckpoint);

    /// Creates a checkpoint of the account creation.
    fn create_account_checkpoint(
        &mut self,
        caller: Address,
        address: Address,
        balance: U256,
        spec_id: SpecId,
    ) -> Result<JournalCheckpoint, TransferError>;

    /// Returns the depth of the journal.
    fn depth(&self) -> usize;

    /// Take logs from journal.
    fn take_logs(&mut self) -> Vec<Log>;

    /// Commit current transaction journal and returns transaction logs.
    fn commit_tx(&mut self);

    /// Discard current transaction journal by removing journal entries and logs and incrementing the transaction id.
    ///
    /// This function is useful to discard intermediate state that is interrupted by error and it will not revert
    /// any already committed changes and it is safe to call it multiple times.
    fn discard_tx(&mut self);

    /// Reads an off-trie PerpDEX blob by domain key (off-trie "PerpState").
    ///
    /// Returns the in-block overlay value if the key was written during this block, otherwise
    /// falls through to the committed off-trie store. The default implementation returns empty
    /// (no perp store is wired). See `docs/perpstate-journal集成方案.md` §4.4.
    fn perp_load(&mut self, key: B256) -> Result<Vec<u8>, <Self::Database as Database>::Error> {
        let _ = key;
        Ok(Vec::new())
    }

    /// Cold-reads an off-trie PerpDEX blob as an already-decoded shared struct from the committed
    /// cross-block store, skipping deserialization ([`Database::perp_load_arc`]). Returns `None`
    /// whenever the key has ANY in-block overlay write (struct or bytes) — the overlay is newer
    /// than the committed store, and the byte path ([`JournalTr::perp_load`]) serves it — or when
    /// the committed store has no decoded struct for the key (caller falls back to bytes+decode).
    fn perp_load_arc(
        &mut self,
        key: B256,
    ) -> Result<Option<std::sync::Arc<PerpBlob>>, <Self::Database as Database>::Error> {
        let _ = key;
        Ok(None)
    }

    /// Writes an off-trie PerpDEX blob, journaled so it reverts in lock-step with the surrounding
    /// checkpoint / `discard_tx` (the write is recorded in the transaction's perp undo log; a
    /// revert restores the previous value, or the committed fall-through for a key first written
    /// after the checkpoint). An empty value marks the key absent. The default implementation is a
    /// no-op.
    fn perp_store(&mut self, key: B256, value: Vec<u8>) {
        let _ = (key, value);
    }

    /// [`JournalTr::perp_store`] for a STICKY write: one that survives every checkpoint revert of
    /// the current transaction (a revert restores the earlier state, then re-applies the sticky
    /// writes it undid, in order) and is lost only with the whole transaction (`discard_tx`). Used
    /// for the signed-call replay guard, so a rejected signed call keeps its signature burned.
    ///
    /// REQUIRED, with no default: a default falling back to a plain (revertible) store would
    /// silently make a rejected signature replayable on any journal that overrides `perp_store`
    /// and forgets this one. A journal with no perp state wired (whose `perp_store` is the no-op
    /// default) implements it as a no-op too, and [`JournalTr::perp_sticky_write_count`] as 0.
    fn perp_store_sticky(&mut self, key: B256, value: Vec<u8>);

    // (Stage C) The type-erased Struct-tier seam — perp_store_struct / perp_get_struct /
    // perp_get_struct_mut / perp_cache_get / perp_cache_get_arc / perp_cache_put — is REMOVED.
    // Hot namespaces live in the precompile's strongly-typed store (installed via
    // [`JournalTr::perp_live_init`]); cold namespaces use the byte tier ([`JournalTr::perp_store`] /
    // [`JournalTr::perp_load`]). `perp_load_arc` (选项A cross-block decoded read) survives above.

    /// Drains and returns the block's net off-trie PerpDEX writes ([`PerpDelta`]).
    ///
    /// Called by the block executor while the EVM/journal is still alive (before it is consumed),
    /// so the orderbook delta can be applied to the committed off-trie store. NOT part of
    /// [`JournalTr::finalize`]'s output (perp stays off the state trie). The default implementation
    /// returns an empty delta.
    fn take_perp_delta(&mut self) -> PerpDelta {
        PerpDelta::default()
    }

    /// Appends framed bytes for one off-trie write to the per-call PerpDEX commitment log.
    ///
    /// The precompile accumulates every write of the current call into this in-memory log
    /// (`key ‖ len ‖ value` per write) and hashes it ONCE at call exit
    /// (`C_new = H(C_prev ‖ ver ‖ log)`), instead of sload+sstore per write. The default is a
    /// no-op (no perp wired). See the PerpDEX precompile's `store_blob` / `flush_commitment`.
    fn perp_fold_append(&mut self, bytes: &[u8]) {
        let _ = bytes;
    }

    /// Takes (clears) the per-call PerpDEX commitment log, returning it for the call-exit hash.
    /// An empty result means the call performed no off-trie write. Default: empty.
    fn perp_fold_take_log(&mut self) -> Vec<u8> {
        Vec::new()
    }

    /// Current length of the per-call PerpDEX commitment log (0 = nothing accumulated). Used to
    /// assert the call-scoped invariant that the log is empty at call entry. Default: 0.
    fn perp_fold_log_len(&mut self) -> usize {
        0
    }

    /// Count of off-trie PerpDEX WRITES this journal has performed, over its whole life (byte
    /// overlay + typed live store). A precompile call samples it around its work: on a REVERTED
    /// exit, an increase beyond the sticky writes means the undo backstop rolled back real writes
    /// (validate-then-apply was violated), and a batch item uses it to tell a write-free reject
    /// from one that wrote. Not consensus state. Journal-local, so a diff is only meaningful within
    /// one call. Default: 0.
    ///
    /// It counts writes later rolled back too: a rollback never decrements it, and the sticky
    /// writes a rollback re-applies are not counted again. Monotonic except across a batch
    /// working-set detach: the typed live store folds in its batch working set's count, which
    /// drops when the working set detaches (its flush, or a rollback past its attach) — diff it
    /// only within one batch item, or across a whole call sampled before any revert.
    fn perp_write_count(&self) -> u64 {
        0
    }

    /// Total length of the current transaction's perp undo logs (byte overlay + typed live store):
    /// how many records a rollback to the start of the transaction would undo. For asserts and
    /// perf stats only — a rollback to a checkpoint taken at this length is a no-op. Default: 0,
    /// right only for a journal with no perp state wired; one that stores perp state overrides it,
    /// or the engine's undo asserts check nothing on it.
    fn perp_undo_len(&self) -> usize {
        0
    }

    /// Monotonic count of the sticky writes ([`JournalTr::perp_store_sticky`]) among
    /// [`JournalTr::perp_write_count`]'s writes (re-applications not counted). REQUIRED, like
    /// `perp_store_sticky`: the precompile's call shell subtracts it from the write count to tell
    /// a reverted call's kept replay burn from a write the undo backstop had to roll back.
    fn perp_sticky_write_count(&self) -> u64;

    /// Installs the strongly-typed live store (live-struct swap, Stage A). Called once by the
    /// precompile on first touch; later calls in the same journal are a bug (the slot is already
    /// occupied — see [`JournalTr::perp_live_get_mut`]). Default: drops the store (no perp wired).
    fn perp_live_init(&mut self, store: std::boxed::Box<dyn PerpStore>) {
        let _ = store;
    }

    /// Mutable handle to the installed live store; `None` until [`JournalTr::perp_live_init`] (or
    /// on journal implementations without perp support). The precompile downcasts the result to
    /// its concrete typed store once per operation. Default: `None`.
    fn perp_live_get_mut(&mut self) -> Option<&mut dyn PerpStore> {
        None
    }

    /// Records the `target_address` of the precompile call the handler is about to run (`Some`),
    /// or clears it once that call returns (`None`). The handler's call frame sets it around every
    /// `PrecompileProvider::run`, so a stateful precompile can tell a direct call (CALL /
    /// STATICCALL: target == the precompile's own address) from a DELEGATECALL / CALLCODE into its
    /// code (target == the calling contract). Not state: never journaled, never committed. The
    /// default is a no-op.
    fn set_precompile_call_target(&mut self, target: Option<Address>) {
        let _ = target;
    }

    /// The target recorded by [`JournalTr::set_precompile_call_target`]: `Some` only while the
    /// handler is running a precompile call; `None` outside one, or on a journal that does not
    /// track it (the default) — a precompile must then treat the call kind as unknown.
    fn precompile_call_target(&self) -> Option<Address> {
        None
    }

    /// Clear current journal resetting it to initial state and return changes state.
    fn finalize(&mut self) -> Self::State;
}

/// Transfer and creation result
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum TransferError {
    /// Caller does not have enough funds
    OutOfFunds,
    /// Overflow in target account
    OverflowPayment,
    /// Create collision.
    CreateCollision,
}

/// SubRoutine checkpoint that will help us to go back from this
#[derive(Debug, Default, Copy, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct JournalCheckpoint {
    /// Checkpoint to where on revert we will go back to.
    pub log_i: usize,
    /// Checkpoint to where on revert we will go back to and revert other journal entries.
    pub journal_i: usize,
    /// Length of the per-call PerpDEX commitment log at this checkpoint. On revert the log is
    /// truncated back to this length (the log is append-only within a call).
    pub perp_commitment_log_len: usize,
    /// Position in the off-trie PerpDEX byte overlay's undo log; on revert, the overlay writes
    /// made after the checkpoint are undone (and the sticky ones among them re-applied).
    pub perp_undo_i: usize,
    /// Savepoint position in the typed live perp store's undo log (`0` when no live store was
    /// installed yet: a store installed later starts empty, so rolling it back to `0` undoes
    /// exactly the writes made after this checkpoint).
    pub perp_live_undo_i: usize,
}

/// State load information that contains the data and if the account or storage is cold loaded
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct StateLoad<T> {
    /// Returned data
    pub data: T,
    /// Is account is cold loaded
    pub is_cold: bool,
}

impl<T> Deref for StateLoad<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.data
    }
}

impl<T> DerefMut for StateLoad<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.data
    }
}

impl<T> StateLoad<T> {
    /// Returns a new [`StateLoad`] with the given data and cold load status.
    pub fn new(data: T, is_cold: bool) -> Self {
        Self { data, is_cold }
    }

    /// Maps the data of the [`StateLoad`] to a new value.
    ///
    /// Useful for transforming the data of the [`StateLoad`] without changing the cold load status.
    pub fn map<B, F>(self, f: F) -> StateLoad<B>
    where
        F: FnOnce(T) -> B,
    {
        StateLoad::new(f(self.data), self.is_cold)
    }
}

/// Result of the account load from Journal state
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct AccountLoad {
    /// Does account have delegate code and delegated account is cold loaded
    pub is_delegate_account_cold: Option<bool>,
    /// Is account empty, if `true` account is not created
    pub is_empty: bool,
}
