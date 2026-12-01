//! Module containing the [`JournalInner`] that is part of [`crate::Journal`].
use crate::{entry::SelfdestructionRevertStatus, warm_addresses::WarmAddresses};

use super::JournalEntryTr;
use bytecode::Bytecode;
use context_interface::{
    context::{SStoreResult, SelfDestructResult, StateLoad},
    journaled_state::{
        AccountLoad, JournalCheckpoint, PerpByteOverlay, PerpDelta, PerpStore, TransferError,
    },
};
use core::mem;
use database_interface::Database;
use primitives::{
    hardfork::SpecId::{self, *},
    hash_map::Entry,
    Address, HashMap, Log, StorageKey, StorageValue, B256, KECCAK_EMPTY, U256,
};
use state::{Account, EvmState, EvmStorageSlot, TransientStorage};
use std::vec::Vec;

/// Off-trie PerpDEX section of the journal (the in-memory orderbook overlay, "PerpState").
///
/// This is a second instance of revm's own state/journal model, applied to the PerpDEX
/// orderbook so it gets the SAME checkpoint / revert / commit lifecycle as [`EvmState`] —
/// but it is deliberately never folded into the [`EvmState`] returned by
/// [`JournalInner::finalize`], so it stays out of the state trie. `working` holds ONLY the
/// keys written during the current block (reads pass through to the committed store without
/// caching). See
/// `docs/perpstate-journal集成方案.md`.
// (Stage C) `working` is now a plain BYTE overlay. The type-erased Struct/Cached tiers (dyn-Any
// deferred writes + the #14 cold-read cache) are removed: hot perp state lives in the precompile's
// strongly-typed live store (see [`JournalInner::perp_live`]); only the COLD namespaces (roles,
// index/funding, insurance, api keys, replay guards, registry, fee/trade counters) use this tier.
//
// The overlay itself is [`PerpByteOverlay`] (shared with the standalone engine host): a
// block-scoped map plus a tx-scoped undo log, released at every tx boundary (`commit_tx`,
// `finalize`) and at the block-end harvest. "This tx wrote the overlay" is `undo_len() > 0`.
#[derive(Debug, Clone, Default)]
pub struct PerpSection(PerpByteOverlay);

impl PerpSection {
    /// Reads the byte overlay for `key` (in-block writes only); `None` = not written this block.
    #[inline]
    fn get_bytes(&self, key: B256) -> Option<Vec<u8>> {
        self.0.get(&key).map(<[u8]>::to_vec)
    }

    /// Whether `key` has an in-block byte WRITE (incl. an empty-bytes delete) — drives the
    /// cross-block read's overlay precedence.
    #[inline]
    fn has_write(&self, key: B256) -> bool {
        self.0.contains(&key)
    }

    /// Writes a raw byte value (byte-path writers, e.g. `store_blob`). `Vec::new()` = delete.
    #[inline]
    fn store_bytes(&mut self, key: B256, value: Vec<u8>) {
        self.0.store(key, value);
    }

    /// [`Self::store_bytes`] for a sticky write (see [`PerpByteOverlay::store_sticky`]).
    #[inline]
    fn store_bytes_sticky(&mut self, key: B256, value: Vec<u8>) {
        self.0.store_sticky(key, value);
    }

    /// Drains the net in-block byte WRITES as a [`PerpDelta`] (empty value = delete) and releases
    /// the undo log. Carries no decoded struct (byte tier); the typed live store contributes its
    /// own decoded entries to the union in [`JournalInner::take_perp_delta`].
    #[inline]
    fn take_delta(&mut self) -> PerpDelta {
        self.0.take_delta()
    }

    /// Length of the overlay's undo log (`> 0` iff the current transaction wrote it).
    #[inline]
    pub fn undo_len(&self) -> usize {
        self.0.undo_len()
    }

    /// Undoes the overlay writes recorded at index `>= pos`, then re-applies the sticky ones
    /// among them ([`PerpByteOverlay::rollback_to`]).
    #[inline]
    pub fn rollback_to(&mut self, pos: usize) {
        self.0.rollback_to(pos);
    }

    /// Rolls the overlay back to the start of the transaction, sticky writes included, and drops
    /// the log ([`PerpByteOverlay::discard_tx`]).
    #[inline]
    pub fn discard_tx(&mut self) {
        self.0.discard_tx();
    }

    /// Drops the overlay's undo log, keeping every value (a tx boundary).
    #[inline]
    pub fn release_tx(&mut self) {
        self.0.release_tx();
    }

    /// Monotonic count of overlay writes on this journal.
    #[inline]
    pub fn write_count(&self) -> u64 {
        self.0.write_count()
    }

    /// Monotonic count of sticky overlay writes on this journal.
    #[inline]
    pub fn sticky_write_count(&self) -> u64 {
        self.0.sticky_write_count()
    }
}

/// Inner journal state that contains journal and state changes.
///
/// Spec Id is a essential information for the Journal.
#[derive(Debug, Clone)]
pub struct JournalInner<ENTRY> {
    /// The current state
    pub state: EvmState,
    /// Transient storage that is discarded after every transaction.
    ///
    /// See [EIP-1153](https://eips.ethereum.org/EIPS/eip-1153).
    pub transient_storage: TransientStorage,
    /// Emitted logs
    pub logs: Vec<Log>,
    /// The current call stack depth
    pub depth: usize,
    /// The journal of state changes, one for each transaction
    pub journal: Vec<ENTRY>,
    /// Global transaction id that represent number of transactions executed (Including reverted ones).
    /// It can be different from number of `journal_history` as some transaction could be
    /// reverted or had a error on execution.
    ///
    /// This ID is used in `Self::state` to determine if account/storage is touched/warm/cold.
    pub transaction_id: usize,
    /// The spec ID for the EVM. Spec is required for some journal entries and needs to be set for
    /// JournalInner to be functional.
    ///
    /// If spec is set it assumed that precompile addresses are set as well for this particular spec.
    ///
    /// This spec is used for two things:
    ///
    /// - [EIP-161]: Prior to this EIP, Ethereum had separate definitions for empty and non-existing accounts.
    /// - [EIP-6780]: `SELFDESTRUCT` only in same transaction
    ///
    /// [EIP-161]: https://eips.ethereum.org/EIPS/eip-161
    /// [EIP-6780]: https://eips.ethereum.org/EIPS/eip-6780
    pub spec: SpecId,
    /// Warm addresses containing both coinbase and current precompiles.
    pub warm_addresses: WarmAddresses,
    /// Off-trie PerpDEX byte overlay. Journaled like the rest of the state (rolled back by
    /// `checkpoint_revert` and `discard_tx`), but never folded into the [`EvmState`] returned by
    /// [`Self::finalize`], so it stays off the trie.
    pub perp: PerpSection,
    /// Per-call PerpDEX commitment log. Each off-trie write appends its framed bytes
    /// (`key ‖ len ‖ value`); the whole log is hashed ONCE at call exit
    /// (`C_new = H(C_prev ‖ ver ‖ log)`) and sstored to the on-trie anchor, instead of sload+sstore
    /// per write. Always empty at call/tx boundaries (flushed or discarded at call exit); its
    /// length is snapshotted into [`JournalCheckpoint`] and truncated back on revert. Never folded
    /// into [`EvmState`].
    pub perp_commitment_log: Vec<u8>,
    /// Strongly-typed live off-trie store (live-struct swap, Stage A) — an opaque
    /// [`PerpStore`] the precompile installs on first touch and downcasts per op. Block-scoped
    /// like [`Self::perp`]: survives commit_tx/discard_tx/finalize (which release or roll back
    /// only the transaction's undo log); its dirty set drains into the block delta at
    /// [`Self::take_perp_delta`]. Rolled back with every checkpoint like [`Self::perp`]. `None`
    /// until the precompile initializes it.
    pub perp_live: Option<std::boxed::Box<dyn PerpStore>>,
    /// The `target_address` of the precompile call the handler is running right now
    /// (`JournalTr::set_precompile_call_target`): `Some` only for the duration of one
    /// `PrecompileProvider::run`. Not state — never journaled or committed; reset at every
    /// transaction boundary.
    pub precompile_call_target: Option<Address>,
}

impl<ENTRY: JournalEntryTr> Default for JournalInner<ENTRY> {
    fn default() -> Self {
        Self::new()
    }
}

impl<ENTRY: JournalEntryTr> JournalInner<ENTRY> {
    /// Creates new [`JournalInner`].
    ///
    /// `warm_preloaded_addresses` is used to determine if address is considered warm loaded.
    /// In ordinary case this is precompile or beneficiary.
    pub fn new() -> JournalInner<ENTRY> {
        Self {
            state: HashMap::default(),
            transient_storage: TransientStorage::default(),
            logs: Vec::new(),
            journal: Vec::default(),
            transaction_id: 0,
            depth: 0,
            spec: SpecId::default(),
            warm_addresses: WarmAddresses::new(),
            perp: PerpSection::default(),
            perp_commitment_log: Vec::new(),
            perp_live: None,
            precompile_call_target: None,
        }
    }

    /// Returns the logs
    #[inline]
    pub fn take_logs(&mut self) -> Vec<Log> {
        mem::take(&mut self.logs)
    }

    /// Reads the off-trie PerpDEX overlay for `key`; `None` = not written in this block
    /// (the caller falls through to the committed store, see `JournalTr::perp_load`).
    #[inline]
    pub fn perp_get_overlay(&self, key: B256) -> Option<Vec<u8>> {
        self.perp.get_bytes(key)
    }

    /// Whether `key` has ANY in-block overlay write (struct or raw bytes). Used by the decoded
    /// cold-read path (`JournalTr::perp_load_arc`) to keep overlay precedence: an overlaid key
    /// must be served by the overlay (bytes/struct tiers), never by the committed store.
    #[inline]
    pub fn perp_has_overlay(&self, key: B256) -> bool {
        self.perp.has_write(key)
    }

    /// Writes an off-trie PerpDEX blob (raw bytes) to the overlay, journaled for revert.
    #[inline]
    pub fn perp_store(&mut self, key: B256, value: Vec<u8>) {
        self.perp.store_bytes(key, value);
    }

    /// [`Self::perp_store`] for a sticky write: it survives every checkpoint revert of the current
    /// transaction and is lost only with `discard_tx` (the signed-call replay guard).
    #[inline]
    pub fn perp_store_sticky(&mut self, key: B256, value: Vec<u8>) {
        self.perp.store_bytes_sticky(key, value);
    }

    // (Stage C) Struct-tier delegators (perp_store_struct / perp_get_struct / perp_get_struct_mut /
    // perp_cache_*) removed with the dyn-Any overlay tier.

    /// Drains the block's net off-trie PerpDEX writes ([`PerpDelta`]).
    ///
    /// Union of the overlay drain and the live typed store's dirty set (Stage A/B of the
    /// live-struct swap: a namespace lives on exactly ONE side, so the key sets are disjoint;
    /// asserted in debug). Store entries are inserted second, so on a (buggy) collision the typed
    /// store deterministically wins.
    #[inline]
    pub fn take_perp_delta(&mut self) -> PerpDelta {
        let mut delta = self.perp.take_delta();
        if let Some(store) = self.perp_live.as_mut() {
            for (k, e) in store.take_delta() {
                let prev = delta.insert(k, e);
                debug_assert!(
                    prev.is_none(),
                    "perp key {k:?} written via BOTH the overlay and the live store"
                );
            }
        }
        delta
    }

    /// Installs the strongly-typed live store (live-struct swap). See
    /// `JournalTr::perp_live_init` for the seam contract.
    #[inline]
    pub fn perp_live_init(&mut self, store: std::boxed::Box<dyn PerpStore>) {
        debug_assert!(
            self.perp_live.is_none(),
            "perp live store initialized twice"
        );
        // Lazy install after a checkpoint: that checkpoint recorded `perp_live_undo_i = 0`, so
        // reverting it rolls the store back to 0 — exact only if the store arrives with an EMPTY
        // undo log (everything in it then postdates the checkpoint).
        debug_assert_eq!(
            store.undo_len(),
            0,
            "perp live store installed with a non-empty undo log"
        );
        self.perp_live = Some(store);
    }

    /// Mutable handle to the installed live store (`None` until initialized).
    #[inline]
    pub fn perp_live_get_mut(&mut self) -> Option<&mut dyn PerpStore> {
        self.perp_live.as_deref_mut()
    }

    /// Appends framed bytes for one off-trie write to the per-call PerpDEX commitment log.
    #[inline]
    pub fn perp_fold_append(&mut self, bytes: &[u8]) {
        self.perp_commitment_log.extend_from_slice(bytes);
    }

    /// Takes (clears) the per-call PerpDEX commitment log for the call-exit hash.
    #[inline]
    pub fn perp_fold_take_log(&mut self) -> Vec<u8> {
        mem::take(&mut self.perp_commitment_log)
    }

    /// Current length of the per-call PerpDEX commitment log.
    #[inline]
    pub fn perp_fold_log_len(&self) -> usize {
        self.perp_commitment_log.len()
    }

    /// Count of off-trie perp writes on this journal (see `JournalTr::perp_write_count`):
    /// overlay writes + typed live-store writes, so cutover namespaces stay visible.
    #[inline]
    pub fn perp_write_count(&self) -> u64 {
        self.perp.write_count()
            + self
                .perp_live
                .as_ref()
                .map(|s| s.write_count())
                .unwrap_or(0)
    }

    /// Monotonic count of sticky off-trie perp writes on this journal (byte overlay only: the
    /// replay guard lives there).
    #[inline]
    pub fn perp_sticky_write_count(&self) -> u64 {
        self.perp.sticky_write_count()
    }

    /// Total length of the transaction's perp undo logs: byte overlay + typed live store.
    #[inline]
    pub fn perp_undo_len(&self) -> usize {
        self.perp.undo_len() + self.perp_live.as_ref().map_or(0, |s| s.undo_len())
    }

    /// Prepare for next transaction, by committing the current journal to history, incrementing the transaction id
    /// and returning the logs.
    ///
    /// This function is used to prepare for next transaction. It will save the current journal
    /// and clear the journal for the next transaction.
    ///
    /// `commit_tx` is used even for discarding transactions so transaction_id will be incremented.
    pub fn commit_tx(&mut self) {
        // Clears all field from JournalInner. Doing it this way to avoid
        // missing any field.
        let Self {
            state,
            transient_storage,
            logs,
            depth,
            journal,
            transaction_id,
            spec,
            warm_addresses,
            perp,
            perp_commitment_log,
            perp_live,
            precompile_call_target,
        } = self;
        // Spec precompiles and state are not changed. It is always set again execution.
        let _ = spec;
        let _ = state;
        // Live store is block-scoped like `perp` — kept across tx boundaries; only its tx-scoped
        // undo log is released (mirrors `perp.release_tx()` below).
        if let Some(s) = perp_live.as_mut() {
            s.release_tx();
        }
        transient_storage.clear();
        *depth = 0;
        *precompile_call_target = None;

        // Do nothing with journal history so we can skip cloning present journal.
        journal.clear();

        // Keep the perp overlay (later txs in this block must see this tx's writes, exactly
        // like `state` above); only its tx-scoped undo log is released.
        perp.release_tx();

        // The commitment log is call-scoped (hashed/discarded at each precompile call exit), so it
        // must be empty at this tx boundary; reset defensively against any leak.
        perp_commitment_log.clear();

        // Clear coinbase address warming for next tx
        warm_addresses.clear_coinbase();
        // increment transaction id.
        *transaction_id += 1;
        logs.clear();
    }

    /// Discard the current transaction, by reverting the journal entries and incrementing the transaction id.
    pub fn discard_tx(&mut self) {
        // if there is no journal entries, there has not been any changes.
        let Self {
            state,
            transient_storage,
            logs,
            depth,
            journal,
            transaction_id,
            spec,
            warm_addresses,
            perp,
            perp_commitment_log,
            perp_live,
            precompile_call_target,
        } = self;
        let is_spurious_dragon_enabled = spec.is_enabled_in(SPURIOUS_DRAGON);
        // iterate over all journals entries and revert our global state
        journal.drain(..).rev().for_each(|entry| {
            entry.revert(state, None, is_spurious_dragon_enabled);
        });
        // Perp state goes back to the start of the transaction too, in lock-step with the EVM
        // journal above: the byte overlay without re-applying its sticky writes (a discarded tx
        // loses even the signed-call replay burn), and the typed live store, whose undo log is
        // then released. Both stores are block-scoped and kept; only this tx's writes go.
        // Idempotent: a second call finds empty undo logs.
        perp.discard_tx();
        if let Some(s) = perp_live.as_mut() {
            s.rollback_to(0);
            s.release_tx();
        }
        // Call-scoped commitment log must be empty at this tx boundary; reset defensively.
        perp_commitment_log.clear();
        transient_storage.clear();
        *depth = 0;
        *precompile_call_target = None;
        logs.clear();
        *transaction_id += 1;

        // Clear coinbase address warming for next tx
        warm_addresses.clear_coinbase();
    }

    /// Take the [`EvmState`] and clears the journal by resetting it to initial state.
    ///
    /// Note: Precompile addresses and spec are preserved and initial state of
    /// warm_preloaded_addresses will contain precompiles addresses.
    #[inline]
    pub fn finalize(&mut self) -> EvmState {
        // Clears all field from JournalInner. Doing it this way to avoid
        // missing any field.
        let Self {
            state,
            transient_storage,
            logs,
            depth,
            journal,
            transaction_id,
            spec,
            warm_addresses,
            perp,
            perp_commitment_log,
            perp_live,
            precompile_call_target,
        } = self;
        // Spec is not changed. And it is always set again in execution.
        let _ = spec;
        // Live store is block-scoped like `perp.working` below — NOT cleared per-tx here; its
        // dirty set drains at the end-of-block `take_perp_delta` harvest. Only its tx-scoped undo
        // log is released (mirrors `perp.release_tx()`).
        if let Some(s) = perp_live.as_mut() {
            s.release_tx();
        }
        // Clear coinbase address warming for next tx
        warm_addresses.clear_coinbase();

        let state = mem::take(state);
        logs.clear();
        transient_storage.clear();

        // Perp data leaves the journal via `take_perp_delta`, never folded into the returned
        // `EvmState`, so it never enters the state trie.
        //
        // Crucially, do NOT clear `perp.working` here. `finalize` runs once PER TRANSACTION in
        // block execution — alloy-evm's block executor calls `transact` (= `transact_one` +
        // `finalize`) for every tx — whereas the perp overlay is BLOCK-scoped: it must accumulate
        // across the block's transactions until the end-of-block `take_perp_delta` harvest drains
        // it into the canonical off-trie store. Clearing it here dropped every committed tx's perp
        // write before it could be harvested (canonical_perp stayed empty forever). Only the
        // tx-scoped undo log is released, mirroring `commit_tx`, which already keeps `working`.
        perp.release_tx();
        // Call-scoped commitment log must be empty at this tx boundary; reset defensively.
        perp_commitment_log.clear();

        // clear journal and journal history.
        journal.clear();
        *depth = 0;
        *precompile_call_target = None;
        // reset transaction id.
        *transaction_id = 0;

        state
    }

    /// Return reference to state.
    #[inline]
    pub fn state(&mut self) -> &mut EvmState {
        &mut self.state
    }

    /// Sets SpecId.
    #[inline]
    pub fn set_spec_id(&mut self, spec: SpecId) {
        self.spec = spec;
    }

    /// Mark account as touched as only touched accounts will be added to state.
    /// This is especially important for state clear where touched empty accounts needs to
    /// be removed from state.
    #[inline]
    pub fn touch(&mut self, address: Address) {
        if let Some(account) = self.state.get_mut(&address) {
            Self::touch_account(&mut self.journal, address, account);
        }
    }

    /// Mark account as touched.
    #[inline]
    fn touch_account(journal: &mut Vec<ENTRY>, address: Address, account: &mut Account) {
        if !account.is_touched() {
            journal.push(ENTRY::account_touched(address));
            account.mark_touch();
        }
    }

    /// Returns the _loaded_ [Account] for the given address.
    ///
    /// This assumes that the account has already been loaded.
    ///
    /// # Panics
    ///
    /// Panics if the account has not been loaded and is missing from the state set.
    #[inline]
    pub fn account(&self, address: Address) -> &Account {
        self.state
            .get(&address)
            .expect("Account expected to be loaded") // Always assume that acc is already loaded
    }

    /// Set code and its hash to the account.
    ///
    /// Note: Assume account is warm and that hash is calculated from code.
    #[inline]
    pub fn set_code_with_hash(&mut self, address: Address, code: Bytecode, hash: B256) {
        let account = self.state.get_mut(&address).unwrap();
        Self::touch_account(&mut self.journal, address, account);

        self.journal.push(ENTRY::code_changed(address));

        account.info.code_hash = hash;
        account.info.code = Some(code);
    }

    /// Use it only if you know that acc is warm.
    ///
    /// Assume account is warm.
    ///
    /// In case of EIP-7702 code with zero address, the bytecode will be erased.
    #[inline]
    pub fn set_code(&mut self, address: Address, code: Bytecode) {
        if let Bytecode::Eip7702(eip7702_bytecode) = &code {
            if eip7702_bytecode.address().is_zero() {
                self.set_code_with_hash(address, Bytecode::default(), KECCAK_EMPTY);
                return;
            }
        }

        let hash = code.hash_slow();
        self.set_code_with_hash(address, code, hash)
    }

    /// Add journal entry for caller accounting.
    #[inline]
    pub fn caller_accounting_journal_entry(
        &mut self,
        address: Address,
        old_balance: U256,
        bump_nonce: bool,
    ) {
        // account balance changed.
        self.journal
            .push(ENTRY::balance_changed(address, old_balance));
        // account is touched.
        self.journal.push(ENTRY::account_touched(address));

        if bump_nonce {
            // nonce changed.
            self.journal.push(ENTRY::nonce_changed(address));
        }
    }

    /// Increments the balance of the account.
    ///
    /// Mark account as touched.
    #[inline]
    pub fn balance_incr<DB: Database>(
        &mut self,
        db: &mut DB,
        address: Address,
        balance: U256,
    ) -> Result<(), DB::Error> {
        let account = self.load_account(db, address)?.data;
        let old_balance = account.info.balance;
        account.info.balance = account.info.balance.saturating_add(balance);

        // march account as touched.
        if !account.is_touched() {
            account.mark_touch();
            self.journal.push(ENTRY::account_touched(address));
        }

        // add journal entry for balance increment.
        self.journal
            .push(ENTRY::balance_changed(address, old_balance));
        Ok(())
    }

    /// Decreases the balance of the account.
    ///
    /// Mark account as touched.
    #[inline]
    pub fn balance_decr<DB: Database>(
        &mut self,
        db: &mut DB,
        address: Address,
        balance: U256,
    ) -> Result<Option<TransferError>, DB::Error> {
        let account = self.load_account(db, address)?.data;
        let old_balance = account.info.balance;
        let Some(new_balance) = old_balance.checked_sub(balance) else {
            return Ok(Some(TransferError::OutOfFunds));
        };
        account.info.balance = new_balance;

        if !account.is_touched() {
            account.mark_touch();
            self.journal.push(ENTRY::account_touched(address));
        }

        self.journal
            .push(ENTRY::balance_changed(address, old_balance));
        Ok(None)
    }

    /// Increments the nonce of the account.
    #[inline]
    pub fn nonce_bump_journal_entry(&mut self, address: Address) {
        self.journal.push(ENTRY::nonce_changed(address));
    }

    /// Transfers balance from two accounts. Returns error if sender balance is not enough.
    #[inline]
    pub fn transfer<DB: Database>(
        &mut self,
        db: &mut DB,
        from: Address,
        to: Address,
        balance: U256,
    ) -> Result<Option<TransferError>, DB::Error> {
        if balance.is_zero() {
            self.load_account(db, to)?;
            let to_account = self.state.get_mut(&to).unwrap();
            Self::touch_account(&mut self.journal, to, to_account);
            return Ok(None);
        }
        // load accounts
        self.load_account(db, from)?;
        self.load_account(db, to)?;

        // sub balance from
        let from_account = self.state.get_mut(&from).unwrap();
        Self::touch_account(&mut self.journal, from, from_account);
        let from_balance = &mut from_account.info.balance;

        let Some(from_balance_decr) = from_balance.checked_sub(balance) else {
            return Ok(Some(TransferError::OutOfFunds));
        };
        *from_balance = from_balance_decr;

        // add balance to
        let to_account = &mut self.state.get_mut(&to).unwrap();
        Self::touch_account(&mut self.journal, to, to_account);
        let to_balance = &mut to_account.info.balance;
        let Some(to_balance_incr) = to_balance.checked_add(balance) else {
            return Ok(Some(TransferError::OverflowPayment));
        };
        *to_balance = to_balance_incr;
        // Overflow of U256 balance is not possible to happen on mainnet. We don't bother to return funds from from_acc.

        self.journal
            .push(ENTRY::balance_transfer(from, to, balance));

        Ok(None)
    }

    /// Creates account or returns false if collision is detected.
    ///
    /// There are few steps done:
    /// 1. Make created account warm loaded (AccessList) and this should
    ///    be done before subroutine checkpoint is created.
    /// 2. Check if there is collision of newly created account with existing one.
    /// 3. Mark created account as created.
    /// 4. Add fund to created account
    /// 5. Increment nonce of created account if SpuriousDragon is active
    /// 6. Decrease balance of caller account.
    ///
    /// # Panics
    ///
    /// Panics if the caller is not loaded inside the EVM state.
    /// This should have been done inside `create_inner`.
    #[inline]
    pub fn create_account_checkpoint(
        &mut self,
        caller: Address,
        target_address: Address,
        balance: U256,
        spec_id: SpecId,
    ) -> Result<JournalCheckpoint, TransferError> {
        // Enter subroutine
        let checkpoint = self.checkpoint();

        // Fetch balance of caller.
        let caller_balance = self.state.get(&caller).unwrap().info.balance;
        // Check if caller has enough balance to send to the created contract.
        if caller_balance < balance {
            self.checkpoint_revert(checkpoint);
            return Err(TransferError::OutOfFunds);
        }

        // Newly created account is present, as we just loaded it.
        let target_acc = self.state.get_mut(&target_address).unwrap();
        let last_journal = &mut self.journal;

        // New account can be created if:
        // Bytecode is not empty.
        // Nonce is not zero
        // Account is not precompile.
        if target_acc.info.code_hash != KECCAK_EMPTY || target_acc.info.nonce != 0 {
            self.checkpoint_revert(checkpoint);
            return Err(TransferError::CreateCollision);
        }

        // set account status to create.
        let is_created_globally = target_acc.mark_created_locally();

        // this entry will revert set nonce.
        last_journal.push(ENTRY::account_created(target_address, is_created_globally));
        target_acc.info.code = None;
        // EIP-161: State trie clearing (invariant-preserving alternative)
        if spec_id.is_enabled_in(SPURIOUS_DRAGON) {
            // nonce is going to be reset to zero in AccountCreated journal entry.
            target_acc.info.nonce = 1;
        }

        // touch account. This is important as for pre SpuriousDragon account could be
        // saved even empty.
        Self::touch_account(last_journal, target_address, target_acc);

        // Add balance to created account, as we already have target here.
        let Some(new_balance) = target_acc.info.balance.checked_add(balance) else {
            self.checkpoint_revert(checkpoint);
            return Err(TransferError::OverflowPayment);
        };
        target_acc.info.balance = new_balance;

        // safe to decrement for the caller as balance check is already done.
        self.state.get_mut(&caller).unwrap().info.balance -= balance;

        // add journal entry of transferred balance
        last_journal.push(ENTRY::balance_transfer(caller, target_address, balance));

        Ok(checkpoint)
    }

    /// Makes a checkpoint that in case of Revert can bring back state to this point.
    #[inline]
    pub fn checkpoint(&mut self) -> JournalCheckpoint {
        let checkpoint = JournalCheckpoint {
            log_i: self.logs.len(),
            journal_i: self.journal.len(),
            perp_commitment_log_len: self.perp_commitment_log.len(),
            perp_undo_i: self.perp.undo_len(),
            // No live store yet → 0 and no savepoint: a store installed later starts with an
            // empty undo log, so `rollback_to(0)` undoes exactly what was written after this
            // checkpoint (`perp_live_init` asserts the empty log).
            perp_live_undo_i: self.perp_live.as_mut().map_or(0, |s| s.savepoint()),
        };
        self.depth += 1;
        checkpoint
    }

    /// Commits the checkpoint.
    #[inline]
    pub fn checkpoint_commit(&mut self) {
        self.depth -= 1;
    }

    /// Reverts all changes to state until given checkpoint.
    #[inline]
    pub fn checkpoint_revert(&mut self, checkpoint: JournalCheckpoint) {
        let is_spurious_dragon_enabled = self.spec.is_enabled_in(SPURIOUS_DRAGON);
        let state = &mut self.state;
        let transient_storage = &mut self.transient_storage;
        self.depth -= 1;
        self.logs.truncate(checkpoint.log_i);

        // iterate over last N journals sets and revert our global state
        if checkpoint.journal_i < self.journal.len() {
            self.journal
                .drain(checkpoint.journal_i..)
                .rev()
                .for_each(|entry| {
                    entry.revert(state, Some(transient_storage), is_spurious_dragon_enabled);
                });
        }

        // Off-trie PerpDEX state reverts in lock-step: the byte overlay undoes its writes since
        // the checkpoint and then re-applies the sticky ones among them (the signed-call replay
        // burn survives); the typed live store undoes its writes since its savepoint.
        self.perp.rollback_to(checkpoint.perp_undo_i);
        if let Some(s) = self.perp_live.as_mut() {
            s.rollback_to(checkpoint.perp_live_undo_i);
        }

        // Truncate the per-call commitment log back to its checkpoint length, dropping the framed
        // writes appended after the checkpoint so the call-exit hash stays consistent with the
        // reverted overlay. The log is append-only within a call, so a length truncate suffices.
        self.perp_commitment_log
            .truncate(checkpoint.perp_commitment_log_len);
    }

    /// Performs selfdestruct action.
    /// Transfers balance from address to target. Check if target exist/is_cold
    ///
    /// Note: Balance will be lost if address and target are the same BUT when
    /// current spec enables Cancun, this happens only when the account associated to address
    /// is created in the same tx
    ///
    /// # References:
    ///  * <https://github.com/ethereum/go-ethereum/blob/141cd425310b503c5678e674a8c3872cf46b7086/core/vm/instructions.go#L832-L833>
    ///  * <https://github.com/ethereum/go-ethereum/blob/141cd425310b503c5678e674a8c3872cf46b7086/core/state/statedb.go#L449>
    ///  * <https://eips.ethereum.org/EIPS/eip-6780>
    #[inline]
    pub fn selfdestruct<DB: Database>(
        &mut self,
        db: &mut DB,
        address: Address,
        target: Address,
    ) -> Result<StateLoad<SelfDestructResult>, DB::Error> {
        let spec = self.spec;
        let account_load = self.load_account(db, target)?;
        let is_cold = account_load.is_cold;
        let is_empty = account_load.state_clear_aware_is_empty(spec);

        if address != target {
            // Both accounts are loaded before this point, `address` as we execute its contract.
            // and `target` at the beginning of the function.
            let acc_balance = self.state.get(&address).unwrap().info.balance;

            let target_account = self.state.get_mut(&target).unwrap();
            Self::touch_account(&mut self.journal, target, target_account);
            target_account.info.balance += acc_balance;
        }

        let acc = self.state.get_mut(&address).unwrap();
        let balance = acc.info.balance;

        let destroyed_status = if !acc.is_selfdestructed() {
            SelfdestructionRevertStatus::GloballySelfdestroyed
        } else if !acc.is_selfdestructed_locally() {
            SelfdestructionRevertStatus::LocallySelfdestroyed
        } else {
            SelfdestructionRevertStatus::RepeatedSelfdestruction
        };

        let is_cancun_enabled = spec.is_enabled_in(CANCUN);

        // EIP-6780 (Cancun hard-fork): selfdestruct only if contract is created in the same tx
        let journal_entry = if acc.is_created_locally() || !is_cancun_enabled {
            acc.mark_selfdestructed_locally();
            acc.info.balance = U256::ZERO;
            Some(ENTRY::account_destroyed(
                address,
                target,
                destroyed_status,
                balance,
            ))
        } else if address != target {
            acc.info.balance = U256::ZERO;
            Some(ENTRY::balance_transfer(address, target, balance))
        } else {
            // State is not changed:
            // * if we are after Cancun upgrade and
            // * Selfdestruct account that is created in the same transaction and
            // * Specify the target is same as selfdestructed account. The balance stays unchanged.
            None
        };

        if let Some(entry) = journal_entry {
            self.journal.push(entry);
        };

        Ok(StateLoad {
            data: SelfDestructResult {
                had_value: !balance.is_zero(),
                target_exists: !is_empty,
                previously_destroyed: destroyed_status
                    == SelfdestructionRevertStatus::RepeatedSelfdestruction,
            },
            is_cold,
        })
    }

    /// Loads account into memory. return if it is cold or warm accessed
    #[inline]
    pub fn load_account<DB: Database>(
        &mut self,
        db: &mut DB,
        address: Address,
    ) -> Result<StateLoad<&mut Account>, DB::Error> {
        self.load_account_optional(db, address, false, [])
    }

    /// Loads account into memory. If account is EIP-7702 type it will additionally
    /// load delegated account.
    ///
    /// It will mark both this and delegated account as warm loaded.
    ///
    /// Returns information about the account (If it is empty or cold loaded) and if present the information
    /// about the delegated account (If it is cold loaded).
    #[inline]
    pub fn load_account_delegated<DB: Database>(
        &mut self,
        db: &mut DB,
        address: Address,
    ) -> Result<StateLoad<AccountLoad>, DB::Error> {
        let spec = self.spec;
        let is_eip7702_enabled = spec.is_enabled_in(SpecId::PRAGUE);
        let account = self.load_account_optional(db, address, is_eip7702_enabled, [])?;
        let is_empty = account.state_clear_aware_is_empty(spec);

        let mut account_load = StateLoad::new(
            AccountLoad {
                is_delegate_account_cold: None,
                is_empty,
            },
            account.is_cold,
        );

        // load delegate code if account is EIP-7702
        if let Some(Bytecode::Eip7702(code)) = &account.info.code {
            let address = code.address();
            let delegate_account = self.load_account(db, address)?;
            account_load.data.is_delegate_account_cold = Some(delegate_account.is_cold);
        }

        Ok(account_load)
    }

    /// Loads account and its code. If account is already loaded it will load its code.
    ///
    /// It will mark account as warm loaded. If not existing Database will be queried for data.
    ///
    /// In case of EIP-7702 delegated account will not be loaded,
    /// [`Self::load_account_delegated`] should be used instead.
    #[inline]
    pub fn load_code<DB: Database>(
        &mut self,
        db: &mut DB,
        address: Address,
    ) -> Result<StateLoad<&mut Account>, DB::Error> {
        self.load_account_optional(db, address, true, [])
    }

    /// Loads account. If account is already loaded it will be marked as warm.
    #[inline]
    pub fn load_account_optional<DB: Database>(
        &mut self,
        db: &mut DB,
        address: Address,
        load_code: bool,
        storage_keys: impl IntoIterator<Item = StorageKey>,
    ) -> Result<StateLoad<&mut Account>, DB::Error> {
        let load = match self.state.entry(address) {
            Entry::Occupied(entry) => {
                let account = entry.into_mut();
                let is_cold = account.mark_warm_with_transaction_id(self.transaction_id);
                // if it is colad loaded we need to clear local flags that can interact with selfdestruct
                if is_cold {
                    // if it is cold loaded and we have selfdestructed locally it means that
                    // account was selfdestructed in previous transaction and we need to clear its information and storage.
                    if account.is_selfdestructed_locally() {
                        account.selfdestruct();
                        account.unmark_selfdestructed_locally();
                    }
                    // unmark locally created
                    account.unmark_created_locally();
                }
                StateLoad {
                    data: account,
                    is_cold,
                }
            }
            Entry::Vacant(vac) => {
                let account = if let Some(account) = db.basic(address)? {
                    account.into()
                } else {
                    Account::new_not_existing(self.transaction_id)
                };

                // Precompiles among some other account(coinbase included) are warm loaded so we need to take that into account
                let is_cold = self.warm_addresses.is_cold(&address);

                StateLoad {
                    data: vac.insert(account),
                    is_cold,
                }
            }
        };

        // journal loading of cold account.
        if load.is_cold {
            self.journal.push(ENTRY::account_warmed(address));
        }
        if load_code {
            let info = &mut load.data.info;
            if info.code.is_none() {
                let code = if info.code_hash == KECCAK_EMPTY {
                    Bytecode::default()
                } else {
                    db.code_by_hash(info.code_hash)?
                };
                info.code = Some(code);
            }
        }

        for storage_key in storage_keys.into_iter() {
            sload_with_account(
                load.data,
                db,
                &mut self.journal,
                self.transaction_id,
                address,
                storage_key,
            )?;
        }
        Ok(load)
    }

    /// Loads storage slot.
    ///
    /// # Panics
    ///
    /// Panics if the account is not present in the state.
    #[inline]
    pub fn sload<DB: Database>(
        &mut self,
        db: &mut DB,
        address: Address,
        key: StorageKey,
    ) -> Result<StateLoad<StorageValue>, DB::Error> {
        // assume acc is warm
        let account = self.state.get_mut(&address).unwrap();
        // only if account is created in this tx we can assume that storage is empty.
        sload_with_account(
            account,
            db,
            &mut self.journal,
            self.transaction_id,
            address,
            key,
        )
    }

    /// Stores storage slot.
    ///
    /// And returns (original,present,new) slot value.
    ///
    /// **Note**: Account should already be present in our state.
    #[inline]
    pub fn sstore<DB: Database>(
        &mut self,
        db: &mut DB,
        address: Address,
        key: StorageKey,
        new: StorageValue,
    ) -> Result<StateLoad<SStoreResult>, DB::Error> {
        // assume that acc exists and load the slot.
        let present = self.sload(db, address, key)?;
        let acc = self.state.get_mut(&address).unwrap();

        // if there is no original value in dirty return present value, that is our original.
        let slot = acc.storage.get_mut(&key).unwrap();

        // new value is same as present, we don't need to do anything
        if present.data == new {
            return Ok(StateLoad::new(
                SStoreResult {
                    original_value: slot.original_value(),
                    present_value: present.data,
                    new_value: new,
                },
                present.is_cold,
            ));
        }

        self.journal
            .push(ENTRY::storage_changed(address, key, present.data));
        // insert value into present state.
        slot.present_value = new;
        Ok(StateLoad::new(
            SStoreResult {
                original_value: slot.original_value(),
                present_value: present.data,
                new_value: new,
            },
            present.is_cold,
        ))
    }

    /// Read transient storage tied to the account.
    ///
    /// EIP-1153: Transient storage opcodes
    #[inline]
    pub fn tload(&mut self, address: Address, key: StorageKey) -> StorageValue {
        self.transient_storage
            .get(&(address, key))
            .copied()
            .unwrap_or_default()
    }

    /// Store transient storage tied to the account.
    ///
    /// If values is different add entry to the journal
    /// so that old state can be reverted if that action is needed.
    ///
    /// EIP-1153: Transient storage opcodes
    #[inline]
    pub fn tstore(&mut self, address: Address, key: StorageKey, new: StorageValue) {
        let had_value = if new.is_zero() {
            // if new values is zero, remove entry from transient storage.
            // if previous values was some insert it inside journal.
            // If it is none nothing should be inserted.
            self.transient_storage.remove(&(address, key))
        } else {
            // insert values
            let previous_value = self
                .transient_storage
                .insert((address, key), new)
                .unwrap_or_default();

            // check if previous value is same
            if previous_value != new {
                // if it is different, insert previous values inside journal.
                Some(previous_value)
            } else {
                None
            }
        };

        if let Some(had_value) = had_value {
            // insert in journal only if value was changed.
            self.journal
                .push(ENTRY::transient_storage_changed(address, key, had_value));
        }
    }

    /// Pushes log into subroutine.
    #[inline]
    pub fn log(&mut self, log: Log) {
        self.logs.push(log);
    }
}

/// Loads storage slot with account.
#[inline]
pub fn sload_with_account<DB: Database, ENTRY: JournalEntryTr>(
    account: &mut Account,
    db: &mut DB,
    journal: &mut Vec<ENTRY>,
    transaction_id: usize,
    address: Address,
    key: StorageKey,
) -> Result<StateLoad<StorageValue>, DB::Error> {
    let is_newly_created = account.is_created();
    let (value, is_cold) = match account.storage.entry(key) {
        Entry::Occupied(occ) => {
            let slot = occ.into_mut();
            let is_cold = slot.mark_warm_with_transaction_id(transaction_id);
            (slot.present_value, is_cold)
        }
        Entry::Vacant(vac) => {
            // if storage was cleared, we don't need to ping db.
            let value = if is_newly_created {
                StorageValue::ZERO
            } else {
                db.storage(address, key)?
            };

            vac.insert(EvmStorageSlot::new(value, transaction_id));

            (value, true)
        }
    };

    if is_cold {
        // add it to journal as cold loaded.
        journal.push(ENTRY::storage_warmed(address, key));
    }

    Ok(StateLoad::new(value, is_cold))
}

#[cfg(test)]
mod perp_tests {
    use super::JournalInner;
    use crate::journal::JournalEntry;
    use context_interface::journaled_state::{PerpDelta, PerpDeltaEntry, PerpStore};
    use primitives::{HashMap, HashSet, B256};
    use std::{boxed::Box, vec::Vec};

    fn new_inner() -> JournalInner<JournalEntry> {
        JournalInner::new()
    }

    fn k(n: u8) -> B256 {
        B256::repeat_byte(n)
    }

    /// A minimal [`PerpStore`]: a value map with a dirty set and an undo log of
    /// `(key, previous value, was dirty)`. Stands in for the precompile's typed store, which this
    /// crate cannot name.
    #[derive(Debug, Clone, Default)]
    struct FakeStore {
        values: HashMap<B256, Vec<u8>>,
        dirty: HashSet<B256>,
        undo: Vec<(B256, Option<Vec<u8>>, bool)>,
        writes: u64,
    }

    impl FakeStore {
        fn set(&mut self, key: B256, v: Vec<u8>) {
            let was_dirty = !self.dirty.insert(key);
            let prev = self.values.insert(key, v);
            self.undo.push((key, prev, was_dirty));
            self.writes += 1;
        }
    }

    impl PerpStore for FakeStore {
        fn take_delta(&mut self) -> PerpDelta {
            let mut out = PerpDelta::default();
            for key in self.dirty.drain() {
                let bytes = self.values.get(&key).cloned().unwrap_or_default();
                out.insert(key, PerpDeltaEntry { decoded: None, bytes });
            }
            self.undo.clear();
            out
        }
        fn clone_box(&self) -> Box<dyn PerpStore> {
            Box::new(self.clone())
        }
        fn as_any_mut(&mut self) -> &mut dyn core::any::Any {
            self
        }
        fn write_count(&self) -> u64 {
            self.writes
        }
        fn savepoint(&mut self) -> usize {
            self.undo.len()
        }
        fn rollback_to(&mut self, pos: usize) {
            while self.undo.len() > pos {
                let (key, prev, was_dirty) = self.undo.pop().unwrap();
                match prev {
                    Some(v) => self.values.insert(key, v),
                    None => self.values.remove(&key),
                };
                if !was_dirty {
                    self.dirty.remove(&key);
                }
            }
        }
        fn release_tx(&mut self) {
            self.undo.clear();
        }
        fn undo_len(&self) -> usize {
            self.undo.len()
        }
    }

    /// The installed fake store (installs one on first use, as the precompile does).
    fn live(j: &mut JournalInner<JournalEntry>) -> &mut FakeStore {
        if j.perp_live.is_none() {
            j.perp_live_init(Box::new(FakeStore::default()));
        }
        j.perp_live_get_mut()
            .unwrap()
            .as_any_mut()
            .downcast_mut::<FakeStore>()
            .unwrap()
    }

    fn live_get(j: &mut JournalInner<JournalEntry>, key: B256) -> Option<Vec<u8>> {
        live(j).values.get(&key).cloned()
    }

    #[test]
    fn perp_writes_revert_with_the_checkpoint() {
        let mut j = new_inner();
        j.perp_store(k(1), vec![1, 2, 3]);
        j.commit_tx();

        let cp = j.checkpoint();
        j.perp_store(k(1), vec![9, 9]);
        j.checkpoint_revert(cp);

        // The write is undone: back to the value committed by the earlier tx.
        assert_eq!(j.perp_get_overlay(k(1)), Some(vec![1u8, 2, 3]));
        assert_eq!(j.depth, 0);
    }

    #[test]
    fn a_new_key_is_removed_by_the_checkpoint_revert() {
        // A key first written inside the reverted frame goes back to "not written this block",
        // so reads fall through to the committed store again (not a resident delete).
        let mut j = new_inner();
        let cp = j.checkpoint();
        j.perp_store(k(2), vec![5]);
        j.checkpoint_revert(cp);
        assert_eq!(j.perp_get_overlay(k(2)), None);
        assert!(!j.perp_has_overlay(k(2)));
    }

    #[test]
    fn discard_tx_rolls_back_the_whole_tx() {
        // Writes inside committed nested frames, plus a sticky write: discard_tx drops them all
        // (only a discarded tx loses the sticky replay burn), on both tiers, without panicking.
        let mut j = new_inner();
        j.perp_store(k(1), vec![1]);
        live(&mut j).set(k(10), vec![10]);
        j.commit_tx();

        let outer = j.checkpoint();
        j.perp_store(k(1), vec![2]);
        live(&mut j).set(k(10), vec![11]);
        let inner = j.checkpoint();
        j.perp_store_sticky(k(3), vec![3]);
        j.perp_store(k(4), vec![4]);
        live(&mut j).set(k(11), vec![12]);
        let _ = (outer, inner);
        j.checkpoint_commit();
        j.checkpoint_commit();
        assert!(j.perp_undo_len() > 0);

        j.discard_tx();
        assert_eq!(j.perp_get_overlay(k(1)), Some(vec![1u8]));
        assert_eq!(j.perp_get_overlay(k(3)), None, "the sticky write is discarded too");
        assert_eq!(j.perp_get_overlay(k(4)), None);
        assert_eq!(live_get(&mut j, k(10)), Some(vec![10u8]));
        assert_eq!(live_get(&mut j, k(11)), None);
        assert_eq!(j.perp_undo_len(), 0);
        // Idempotent.
        j.discard_tx();
        assert_eq!(j.perp_get_overlay(k(1)), Some(vec![1u8]));
        let delta = j.take_perp_delta();
        let keys: HashSet<B256> = delta.keys().copied().collect();
        assert_eq!(keys, [k(1), k(10)].into_iter().collect(), "no spurious delta key");
    }

    #[test]
    fn discard_tx_without_perp_writes_preserves_committed_baseline() {
        let mut j = new_inner();
        // tx1 writes a baseline value and commits at the tx boundary.
        j.perp_store(k(1), vec![1]);
        j.commit_tx();
        // tx2 makes NO perp writes and is discarded — fine, and the baseline survives.
        j.discard_tx();
        assert_eq!(j.perp_get_overlay(k(1)), Some(vec![1u8]));
    }

    #[test]
    fn commit_tx_preserves_working_and_releases_the_undo_log() {
        let mut j = new_inner();
        let cp = j.checkpoint();
        j.perp_store(k(1), vec![1]);
        live(&mut j).set(k(10), vec![10]);
        j.checkpoint_commit();
        j.commit_tx();
        // Working survives across the tx boundary (intra-block visibility).
        assert_eq!(j.perp_get_overlay(k(1)), Some(vec![1u8]));
        assert_eq!(j.perp.undo_len(), 0, "the tx's undo log is released");
        assert_eq!(j.perp_undo_len(), 0, "on both tiers");
        // A stale checkpoint from the committed tx can no longer undo its writes.
        j.depth += 1;
        j.checkpoint_revert(cp);
        assert_eq!(j.perp_get_overlay(k(1)), Some(vec![1u8]));
        assert_eq!(live_get(&mut j, k(10)), Some(vec![10u8]));
        // Nor can a discard of the NEXT tx.
        j.discard_tx();
        assert_eq!(j.perp_get_overlay(k(1)), Some(vec![1u8]));
        assert_eq!(live_get(&mut j, k(10)), Some(vec![10u8]));
    }

    #[test]
    fn every_tx_boundary_releases_the_overlay_undo_log() {
        let mut j = new_inner();
        j.perp_store(k(1), vec![1]);
        j.perp_store_sticky(k(2), vec![2]);
        assert_eq!(j.perp.undo_len(), 2);
        assert_eq!((j.perp_write_count(), j.perp_sticky_write_count()), (2, 1));
        j.commit_tx();
        assert_eq!(j.perp.undo_len(), 0);
        // A tx with no perp write may be discarded (the undo log is empty).
        j.discard_tx();
        j.perp_store(k(3), vec![3]);
        let _ = j.finalize();
        assert_eq!(j.perp.undo_len(), 0);
        j.perp_store_sticky(k(4), vec![4]);
        let delta = j.take_perp_delta();
        assert_eq!(delta.len(), 4);
        assert_eq!(j.perp.undo_len(), 0);
        assert_eq!((j.perp_write_count(), j.perp_sticky_write_count()), (4, 2), "monotonic");
    }

    #[test]
    fn take_perp_delta_returns_net_writes_and_drains() {
        let mut j = new_inner();
        j.perp_store(k(1), vec![1]);
        j.perp_store(k(1), vec![2]); // last write wins
        j.perp_store(k(3), vec![]); // empty value = delete marker
        let delta = j.take_perp_delta();
        assert_eq!(delta.get(&k(1)).map(|e| &e.bytes), Some(&vec![2u8]));
        assert_eq!(delta.get(&k(3)).map(|e| &e.bytes), Some(&Vec::<u8>::new()));
        assert_eq!(delta.len(), 2);
        assert!(j.perp.0.is_empty());
        assert_eq!(j.perp.undo_len(), 0);
    }

    #[test]
    fn take_perp_delta_after_a_revert_excludes_the_reverted_keys() {
        let mut j = new_inner();
        j.perp_store(k(1), vec![1]);
        live(&mut j).set(k(10), vec![10]);
        let cp = j.checkpoint();
        j.perp_store(k(1), vec![2]);
        j.perp_store(k(2), vec![2]);
        live(&mut j).set(k(10), vec![11]);
        live(&mut j).set(k(11), vec![11]);
        j.checkpoint_revert(cp);
        let delta = j.take_perp_delta();
        assert_eq!(delta.len(), 2, "only the keys written before the checkpoint");
        assert_eq!(delta.get(&k(1)).map(|e| &e.bytes), Some(&vec![1u8]));
        assert_eq!(delta.get(&k(10)).map(|e| &e.bytes), Some(&vec![10u8]));
    }

    // (Stage C) The deferred-`Struct` overlay tests (perp_store_struct_defers_serialization,
    // perp_store_struct_survives_checkpoint_revert, perp_get_struct_mut_mutates_in_place_commit_only)
    // were removed with the dyn-Any Struct tier. The byte-tier overlay behavior they shared
    // (checkpoint revert, per-tx finalize, take_delta drain) is covered by the
    // perp_store/perp_get_overlay tests in this module; the typed live store has its own tests.

    #[test]
    fn finalize_excludes_perp_from_state_but_preserves_block_overlay() {
        let mut j = new_inner();
        j.perp_store(k(1), vec![7]);
        let state = j.finalize();
        // Perp data is NOT folded into the returned EvmState (it stays off the trie)...
        assert!(state.is_empty());
        // ...but `finalize` runs PER TX in block execution, so it must NOT wipe the block-scoped
        // overlay; the write survives for the end-of-block `take_perp_delta` harvest.
        assert_eq!(j.perp.get_bytes(k(1)), Some(vec![7u8]));
        // The tx-scoped undo log is still released.
        assert_eq!(j.perp.undo_len(), 0);
    }

    /// Regression for the canonical_perp persistence bug: the block executor runs
    /// `transact` (= `transact_one` + `finalize`) per tx, so perp writes must accumulate across
    /// per-tx `finalize` calls and be harvested by the block-end `take_perp_delta` — otherwise a
    /// committed `initAdmin` write is dropped and every later reader sees an empty store.
    #[test]
    fn perp_writes_survive_per_tx_finalize_until_block_harvest() {
        let mut j = new_inner();
        // tx 1: write admin, then finalize (as `transact` does after the handler's commit_tx).
        j.perp_store(k(1), vec![0xAA]);
        let _ = j.finalize();
        // tx 2: write a market, then finalize.
        j.perp_store(k(2), vec![0xBB]);
        let _ = j.finalize();
        // End of block: harvest. Both committed writes must be present.
        let delta = j.take_perp_delta();
        assert_eq!(delta.get(&k(1)).map(|e| &e.bytes), Some(&vec![0xAAu8]));
        assert_eq!(delta.get(&k(2)).map(|e| &e.bytes), Some(&vec![0xBBu8]));
        assert_eq!(delta.len(), 2);
        // Drained after harvest.
        assert!(j.perp.0.is_empty());
    }

    #[test]
    fn nested_checkpoint_revert_restores_each_level() {
        let mut j = new_inner();
        let outer = j.checkpoint();
        j.perp_store(k(1), vec![10]);
        live(&mut j).set(k(10), vec![10]);
        let inner = j.checkpoint();
        j.perp_store(k(1), vec![11]);
        j.perp_store(k(2), vec![20]);
        live(&mut j).set(k(10), vec![11]);

        j.checkpoint_revert(inner);
        assert_eq!(j.perp_get_overlay(k(1)), Some(vec![10u8]));
        assert_eq!(j.perp_get_overlay(k(2)), None);
        assert_eq!(live_get(&mut j, k(10)), Some(vec![10u8]));

        j.checkpoint_revert(outer);
        assert_eq!(j.perp_get_overlay(k(1)), None);
        assert_eq!(live_get(&mut j, k(10)), None);
        assert_eq!(j.depth, 0);
        assert_eq!(j.perp_undo_len(), 0);
    }

    #[test]
    fn a_live_store_installed_after_the_checkpoint_is_rolled_back_by_it() {
        // The precompile installs the live store on first touch, which can be AFTER the frame's
        // (and the call shell's) checkpoint: that checkpoint recorded 0 and opened no savepoint.
        let mut j = new_inner();
        assert!(j.perp_live.is_none());
        let cp = j.checkpoint();
        assert_eq!(cp.perp_live_undo_i, 0);
        live(&mut j).set(k(10), vec![1]);
        let inner = j.checkpoint();
        live(&mut j).set(k(11), vec![2]);
        let _ = inner;
        j.checkpoint_commit();
        j.checkpoint_revert(cp);
        assert_eq!(live_get(&mut j, k(10)), None);
        assert_eq!(live_get(&mut j, k(11)), None);
        assert!(j.take_perp_delta().is_empty());
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "non-empty undo log")]
    fn installing_a_live_store_with_an_undo_log_is_refused() {
        let mut s = FakeStore::default();
        s.set(k(1), vec![1]);
        let mut j = new_inner();
        j.perp_live_init(Box::new(s));
    }

    #[test]
    fn sticky_writes_survive_reverts_and_are_lost_only_with_the_tx() {
        let mut j = new_inner();
        j.perp_store(k(1), vec![0]);
        j.commit_tx();

        // Survives a single revert, and a non-sticky write after it is undone.
        let cp = j.checkpoint();
        j.perp_store(k(2), vec![1]);
        j.perp_store_sticky(k(1), vec![1]);
        j.perp_store(k(3), vec![1]);
        j.checkpoint_revert(cp);
        assert_eq!(j.perp_get_overlay(k(1)), Some(vec![1u8]));
        assert_eq!(j.perp_get_overlay(k(2)), None);
        assert_eq!(j.perp_get_overlay(k(3)), None);

        // Survives a nested revert and the outer one, replayed in order (last write wins).
        let outer = j.checkpoint();
        let inner = j.checkpoint();
        j.perp_store_sticky(k(4), vec![1]);
        j.perp_store_sticky(k(4), vec![2]);
        j.checkpoint_revert(inner);
        assert_eq!(j.perp_get_overlay(k(4)), Some(vec![2u8]));
        j.checkpoint_revert(outer);
        assert_eq!(j.perp_get_overlay(k(4)), Some(vec![2u8]));
        // The counters do not move on a replay.
        assert_eq!((j.perp_write_count(), j.perp_sticky_write_count()), (6, 3));

        // commit_tx keeps them.
        j.commit_tx();
        assert_eq!(j.perp_get_overlay(k(4)), Some(vec![2u8]));

        // discard_tx drops them.
        let cp = j.checkpoint();
        j.perp_store_sticky(k(5), vec![5]);
        j.checkpoint_revert(cp);
        assert_eq!(j.perp_get_overlay(k(5)), Some(vec![5u8]));
        j.discard_tx();
        assert_eq!(j.perp_get_overlay(k(5)), None);
        assert_eq!(j.perp_get_overlay(k(4)), Some(vec![2u8]), "earlier txs keep theirs");
    }

    /// Property test: under an arbitrary sequence of store / sticky store / checkpoint /
    /// checkpoint_commit / checkpoint_revert / commit_tx / discard_tx operations, the perp overlay
    /// and a live store equal a reference model that snapshots at every checkpoint and, on revert,
    /// becomes that snapshot plus the sticky writes made since it, in order; discard_tx resets it
    /// to the tx-start snapshot. Dependency-free (xorshift PRNG, fixed seed → reproducible).
    #[test]
    fn fuzz_overlay_matches_reference_model_under_nested_checkpoints() {
        type Map = HashMap<B256, Vec<u8>>;

        /// One open checkpoint: the journal token, the model's maps at that point, and the
        /// sticky writes made since (replayed onto the snapshot on revert).
        struct Open {
            cp: context_interface::journaled_state::JournalCheckpoint,
            overlay: Map,
            live: Map,
            sticky: Vec<(B256, Vec<u8>)>,
        }

        let mut j = new_inner();
        let mut overlay: Map = Map::default();
        let mut live_model: Map = Map::default();
        // The tx-start snapshot (what discard_tx restores).
        let mut tx_start: (Map, Map) = (Map::default(), Map::default());
        let mut open: Vec<Open> = Vec::new();

        // Deterministic xorshift64 PRNG.
        let mut s: u64 = 0x9E3779B97F4A7C15;
        let mut rng = || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };

        let probe: Vec<B256> = (0..6u8).map(k).collect();

        for step in 0..20_000 {
            match rng() % 12 {
                // store (overlay)
                0..=2 => {
                    let key = k((rng() % 6) as u8);
                    let val = vec![(rng() % 251) as u8; (rng() % 4) as usize];
                    j.perp_store(key, val.clone());
                    overlay.insert(key, val);
                }
                // sticky store (overlay)
                3 => {
                    let key = k((rng() % 6) as u8);
                    let val = vec![(rng() % 251) as u8; 1 + (rng() % 3) as usize];
                    j.perp_store_sticky(key, val.clone());
                    overlay.insert(key, val.clone());
                    for o in open.iter_mut() {
                        o.sticky.push((key, val.clone()));
                    }
                }
                // live store write
                4 | 5 => {
                    let key = k((rng() % 6) as u8);
                    let val = vec![(rng() % 251) as u8; 1 + (rng() % 3) as usize];
                    live(&mut j).set(key, val.clone());
                    live_model.insert(key, val);
                }
                // checkpoint
                6 | 7 => {
                    let cp = j.checkpoint();
                    open.push(Open {
                        cp,
                        overlay: overlay.clone(),
                        live: live_model.clone(),
                        sticky: Vec::new(),
                    });
                }
                // checkpoint_commit: keep changes; the sticky writes stay pending for the
                // enclosing checkpoints (already recorded there).
                8 => {
                    if open.pop().is_some() {
                        j.checkpoint_commit();
                    }
                }
                // checkpoint_revert
                9 | 10 => {
                    if let Some(o) = open.pop() {
                        j.checkpoint_revert(o.cp);
                        overlay = o.overlay;
                        for (key, val) in o.sticky {
                            overlay.insert(key, val);
                        }
                        live_model = o.live;
                    }
                }
                // tx boundary: commit_tx or discard_tx (closes every open checkpoint)
                _ => {
                    open.clear();
                    if rng() % 2 == 0 {
                        j.commit_tx();
                    } else {
                        j.discard_tx();
                        overlay = tx_start.0.clone();
                        live_model = tx_start.1.clone();
                    }
                    tx_start = (overlay.clone(), live_model.clone());
                    assert_eq!(j.perp_undo_len(), 0);
                }
            }

            // Invariant: both tiers == the reference model for all probe keys.
            for key in &probe {
                assert_eq!(
                    j.perp_get_overlay(*key),
                    overlay.get(key).cloned(),
                    "overlay diverged from the reference model at key {key:?}, step {step}"
                );
                let got = if j.perp_live.is_some() { live_get(&mut j, *key) } else { None };
                assert_eq!(
                    got,
                    live_model.get(key).cloned(),
                    "live store diverged from the reference model at key {key:?}, step {step}"
                );
            }
        }
    }
}
