//! Storage helpers for the PerpDEX precompile.

pub use perp_core::keys;

use crate::host::PerpHost;
use context_interface::journaled_state::PerpDelta;
use context_interface::JournalTr;
use primitives::{Address, B256};
// The storage test modules (`use super::*`) read `U256` through here; the module itself no longer
// does since the ERC-20 balance helpers left with the custody vault round.
#[cfg(test)]
use primitives::U256;
use serde::Deserialize;

use crate::PERP_DEX_ADDRESS;
use crate::{
        errors::{perp_err, perp_invariant_err},
    types::{
        AccountUpdateReason, ApiKey, FundingState, GlobalTradingState, IndexModeState,
        IndexPriceHistory, IndexPriceState, Market,
        MarketHot, Order, OrderEntry, PendingAdmin, PendingIfWithdrawal, PendingVaultChange,
        PerpPosition,
        PremiumIndexAccumulator, PriceBasisEwma, PriceBasisWindow, Side, TradingStatus,
        UserAccount, UserFeeRates, WithdrawalWindow, MAX_USER_MARKETS,
    },
    PerpError,
};

use keys::{
    account_key, admin_key, api_key_ids_key, api_key_key, ask_level_key, ask_prices_key,
    bid_level_key, bid_prices_key, commitment_slot, cross_legs_key, fee_recipient_key,
    funding_state_key, global_status_key, guardian_key, index_mode_state_key,
    index_price_history_key,
    index_price_state_key, insurance_fund_key, market_fee_total_key, max_maker_rebate_key,
    market_hot_key, market_key, market_manager_key, oracle_key, order_key, pending_admin_key,
    pending_if_withdrawal_key, pending_vault_key, position_key,
    position_registry_key, premium_accumulator_key, price_basis_ewma_key, price_basis_window_key,
    algo_down_level_key, algo_down_prices_key, algo_up_level_key, algo_up_prices_key,
    trade_count_key, user_algo_orders_key, user_buy_orders_key, user_markets_key,
    user_sell_orders_key, vault_key, withdrawal_limit_key,
};

// Canonical codec + block commitment live in `perp_core`; re-exported so in-crate callers
// (and the bench harness) keep their `storage::encode`-style paths.
pub use perp_core::codec::{
    decode, encode, encode_compact_i128, encode_compact_u128, pack_level, unpack_level,
    unpack_order_ids, LevelBlob,
};
pub use perp_core::commitment::compute_block_commitment;

/// Test-only instrumentation wrapped around the single off-trie blob read/write choke
/// (`load_blob`/`store_blob`). Quantifies the ser/deser VOLUME of a run and the redundancy that a
/// per-block deserialized-struct cache (catalog #14) or block-end serialization (#16d) would
/// collapse — measurable WITHOUT implementing either. Disabled by default (only the block-level
/// perf bench `enable()`s it around the timed block) and compiled out of production via
/// `cfg(test)`, so it adds ZERO hot-path cost on chain. Single-threaded use only (perf bench runs
/// `--test-threads=1`); state is thread-local.
#[cfg(test)]
pub(crate) mod bench_counter {
    use super::B256;
    use std::cell::{Cell, RefCell};
    use std::collections::HashSet;

    #[derive(Default, Clone)]
    pub(crate) struct Stats {
        /// `load_blob` calls (each is one potential deser; empty/absent reads decode to a default).
        pub read_calls: u64,
        pub read_bytes: u64,
        /// Distinct keys read — a per-block deser cache (#14) collapses `read_calls` → this.
        pub read_keys: HashSet<B256>,
        /// `store_blob` calls (each is one serialize by the typed `save_*` helper).
        pub write_calls: u64,
        pub write_bytes: u64,
        /// Distinct keys written — block-end serialization (#16d) collapses `write_calls` → this.
        pub write_keys: HashSet<B256>,
        /// Distinct (txn, key) pairs — a per-call cache (#14) collapses `write_calls` → this
        /// (still one serialize per written key per txn, for that txn's commitment fold).
        pub write_txn_keys: HashSet<(u32, B256)>,
        /// #16d block-end serializations: `ser_blob` calls during `take_perp_delta` — one per
        /// distinct struct key for the whole block. With deferral active these REPLACE the typed
        /// helpers' per-write `store_blob` serializations (which no longer hit the byte choke), so
        /// `write_calls` drops to the raw byte-path writers (level queues) and serialization is
        /// `block_end_ser_calls`.
        pub block_end_ser_calls: u64,
        pub block_end_ser_bytes: u64,
    }

    thread_local! {
        static STATS: RefCell<Stats> = RefCell::new(Stats::default());
        static TXN: Cell<u32> = const { Cell::new(0) };
        static ON: Cell<bool> = const { Cell::new(false) };
        static FORCE_PERCALL: Cell<bool> = const { Cell::new(false) };
    }

    pub(crate) fn reset() {
        STATS.with(|s| *s.borrow_mut() = Stats::default());
        TXN.with(|t| t.set(0));
    }
    pub(crate) fn enable() {
        ON.with(|o| o.set(true));
    }
    pub(crate) fn disable() {
        ON.with(|o| o.set(false));
    }
    /// When set, `save_cached`/`load_cached` bypass the #16d struct overlay + #14 read cache and
    /// serialize on every write / deserialize on every read (the pre-#14/#16d behavior). Lets one
    /// bench measure per-call vs deferred ser/deser on an identical workload. Independent of
    /// `enable()` (it changes BEHAVIOR, not counting); set explicitly per pass, not cleared by `reset`.
    pub(crate) fn set_force_percall(v: bool) {
        FORCE_PERCALL.with(|c| c.set(v));
    }
    pub(crate) fn force_percall() -> bool {
        FORCE_PERCALL.with(Cell::get)
    }
    /// Marks the start of a new logical transaction (handler call) for per-call write attribution.
    pub(crate) fn next_txn() {
        TXN.with(|t| t.set(t.get().wrapping_add(1)));
    }
    pub(crate) fn snapshot() -> Stats {
        STATS.with(|s| s.borrow().clone())
    }

    pub(crate) fn record_read(key: B256, bytes: usize) {
        if !ON.with(Cell::get) {
            return;
        }
        STATS.with(|s| {
            let mut s = s.borrow_mut();
            s.read_calls += 1;
            s.read_bytes += bytes as u64;
            s.read_keys.insert(key);
        });
    }

    pub(crate) fn record_write(key: B256, bytes: usize) {
        if !ON.with(Cell::get) {
            return;
        }
        let txn = TXN.with(Cell::get);
        STATS.with(|s| {
            let mut s = s.borrow_mut();
            s.write_calls += 1;
            s.write_bytes += bytes as u64;
            s.write_keys.insert(key);
            s.write_txn_keys.insert((txn, key));
        });
    }

    /// Records one block-end serialization (`ser_blob` in `take_perp_delta`).
    pub(crate) fn record_block_end_ser(bytes: usize) {
        if !ON.with(Cell::get) {
            return;
        }
        STATS.with(|s| {
            let mut s = s.borrow_mut();
            s.block_end_ser_calls += 1;
            s.block_end_ser_bytes += bytes as u64;
        });
    }
}

/// Reads an off-trie PerpDEX blob ("PerpState").
///
/// Returns the in-block overlay value if the key was written during this block, otherwise the
/// committed off-trie store. This replaces the previous chunked `sstore`/`sload` blob, which
/// lived in the state trie under `PERP_DEX_ADDRESS`; perp data now rides the journal's perp
/// section instead, so it gets the same revert lifecycle but never enters the state root.
/// See `docs/perpstate-journal集成方案.md` §4.2.
pub(crate) fn load_blob<H: PerpHost>(context: &mut H, key: B256) -> Result<Vec<u8>, PerpError> {
    let buf = context.perp_load(key)?;
    #[cfg(test)]
    bench_counter::record_read(key, buf.len());
    Ok(buf)
}

/// Writes an off-trie PerpDEX blob. An empty `buf` marks the key absent. The write is journaled
/// in the perp section (reverts in lock-step with the surrounding checkpoint / `discard_tx`) and
/// is never folded into the trie-bound `EvmState`.
///
/// #16d: the on-trie commitment is NO LONGER updated per write. It is folded ONCE at block end from
/// the net delta by [`finalize_block_commitment`] (which the block executor calls after
/// `take_perp_delta`), so a key written N times across the block is hashed once. This replaces the
/// former per-call `flush_commitment` over a per-write framed log.
pub(crate) fn store_blob<H: PerpHost>(
    context: &mut H,
    key: B256,
    buf: &[u8],
) -> Result<(), PerpError> {
    store_blob_owned(context, key, buf.to_vec())
}

/// [`store_blob`] taking the bytes BY VALUE — for a caller that built or edited its own buffer,
/// which then moves into the overlay without a copy.
///
/// Never a replay-guard key (debug-asserted): those are written only sticky
/// ([`store_blob_sticky`]), and a non-sticky write to a sticky key would lose to it on a rollback.
pub(crate) fn store_blob_owned<H: PerpHost>(
    context: &mut H,
    key: B256,
    buf: Vec<u8>,
) -> Result<(), PerpError> {
    debug_assert!(
        !keys::is_replay_guard_key(&key),
        "a non-sticky write to the replay guard's key {key}"
    );
    #[cfg(test)]
    bench_counter::record_write(key, buf.len());
    context.perp_store(key, buf);
    crate::fault::after_write()
}

/// [`store_blob`] as a STICKY write ([`PerpHost::perp_store_sticky`]): it survives every rollback
/// inside the current transaction — only a discarded transaction loses it.
///
/// Reserved for the signed-call replay guard (`seen_log`: [`mark_signature_seen`],
/// [`gc_seen_buckets`]), the only writers of its key families (`keys::is_replay_guard_key`: the
/// `seen` markers and the seen log's `snlm` meta and `snlp` pages) — debug-asserted here and, the
/// other way round, in [`store_blob_owned`] — so a sticky and a non-sticky write never share a
/// key. The burn of a signature that is then rejected must stay: otherwise the same signed payload
/// could be resubmitted.
pub(crate) fn store_blob_sticky<H: PerpHost>(
    context: &mut H,
    key: B256,
    buf: &[u8],
) -> Result<(), PerpError> {
    store_blob_sticky_owned(context, key, buf.to_vec())
}

/// [`store_blob_sticky`] taking the bytes BY VALUE (a seen-log page or meta the caller built).
pub(crate) fn store_blob_sticky_owned<H: PerpHost>(
    context: &mut H,
    key: B256,
    buf: Vec<u8>,
) -> Result<(), PerpError> {
    debug_assert!(
        keys::is_replay_guard_key(&key),
        "a sticky write outside the replay guard's key families: {key}"
    );
    #[cfg(test)]
    bench_counter::record_write(key, buf.len());
    context.perp_store_sticky(key, buf);
    crate::fault::after_write()
}

/// Block-end hook (catalog #16d): folds the block's net perp delta into the on-trie 0x1003 anchor
/// ONCE, replacing the per-call [`flush_commitment`]. The block executor calls this after
/// [`JournalTr::take_perp_delta`], while the journal is still alive. No-op on an empty delta.
/// `warm_account` + `touch_account` mirror `flush_commitment`.
///
/// This writes a journaled `sstore` into the journal overlay ONLY — it does NOT itself reach the
/// `State`/bundle. Because the block executor's `finish`/`into_db` merely extract
/// `journaled_state.database` (dropping the overlay), the caller MUST drain the journal afterwards
/// (`JournalTr::finalize`) and commit the returned changeset into its `State` DB so the slot change
/// becomes a bundle transition. The alloy-evm `Evm::finalize_perp_commitment` wrapper does exactly
/// that. (Pre-#16d this ran inside a tx, so the enclosing `transact`+commit carried it; the
/// block-end call site has no such enclosing commit.) Journaled like any sstore.
///
/// A database error is [`PerpError::Fatal`] ([`crate::host::db_err`], T4 P0), like every other
/// storage-layer failure: the block cannot be finished on a node that cannot read the slot.
pub fn finalize_block_commitment<CTX: context_interface::ContextTr>(
    context: &mut CTX,
    delta: &PerpDelta,
) -> Result<(), PerpError> {
    if delta.is_empty() {
        return Ok(());
    }
    context
        .journal_mut()
        .warm_account(PERP_DEX_ADDRESS)
        .map_err(crate::host::db_err)?;
    let c_prev = context
        .journal_mut()
        .sload(PERP_DEX_ADDRESS, commitment_slot().into())
        .map_err(crate::host::db_err)?
        .data;
    let c_new = compute_block_commitment(c_prev, crate::host::PerpHost::fork(context), delta);
    context
        .journal_mut()
        .sstore(PERP_DEX_ADDRESS, commitment_slot().into(), c_new)
        .map_err(crate::host::db_err)?;
    context.journal_mut().touch_account(PERP_DEX_ADDRESS);
    Ok(())
}

// ── Admin ─────────────────────────────────────────────────────────────────────

// ── (Stage C) type-erased Struct-tier read/write machinery REMOVED ──────────────
// `load_cached` / `save_cached` (the #14-cached deferred-`Struct` reader/writer) and their
// `ser_blob` / `clone_blob` fn-pointers are gone: every hot namespace reads/writes the strongly-
// typed live store, and every cold namespace uses the byte tier (`load_blob` / `store_blob`). The
// journal's `PerpEntry::Struct`/`Cached`, the #14 cache, and the `perp_get_struct*`/`perp_cache_*`/
// `perp_store_struct` seam are deleted in revm-context alongside this. The cross-block decoded read
// (`perp_load_arc`, 选项A) survives — the typed store's cold path uses it (see `cold_load`).

/// Returns `Address::ZERO` when no admin has been initialised yet.
pub fn load_admin<H: PerpHost>(context: &mut H) -> Result<Address, PerpError> {
    // Cold/admin-cadence namespace on the cheap BYTE tier (load_blob/store_blob), like the other
    // role/index/funding namespaces — NOT the type-erased Struct tier (that machinery is deleted in
    // Stage C). Byte-identical canonical bytes (`encode(Address)`), so golden-neutral.
    let buf = load_blob(context, admin_key())?;
    if buf.is_empty() {
        return Ok(Address::ZERO);
    }
    decode(&buf)
}

pub fn save_admin<H: PerpHost>(
    context: &mut H,
    admin: Address,
) -> Result<(), PerpError> {
    let buf = encode(&admin)?;
    store_blob(context, admin_key(), &buf)
}

// ── UserAccount ───────────────────────────────────────────────────────────────

// ── Typed live store (Stage B cutover) ────────────────────────────────────────
// The `acct` namespace is the first to run on the strongly-typed `TypedPerpStore` instead of the
// type-erased overlay: reads/writes hit a typed sub-map (one whole-store downcast + one natural-key
// probe) instead of the 4-probe B256 overlay dance. Canonical bytes (same `encode`) and delta
// key-set semantics are unchanged, so the block commitment is byte-identical (golden-neutral).

/// Per-op handle to the typed live store: installs it on first touch, then downcasts the opaque
/// journal slot (whole-store erasure — one `TypeId` compare, not per-blob).
fn typed_store_mut<H: PerpHost>(context: &mut H) -> &mut crate::typed_store::TypedPerpStore {
    context.live()
}

/// Generic cold read for a cutover namespace: cross-block decoded store (Arc, zero clone) →
/// committed bytes (decode once). Mirrors `load_cached`'s tier 2+3. The caller fills its typed
/// sub-map (fill is per-namespace).
fn cold_load<H: PerpHost, T>(
    context: &mut H,
    key: B256,
) -> Result<Option<std::sync::Arc<T>>, PerpError>
where
    T: Send + Sync + 'static + for<'de> Deserialize<'de>,
{
    // 选项A decoded store first (already-decoded Arc, no deserialization).
    let mut arc: Option<std::sync::Arc<T>> = context
        .perp_load_arc(key)?
        .and_then(|any| std::sync::Arc::downcast::<T>(any).ok());
    // Bytes fallback (overlay bytes or committed store) → decode once.
    if arc.is_none() {
        let buf = load_blob(context, key)?;
        if !buf.is_empty() {
            arc = Some(std::sync::Arc::new(decode::<T>(&buf)?));
        }
    }
    Ok(arc)
}

/// Cold path for the `acct` namespace: [`cold_load`] + fill (cache semantics, no dirty mark;
/// absence cached too).
fn cold_fill_account<H: PerpHost>(
    context: &mut H,
    user: Address,
) -> Result<Option<std::sync::Arc<UserAccount>>, PerpError> {
    let arc = cold_load::<_, UserAccount>(context, account_key(user))?;
    typed_store_mut(context).fill_account(user, arc.clone());
    Ok(arc)
}

/// Cold path for the `mkt` namespace (see [`cold_fill_account`]).
fn cold_fill_market<H: PerpHost>(
    context: &mut H,
    market_id: u64,
) -> Result<Option<std::sync::Arc<Market>>, PerpError> {
    let arc = cold_load::<_, Market>(context, market_key(market_id))?;
    typed_store_mut(context).fill_market(market_id, arc.clone());
    Ok(arc)
}

/// Cold path for the `pos` namespace (see [`cold_fill_account`]).
fn cold_fill_position<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
) -> Result<Option<std::sync::Arc<PerpPosition>>, PerpError> {
    let arc = cold_load::<_, PerpPosition>(context, position_key(user, market_id))?;
    typed_store_mut(context).fill_position(user, market_id, arc.clone());
    Ok(arc)
}

pub fn load_account<H: PerpHost>(
    context: &mut H,
    user: Address,
) -> Result<UserAccount, PerpError> {
    use crate::typed_store::Resident;
    match typed_store_mut(context).account(user) {
        Resident::Hit(a) => return Ok(a.clone()),
        Resident::Deleted => return Ok(UserAccount::default()),
        Resident::Miss => {}
    }
    Ok(cold_fill_account(context, user)?
        .map(|a| (*a).clone())
        .unwrap_or_default())
}

/// Zero-copy account read (点1): `Arc<UserAccount>`, no per-read clone. Defaulted like
/// [`load_account`]. PURE reads only (availability checks). Debit/credit RMW keep [`load_account`]
/// + [`save_account`].
pub fn load_account_ref<H: PerpHost>(
    context: &mut H,
    user: Address,
) -> Result<std::sync::Arc<UserAccount>, PerpError> {
    use crate::typed_store::Resident;
    // Hot path: resident Arc, refcount bump only.
    if let Some(arc) = typed_store_mut(context).account_arc(user) {
        return Ok(arc);
    }
    // Deleted (definitively absent) must NOT fall through to the stale committed store.
    if matches!(typed_store_mut(context).account(user), Resident::Deleted) {
        return Ok(std::sync::Arc::new(UserAccount::default()));
    }
    Ok(cold_fill_account(context, user)?
        .unwrap_or_else(|| std::sync::Arc::new(UserAccount::default())))
}

/// ── THE `AccountBalanceChanged` TRIGGER: WHICH WRITE HAPPENED ──────────────────────────────────
///
/// Marks `user` as owing an account snapshot from the end-of-call drain
/// ([`flush_account_snapshots`]). Nothing is logged here.
///
/// # ⚠️ The drain is now the FALLBACK, not the only emitter
///
/// The trading paths publish DIRECTLY, at the economic event, and clear the mark this function set
/// (see [`clear_account_snapshot_mark`]):
///
/// | party | granularity | emitted by |
/// |---|---|---|
/// | a filled MAKER | one per FILL (= one per maker order per sweep) | the match flush, from the registry working copy |
/// | a TAKER (incl. a liquidation close) | one per ORDER | `settlement::finalize_apply`, off the settled store |
/// | a funding settle | one per settle | `funding::apply_funding_settlement`, from the compute-time copy |
/// | add/removePositionMargin | one per call | `risk::run_{add,remove}_position_margin`, off the settled store |
/// | a liquidation residual close | one per close | `trading::liquidation_close`, off the settled store |
/// | each ADL fill | one per PARTY per fill | `risk::adl::run_adl` (loser from the working copy, winner off the store) |
/// | everyone else | coalesced, one per user per call | THIS mark + the drain |
///
/// **Every one of the direct emits sits immediately BEFORE the `PositionChanged` row(s) it owns** —
/// that adjacency is the `ACCOUNT_UPDATE` group contract (see `crate::events`), and it is why those
/// sites cannot simply leave the work to this mark: a drained header lands at the end of the call,
/// where it owns nothing and every position row it should have carried is an orphan.
///
/// "Everyone else" is what genuinely publishes NO position row: vault deposit/withdraw, transfer,
/// the fee recipient (an incidental party to a fill rather than a counterparty — one
/// row per fill for a pure fee sink is noise, and its wallet move is not named by any `Trade` or
/// `PositionChanged`), and the settled end state of a multi-leg liquidation. Those are legitimate
/// 0-position groups. The marking rules below are unchanged and still govern the drain.
///
/// # The trigger set (strict Binance alignment — choice A)
///
/// A user is marked at, and only at, a write that **moved the wallet or a position's stored state**:
///
/// | write | marks | why |
/// |---|---|---|
/// | [`save_account`] | ✅ | the wallet moved |
/// | [`mutate_account_balance`] | ✅ | the wallet moved (`credit_perp` / `debit_perp`) |
/// | [`save_position`] | ✅ | position state moved (`amount`, `v_quote_balance`, `margin`) |
/// | [`save_position_reservation_only`] | ❌ | per-side AGGREGATES only — `Bid`/`Ask`, i.e. `Σ ooIM` |
/// | [`save_position_reservation_only_after_funding`] | ❌ | + a 0-payment funding re-anchor |
/// | [`save_position_leverage_only`] | ❌ | `leverage` only — not a field of this event, and it moves no other |
/// | [`mutate_account`], [`save_user_nonce`] | ❌ | fee rates / nonce bump; cannot move a balance |
///
/// The last two lines are the whole point: **a pure placement and a pure cancel publish NOTHING.**
/// Resting and cancelling touch only `total_buy/sell_{qty,notional}`, and both routes for that go
/// through `save_position_reservation_only`.
///
/// ## The payload agrees with this trigger, field by field
///
/// The published payload is now exactly the set this table can guarantee — three balances:
///
/// * `usdcBalance` = `UserAccount::usdc_balance`, `totalCrossWalletBalance` =
///   `UserAccount::perp_wallet_balance`. Both live on the account blob, so only an account WRITE can
///   move them, and the only account writer that does not mark is [`mutate_account`], whose two call
///   sites set the nonce and the fee-rate pair. Neither balance is reachable from there.
/// * `totalWalletBalance` = `totalCrossWalletBalance + Σ pos.margin`. Both terms now live on the
///   ACCOUNT blob (`Σ pos.margin` is the stored `UserAccount::total_position_margin`), and the only
///   writer of the Σ leg is [`save_position`] (marks), maintaining it from the delta of the
///   position write that moved `pos.margin`; [`save_position_reservation_only`] takes only the
///   [`SideAggregates`], so it cannot touch `margin` at all. The per-user market INDEX no longer
///   enters this field, so an order-list leg flipping index membership in
///   [`sync_user_market_membership`] cannot move it even in principle — which is what removed the
///   subtle half of this argument (it used to rest on "a market can only be added or dropped by
///   that leg while the position is flat, and a flat position carries no margin"; that invariant is
///   still asserted, now in [`save_position`] itself, but nothing published depends on it any
///   more).
///
/// This was NOT true of the previous eleven-field payload: `totalOpenOrderInitialMargin` and
/// `availableBalance` move on every placement and cancel, so the event shipped fields its own trigger
/// did not keep fresh. Those seven fields are now `getAccount`-only. The property is pinned by
/// `trading::tests::account_snapshot_events::placement_and_cancel_cannot_move_any_published_field`.
///
/// ## Why silence is right, and why this is the THIRD time the decision moved
///
/// It is not that nothing observable changed — `availableBalance` = `cross − Σ ooIM` really does
/// move when an order rests or is cancelled. It is that we are matching a measured venue:
///
/// * **R14, Binance mainnet, 2026-08-21** (`misc/evidence/binance-run14-user-stream.json`, 18
///   frames): a pure placement pushes **only** `ORDER_TRADE_UPDATE x=NEW`, with **no**
///   `ACCOUNT_UPDATE`; a pure cancel pushes only `x=CANCELED`, again with no `ACCOUNT_UPDATE`. A
///   market fill pushes two `ORDER_TRADE_UPDATE` frames plus exactly one `ACCOUNT_UPDATE(m=ORDER)`.
/// * **The official docs, verbatim**: *"Unfilled orders or cancelled orders will not make the event
///   `ACCOUNT_UPDATE` pushed, since there's no change on positions."*
/// * **Mechanically**, Binance's payload carries `B[].{wb,cw,bc}` and `P[]` — a wallet and a position
///   array. A placement moves neither, which is exactly the condition this table encodes.
/// * `engineering/indexer/websocket-implementation.md`'s **Summary Matrix** (updated to those
///   measurements in docs `3067a82`) therefore reads `OrderPlaced` / `OrderRested` /
///   `OrderCancelled` → `@account`: **No**. Its older per-event mapping table, written the day
///   before and not revisited, still says "Yes if `availableBalance` changes"; the matrix is the
///   newer, measurement-backed side.
///
/// The accepted cost: between fills, a stream-only consumer's `availableBalance` goes STALE, because
/// the `Σ ooIM` term moves with no event. `getAccount` remains the source of truth for it. That is
/// the owner's decision, and it is deliberate — do not "fix" it by emitting on the rest/cancel path
/// again. This is the third flip (silent → emitting in `7019fadd` → silent here), which is why the
/// citation lives in the code next to the filter rather than in a commit message.
///
/// ## Derived from WHICH WRITE, never from comparing values
///
/// There is no before/after comparison anywhere on this path, and there must not be. A value-diff
/// baseline is precisely the machinery that was deleted for cost: a per-account `BTreeMap` of
/// pre-images plus a `PublicAccountBalance` construction per side, each cloning the decimal
/// `usdc_balance` String and parsing it to `U256`, to suppress events a consumer can ignore. The
/// caller always knows which of the five entry points above it chose, so the trigger is free: one
/// `BTreeSet` probe. Emitting for a write whose net effect happened to be zero is the fail-safe
/// direction — a redundant snapshot is harmless, a missing one is not.
///
/// # The drain: one event per marked user per call, emitted last, in address order
///
/// This is what remains of `websocket-implementation.md`'s **Transaction-Level Coalescing** #2
/// (*"Coalesce account updates to one final snapshot per affected user per transaction"*). Marks
/// accumulate in the call-scoped `TypedPerpStore::touched_accounts`; the shell drains them once,
/// in ascending address order, after the dispatch returns `Ok`.
///
/// It is now the FALLBACK for the non-trading paths and the fee recipient (see the table at the top).
/// The transaction was the wrong unit for a fill: the transaction belongs to the TAKER, so coalescing
/// a maker's fills into it made a maker's notification cadence a function of an unrelated party's
/// batching — a 64-item batch that filled maker M on items 3, 17 and 40 gave M one row, at the end of
/// a transaction M never participated in, for three separate economic events.
///
/// Of the three properties the pure-drain design bought, two are unconditional and one had to be
/// re-established per emit point:
///
/// * **A reverted call publishes nothing.** Still unconditional, and for the direct emits it is
///   stronger rather than weaker: they sit past the last genuine reject on their path (a maker's
///   inside the match flush, a taker's after `finalize_apply`), and a revert unwinds the logs with
///   the transaction regardless.
/// * **Deterministic order.** Now three ordered things rather than one: the match walk's fill order,
///   `MatchRegistry`'s `Vec` event replay, and this `BTreeSet`. None is a hash map. Pinned by
///   `trading::tests::account_snapshot_events::the_snapshot_stream_is_deterministic`.
/// * **No half-updated state.** This is the one that is now an argument per emit point, not a
///   consequence of draining last. A taker's snapshot is taken after `finalize_apply` has debited
///   her, so the intermediate that motivated the drain (the funded silo before the wallet paid for
///   it) is still absent. A maker's is derived from the `MatchRegistry` working copy the flush is
///   about to write — settled for that fill, and NOT a partial write of it, which is why the
///   registry's convergence guard exists. A LATER fill for the same maker publishes again; that is
///   a new event, not a correction, and consumers take the last row per user.
///
/// Cost. Each published snapshot costs one
/// [`crate::margin::view::index_account_wallet_balances`] call: **ONE** account `_ref` load, flat, with
/// no walk at all — all three published balances are stored scalars on that blob (`Σ pos.margin` is
/// the maintained `UserAccount::total_position_margin`). It was ≤ 18 loads while that Σ was walked off
/// the per-user market index at one position load per member market, and ≤ 33 before that, while the
/// payload carried the whole margin roll-up at two loads per market. The maker emit is cheaper still:
/// it reads NOTHING, because the working copy already holds the wallet and the Σ is reconstructed from
/// one `i64` captured when the maker joined the registry.
///
/// Against the old per-write emission the filter + drain still remove the placement/cancel row
/// (1 → 0) and the taker's duplicate at her debit; what the granularity change gives back is one row
/// per maker fill and one per taker order instead of one per user per transaction.
///
/// Gas stays FLAT PER SELECTOR — never per event, never dynamic. The per-selector reasoning is on
/// the `SELECTORS` table in [`crate::call`].
///
/// # ── THE REASON IS RECORDED HERE, BECAUSE THE DRAIN CANNOT KNOW IT ────────────────────────────
///
/// `AccountBalanceChanged` carries a `reason` ([`AccountUpdateReason`], Binance's
/// `ACCOUNT_UPDATE.a.m`). The inline publish sites each know their own — they ARE the economic event
/// — but this mark is the drain's only input, and by the time the drain runs all it has is "this
/// user moved". So the touched set is `user → reason`, and every one of the three writers below
/// takes the reason as a REQUIRED parameter: a new write site cannot compile without choosing one,
/// which is the point (there is no `Default`, no `UNKNOWN`, and no fallback anywhere in this path —
/// a silently mislabelled reason is worse than no field, because a consumer will trust it).
///
/// ## A user marked TWICE in one call, by different causes
///
/// The drain publishes ONE row per user for the whole call, so two causes can fold into it. The rule
/// is [`AccountUpdateReason::merge`]: same reason twice → itself, two different ones →
/// `Multiple`. Commutative and idempotent, so the label does not depend on mark order.
///
/// The conflicts that are actually REACHABLE — a mark only survives to the drain if no direct emit
/// cleared it (see [`clear_account_snapshot_mark`]), which rules most of them out:
///
/// * **The liquidated user, book-leg dust + clearance fee.** A full book close leaves rounding
///   residue that `trading::liquidation_close::execute_liquidation_market_order` writes off
///   (`Adjustment`), and `risk::liquidate_position` then charges the clearance fee to the insurance
///   fund (`InsuranceClear`). Both are past the close's own emit, so both survive → `Multiple`.
/// * **The liquidated user, funding + clearance fee.** `risk::liquidate_position` persists the
///   post-funding position before closing (`FundingFee`). That mark is normally cleared by the
///   close's emit — but if the book is empty AND the residual is insolvent AND ADL finds no eligible
///   holder, nothing publishes for her, so the `FundingFee` mark meets the clearance fee's
///   `InsuranceClear` → `Multiple`.
/// * **The fee recipient who is also liquidated in the same sweep.** Fee credits during a
///   `updateIndexPrice` sweep mark the fee recipient `Order` and are never cleared (that is the
///   branch `a_fee_recipient_who_is_also_a_maker_gets_a_drain_row_for_the_later_fee` exists for);
///   if the fee recipient also holds a position that the same sweep liquidates, the clearance fee
///   adds `InsuranceClear` → `Multiple`.
/// * **A maker who is then liquidated in the same sweep.** Same shape: an uncleared `Order` mark
///   (the flush's payload-equality gate did not fire) plus a later liquidation leg.
///
/// The KNOWN live drain conflict — the fee recipient who is also a maker — is NOT one of them: both
/// its marks are `Order` (its own fill, and the later `credit_recipient` credit), so the merge is a
/// no-op and the row keeps a truthful `Order`.
#[inline]
fn mark_account_snapshot_dirty<H: PerpHost>(
    context: &mut H,
    user: Address,
    reason: AccountUpdateReason,
) {
    typed_store_mut(context).mark_account_touched(user, reason);
}

/// Drops `user`'s pending mark, so [`flush_account_snapshots`] will not publish for them.
///
/// ⚠️ **Only for a site that already published this user's snapshot DIRECTLY** — per fill for a
/// maker, per order for a taker — and that has established the drain would merely repeat it. The
/// trading paths still go through [`save_position`] / [`save_account`] / [`mutate_account_balance`],
/// so a direct emit does not stop the drain from emitting a second, redundant event; clearing the
/// mark is what does.
///
/// Un-marking is the UNSAFE direction of this switch (a redundant snapshot is harmless, a missing
/// one is not), so both callers gate it on the settled payload being identical to what they
/// published, never on "I emitted something". A LATER economic event for the same user in the same
/// call re-marks them and the drain covers it — which is correct, that is a new event.
#[inline]
pub(crate) fn clear_account_snapshot_mark<H: PerpHost>(context: &mut H, user: Address) {
    typed_store_mut(context).unmark_account_touched(user);
}

/// Publishes ONE `AccountBalanceChanged` for `user` right now, off the SETTLED store, and clears
/// their pending mark so the end-of-call drain does not repeat it.
///
/// This is the taker-side emit point (`trading::settlement::finalize_apply` has just written the
/// last of the taker's state, so "settled" is literal here). Makers cannot use it: their state during
/// a sweep lives in the `MatchRegistry` working copy, not in the store — see
/// `trading::settlement::UserWork::wallet_balances`.
///
/// Clearing unconditionally is sound only because nothing further in the call writes this user's
/// account *for this order*: the placement path's remaining writes are `rest_in_book`'s
/// `save_position_reservation_only` and the nonce's `save_user_nonce`, neither of which marks (see
/// the trigger table on [`mark_account_snapshot_dirty`]). A later batch item DOES write, re-marks,
/// and is published again — one event per order, as intended.
///
/// # This is also what caps a SELF-MATCH at exactly two rows
///
/// Only a FOK taker can self-match: self-trade prevention cancels or stops every GTC / IOC /
/// market taker at its own resting order, and a taker whose only contact with its own order was
/// such a cancel gets no row at all (the flush's cancel-only route).
///
/// A self-matching user is in the `MatchRegistry`, so the flush evaluates its mark-clear gate for
/// them — and that gate does NOT fire, because the taker leg evolved the same working copy past the
/// maker-leg payload it published. The flush's own `save_position` / `save_account` then re-mark
/// them, and so does `finalize_apply`'s debit. Every one of those is absorbed by the unconditional
/// clear here: the sequence is maker-leg row → (marked, marked, marked) → taker-leg row → cleared,
/// giving **exactly two** rows and no drain row. Verified by removing this line, which makes
/// `trading::tests::account_snapshot_events::a_self_trade_publishes_both_the_maker_leg_and_the_taker_leg`
/// report a third, duplicate row.
pub(crate) fn publish_account_snapshot_now<H: PerpHost>(
    context: &mut H,
    user: Address,
    reason: AccountUpdateReason,
) -> Result<(), PerpError> {
    emit_account_snapshot(context, user, reason)?;
    clear_account_snapshot_mark(context, user);
    Ok(())
}

/// Logs one `AccountBalanceChanged` from an ALREADY-COMPUTED payload, without touching the mark.
///
/// The maker path's emit: the payload is derived from the `MatchRegistry` working copy at fill time
/// (the store is not the maker's state yet), while the mark can only be cleared after the flush's
/// writes have done their marking — so the two halves are necessarily separate, and
/// `MatchRegistry::flush` owns the second one.
pub(crate) fn log_account_snapshot<H: PerpHost>(
    context: &mut H,
    user: Address,
    b: &crate::margin::view::AccountWalletBalances,
    reason: AccountUpdateReason,
) {
    log_account_balance_changed(context, user, b, reason);
}

/// Opens a perp call: drops any un-drained marks from a previous call. See
/// [`crate::typed_store::TypedPerpStore::begin_call`] — the set is CALL-scoped inside a store that is
/// otherwise BLOCK-scoped, and this is what makes it so.
pub fn begin_perp_call<H: PerpHost>(context: &mut H) {
    typed_store_mut(context).begin_call();
    // No `ACCOUNT_UPDATE` group may span two calls — see the guard's note in `crate::events`.
    crate::events::reset_log_group_guard();
}

/// Publishes one `AccountBalanceChanged` per user marked by [`mark_account_snapshot_dirty`] during
/// this call, in **ascending address order**, and clears the set.
///
/// Called by `call::run_perp_dex_call` on the SUCCESS path only, after the dispatch returns `Ok` —
/// so every snapshot is a settled post-transaction state and a reverted call publishes nothing.
/// One drain per perp call, never nested: the engine makes no EVM call of its own, so no other perp
/// call can start while this one runs and there is no inner call that could drain early (a contract
/// may make several perp calls in one transaction, but one after another, each draining its own).
/// The liquidation sweep inside `updateIndexPrice`, and the batch drivers, are plain function calls in
/// this same frame — their marks coalesce into this one drain, which is exactly the intent.
///
/// Failure mode: none of its own. The lean fold is an `i128` sum of two stored `i128` scalars and the
/// event fields are `int128`, so building a row cannot fail (it used to have one narrowing guard —
/// `totalWalletBalance` had to fit `int64` — which turned a ≥ 9.2e12 USD account into a revert of a
/// call whose perp writes had already landed). What is left is the storage layer's own load errors,
/// and the settlement steps below (episode end, negative-wallet clearance).
///
/// Tests that drive an engine handler directly (`run_place_order`, `storage::save_account`, …) rather
/// than through the shell must call this themselves; nothing else does.
///
/// # It also SETTLES the accounts whose last position closed in this call (cross P3)
///
/// [`save_position`] records every account whose `open_position_count` reached 0 during the call,
/// and every account IN LIQUIDATION or QUARANTINED (`liq_flags` bit 0 or 1) that closed a CROSSED
/// position (`TypedPerpStore::settle_accounts`), and this is where the record is acted on, against
/// the state the call ENDS with:
///
/// 1. a flagged account left holding no cross position ends its flags
///    ([`crate::risk::cross_liquidation::end_flag_without_cross_position`]): the quarantine (bit 1,
///    T4) is cleared silently, and a liquidation episode (bit 0) ends with
///    `CrossLiquidationEnded` — neither flag can outlive the last cross position, whichever route
///    closed it;
/// 2. a flat account's negative wallet is cleared by the insurance fund
///    ([`crate::risk::negative_balance::clear_negative_wallet`], owner decision Q8).
///
/// It is the end of the call because that is the first point every route's writes have landed —
/// see the note at the recording site.
///
/// The settled users join the drain's ascending address walk, each in one place: the episode end
/// first, then the user's pending row (if any) — the state the call left, negative wallet included,
/// which is what Binance shows before its clearance — then the clearance, which publishes its OWN
/// `INSURANCE_CLEAR` row. A settlement that finds nothing to do writes nothing and publishes
/// nothing. Total like the drain: only the storage layer can fail.
pub fn flush_account_snapshots<H: PerpHost>(context: &mut H) -> Result<(), PerpError> {
    // Taken out of the store first: `emit_account_snapshot` borrows `context` mutably for its fold.
    // The `reason` comes out of the map with the user — recorded at MARKING time, because this loop
    // has no way to know what moved (see `mark_account_snapshot_dirty`).
    let touched = typed_store_mut(context).take_touched_accounts();
    let settle = typed_store_mut(context).take_accounts_to_settle();
    if settle.is_empty() {
        for (user, reason) in touched {
            emit_account_snapshot(context, user, reason)?;
        }
        return Ok(());
    }
    // Both sets, one ascending walk (`BTreeSet` over two `BTreeMap`s' keys: deterministic).
    let users: std::collections::BTreeSet<Address> =
        touched.keys().chain(settle.keys()).copied().collect();
    for user in users {
        let settle_market = settle.get(&user).copied();
        if let Some(market_id) = settle_market {
            crate::risk::cross_liquidation::end_flag_without_cross_position(
                context, user, market_id,
            )?;
        }
        if let Some(&reason) = touched.get(&user) {
            emit_account_snapshot(context, user, reason)?;
        }
        if let Some(market_id) = settle_market {
            crate::risk::negative_balance::clear_negative_wallet(context, user, market_id)?;
        }
    }
    Ok(())
}

/// Folds and logs one `AccountBalanceChanged` — **the one and only site that constructs this log.**
///
/// All three balances come from [`crate::margin::view::index_account_wallet_balances`], which is
/// now
/// ZERO-WALK: **one account load** and an addition, because all three are stored scalars on that blob
/// (`Σ pos.margin` is [`crate::types::UserAccount::total_position_margin`], maintained by
/// [`save_position`]). The wide `index_account_scalars` roll-up `getAccount` folds is not on this path
/// any more — its seven margin totals are REST-only fields (Binance publishes them on
/// `/fapi/v2/account`, not on `ACCOUNT_UPDATE`), and dropping them from the payload is what let the
/// emit path drop the `Market` load, the maintenance-margin tier walk, the unrealized-PnL arithmetic
/// and the ooIM arithmetic; storing the Σ then removed the index and the per-market position loads
/// too. The two producers must still agree on the fields they share — and now, specifically, the
/// STORED aggregate must equal the wide fold's WALK; the `debug_assertions` cross-check inside
/// `index_account_scalars` compares exactly that on every published snapshot.
fn emit_account_snapshot<H: PerpHost>(
    context: &mut H,
    user: Address,
    reason: AccountUpdateReason,
) -> Result<(), PerpError> {
    let b =
        crate::margin::view::index_account_wallet_balances(context, user, "AccountBalanceChanged")?;
    log_account_balance_changed(context, user, &b, reason);
    Ok(())
}

/// **The one and only site that constructs the `AccountBalanceChanged` log.** Two producers feed it
/// — [`crate::margin::view::index_account_wallet_balances`] off the settled store (the drain and
/// the
/// taker emit) and `trading::settlement::UserWork::wallet_balances` off a match working copy (the
/// per-fill maker emit) — and both hand it the same three-field `AccountWalletBalances`, so there is
/// exactly one definition of the wire payload no matter where the numbers came from.
fn log_account_balance_changed<H: PerpHost>(
    context: &mut H,
    user: Address,
    b: &crate::margin::view::AccountWalletBalances,
    reason: AccountUpdateReason,
) {
    context.log(primitives::Log {
        address: PERP_DEX_ADDRESS,
        data: {
            use alloy_primitives::IntoLogData;
            crate::interface::IPerpDex::AccountBalanceChanged {
                user,
                reason: reason.code(),
                usdcBalance: b.usdc_balance,
                totalWalletBalance: b.total_wallet_balance,
                totalCrossWalletBalance: b.total_cross_wallet_balance,
            }
            .to_log_data()
        },
    });
}

/// Whole-blob account write — the wallet / fee-rate / nonce legs.
///
/// # ⚠️ It does NOT write `total_position_margin`, and cannot
///
/// `UserAccount::total_position_margin` (`Σ pos.margin`) is owned exclusively by [`save_position`],
/// and this function OVERWRITES whatever the caller's struct carries in that field with the value
/// currently in the store. That is not defensive tidying, it closes a real hazard: several paths
/// (`trading::settlement`'s flush, both `liquidation` legs, `addPositionMargin`,
/// `removePositionMargin`) take an owned `UserAccount` copy, then write a POSITION, then write the
/// account back — so a whole-blob save from a copy taken BEFORE the position write would silently
/// revert the aggregate's increment and the published `totalWalletBalance` would go stale. Making the
/// field un-clobberable here means the ordering of `save_account` against `save_position` does not
/// matter anywhere, which is the only version of this that stays correct as call sites move.
///
/// Cost is one resident-account read (the account is already resident on every path that reaches
/// here, and `mutate_account` / `mutate_account_balance` — which RMW in place and therefore cannot
/// clobber anything — carry the hot paths anyway).
///
/// A test fixture that wants a non-zero aggregate must create it the way production does, through
/// [`save_position`].
///
/// The same holds for the two cross-margin (P2) fields: `open_position_count` is owned by
/// [`save_position`] exactly like `total_position_margin`, and `liq_flags` by its dedicated
/// `mutate_account` writer (cross liquidation, P3). Both are carried over from the store too.
pub fn save_account<H: PerpHost>(
    context: &mut H,
    user: Address,
    mut account: UserAccount,
    reason: AccountUpdateReason,
) -> Result<(), PerpError> {
    {
        let stored = load_account_ref(context, user)?;
        account.total_position_margin = stored.total_position_margin;
        // The two cross-P2 fields are owned the same way: `open_position_count` by `save_position`
        // (written there alongside `total_position_margin`, so the same stale-copy hazard applies),
        // `liq_flags` by its own `mutate_account` writer (cross liquidation, P3). A whole-blob save
        // from a copy must not roll either back.
        account.open_position_count = stored.open_position_count;
        account.liq_flags = stored.liq_flags;
    }
    typed_store_mut(context).set_account(user, account);
    crate::fault::after_write()?;
    // The wallet moved ⇒ one snapshot at the end of the call, carrying `reason`. Ordering against
    // the write no longer matters (nothing is folded here); the drain reads the settled store.
    mark_account_snapshot_dirty(context, user, reason);
    Ok(())
}

/// Test-only stand-in for cross liquidation's `liq_flags` writer (`risk::cross_liquidation`, which
/// writes it the same way): sets or clears
/// [`crate::types::LIQ_FLAG_IN_LIQUIDATION`] on `user`'s stored account, through
/// [`mutate_account`] — the writer the flag is reserved for ([`save_account`] carries the stored
/// value over its caller's copy). Moves no balance, so it marks nothing.
#[cfg(test)]
pub(crate) fn set_in_liquidation_for_test<H: PerpHost>(
    context: &mut H,
    user: Address,
    on: bool,
) -> Result<(), PerpError> {
    mutate_account(context, user, |a| {
        if on {
            a.liq_flags |= crate::types::LIQ_FLAG_IN_LIQUIDATION;
        } else {
            a.liq_flags &= !crate::types::LIQ_FLAG_IN_LIQUIDATION;
        }
    })
}

/// A position's per-side resting-order aggregates — what [`save_position_reservation_only`] takes
/// and writes (defined with the typed store, whose `position_set_sides` records exactly them).
pub use crate::types::SideAggregates;

/// Position write for the paths that touch ONLY the per-side aggregates ([`SideAggregates`] — the
/// `Bid`/`Ask` that derived `ooIM` is computed from): an order resting, an order being cancelled, a
/// cancel-all clearing both sides.
///
/// It takes the four aggregates, not a position, and sets them on the STORED position in place
/// (`TypedPerpStore::position_set_sides`; the one-time materialization of a never-set position
/// otherwise): every other field is the store's by construction. So no caller can write back a
/// stale or funding-settled copy through it — `amount`, `margin`, `v_quote_balance`,
/// `last_funding_index`, `generation`, `margin_type` and `leverage` are out of its reach, in
/// release builds as much as in debug ones.
///
/// Two things it deliberately skips, and they are the same two facts:
///
/// * `save_position`'s `amount` zero-crossing hooks (open-position registry, per-user market index)
///   are dead work here — `amount` cannot move.
/// * it does **NOT** mark the user for an `AccountBalanceChanged` snapshot. Aggregates-only means no
///   wallet moved and no position state moved, which is exactly the condition under which Binance
///   pushes no `ACCOUNT_UPDATE` — see the trigger table on [`mark_account_snapshot_dirty`]. This is
///   what makes a pure placement and a pure cancel silent. Routing an aggregates-only write through
///   `save_position` instead would publish a snapshot for both.
///
/// That `margin` cannot move here is load-bearing rather than incidental: `Σ pos.margin` is half of
/// the `totalWalletBalance` this event publishes, so a `margin` edit slipping through this silent
/// route would move a PUBLISHED field with no snapshot to announce it — the exact payload/trigger
/// mismatch the narrowed payload exists to close.
///
/// Nor can `amount`, `v_quote_balance` or `last_funding_index`: the cross legs (`types::CrossLegs`,
/// cross P4) carry them, and this route skips their maintenance — it is what keeps a placement and
/// a cancel free of it. The one flush that may have re-anchored the index (a zero-payment funding
/// settle on a match's silent route) writes through
/// [`save_position_reservation_only_after_funding`].
pub fn save_position_reservation_only<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
    sides: SideAggregates,
) -> Result<(), PerpError> {
    // Resident (every caller has just read it): in place — CoW on the first write after a cold
    // fill only — and marked dirty by `position_set_sides`, which records just these four fields
    // for the undo log (so it never deep-copies the position for a rollback it may not need).
    if typed_store_mut(context).position_set_sides(user, market_id, sides) {
        return crate::fault::after_write();
    }
    // Not resident, or a never-set position: materialize what a read returns, then write it.
    let mut p = load_position(context, user, market_id)?;
    sides.apply(&mut p);
    typed_store_mut(context).set_position(user, market_id, p);
    crate::fault::after_write()
}

/// [`save_position_reservation_only`] for the one flush that may also have RE-ANCHORED the
/// position's funding index: a match's silent route (`trading::settlement` — a user who published
/// nothing and whose `amount`, `margin` and account are as stored), after `get_or_load` settled
/// funding with a payment that rounded to ZERO (a receiver's sub-unit credit: funding rounds
/// toward −∞, so a payer's never does). Nothing published moves, so the route stays
/// silent, but `last_funding_index` did, and a CROSSED non-zero position's leg
/// (`types::CrossLegs`, cross P4) carries it: it is mirrored here — silently too, the leg being no
/// published balance. Only a non-zero position CROSSED in force has a leg, and the leg is written
/// only when the leg the stored position implies moved — any of its `amount`, `v_quote_balance`
/// or `last_funding_index` (the first two are `debug_assert`ed unchanged, so in practice the
/// index).
pub fn save_position_reservation_only_after_funding<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
    pos: PerpPosition,
) -> Result<(), PerpError> {
    let old_leg = crate::margin::margin_type::cross_leg_of(
        market_id,
        &*load_position_ref(context, user, market_id)?,
    );
    let new_leg = crate::margin::margin_type::cross_leg_of(market_id, &pos);
    if new_leg != old_leg {
        set_cross_leg(context, user, market_id, new_leg)?;
    }
    // The position write itself. Unlike [`save_position_reservation_only`], which takes only the
    // aggregates, this route takes the caller's whole position (it must carry the new index), so
    // what else must not have moved is asserted instead.
    #[cfg(debug_assertions)]
    {
        let old = load_position_ref(context, user, market_id)?;
        debug_assert_eq!(
            (
                old.amount,
                old.margin,
                old.v_quote_balance,
                old.generation,
                old.margin_type,
                old.liq_quarantined
            ),
            (
                pos.amount,
                pos.margin,
                pos.v_quote_balance,
                pos.generation,
                pos.margin_type,
                pos.liq_quarantined
            ),
            "save_position_reservation_only_after_funding on a path that moved more than the \
             per-side aggregates and the funding index"
        );
    }
    typed_store_mut(context).set_position(user, market_id, pos);
    crate::fault::after_write()
}

/// [`save_order`] taking the order BY VALUE — the place path owns its `Order`, so this skips the
/// clone that `save_order(&Order)` forces.
pub fn save_order_owned<H: PerpHost>(
    context: &mut H,
    order_id: &[u8; 32],
    order: Order,
) -> Result<(), PerpError> {
    typed_store_mut(context).set_order(order_id, order);
    crate::fault::after_write()
}

/// In-place RMW of a user's account blob (mirror of [`mutate_market_hot`]): fast-path mutates the
/// deferred `Struct` already in the overlay (zero clone — no `usdc_balance` String copy); slow-path
/// loads once → mutate → store. Used by the folded fee-rate / nonce setters AND by wallet
/// credit/debit sites that previously did `load_account` (owned clone) → mutate → `save_account`
/// (clone again): routing those through here removes both `UserAccount` deep clones (each of which
/// heap-allocates the `usdc_balance` String) on the warm path. Byte-identical final blob to
/// load→modify→save, so it is golden-neutral.
pub fn mutate_account<H: PerpHost, R>(
    context: &mut H,
    user: Address,
    f: impl FnOnce(&mut UserAccount) -> R,
) -> Result<R, PerpError> {
    // Fast path: resident in the typed store → in-place &mut (CoW lift on first write).
    if let Some(a) = typed_store_mut(context).account_mut(user) {
        let r = f(a);
        crate::fault::after_write()?;
        return Ok(r);
    }
    // Deleted/absent fallback: materialize the default, mutate, and store it.
    let mut a = load_account(context, user)?;
    let r = f(&mut a);
    typed_store_mut(context).set_account(user, a);
    crate::fault::after_write()?;
    Ok(r)
}

/// [`mutate_account`] for mutations that MOVE a balance (`credit_perp` / `debit_perp`): marks the
/// user for an end-of-call `AccountBalanceChanged` snapshot.
///
/// Split from `mutate_account` (which stays silent) so neither path pays for change DETECTION. The
/// caller always knows whether it moved money, and marking unconditionally is the fail-safe
/// direction — a redundant snapshot is harmless, a missing one is not. `mutate_account` therefore
/// serves only the writes that provably cannot move a balance: fee-rate updates and the like (the
/// per-placement nonce bump has its own field write, [`save_user_nonce`]). Detecting instead cost
/// those a `usdc_balance` String clone per call for a comparison that could never fire.
pub fn mutate_account_balance<H: PerpHost, R>(
    context: &mut H,
    user: Address,
    reason: AccountUpdateReason,
    f: impl FnOnce(&mut UserAccount) -> R,
) -> Result<R, PerpError> {
    // No after-image is carried out of here: the drain re-reads the settled store, which is what
    // makes the event byte-identical to `getAccount`. That also removed the `a.clone()` the fast path
    // used to pay purely to hand the emitter a payload — a full `UserAccount` deep clone,
    // `usdc_balance` String allocation included, on every credit/debit.
    let r = if let Some(a) = typed_store_mut(context).account_mut(user) {
        f(a)
    } else {
        let mut a = load_account(context, user)?;
        let r = f(&mut a);
        typed_store_mut(context).set_account(user, a);
        r
    };
    crate::fault::after_write()?;
    mark_account_snapshot_dirty(context, user, reason);
    Ok(r)
}

/// Attaches the batch single-initiator working-set for `owner` (see
/// [`crate::typed_store::TypedPerpStore::begin_batch`]). Called by `drive_batch` before
/// the item loop; every account/position/buy/sell access whose subject is `owner` then routes to a
/// batch-scoped local instead of the main store, flushed once by [`flush_batch_ws`].
pub fn begin_batch_ws<H: PerpHost>(context: &mut H, owner: Address) {
    typed_store_mut(context).begin_batch(owner);
    crate::fault::note_batch(true);
}

/// Flushes the batch working-set into the main store and detaches it (see
/// [`crate::typed_store::TypedPerpStore::flush_batch`]). Called by `drive_batch` once every item
/// ran to an outcome (accepted, or rejected write-clean), before the driver returns. An item that
/// fails after writing never reaches it: the driver returns the error unflushed, and the shell's
/// rollback past the attach (`Undo::BatchBegin`) drops the working set.
pub fn flush_batch_ws<H: PerpHost>(context: &mut H) {
    typed_store_mut(context).flush_batch();
    crate::fault::note_batch(false);
    crate::fault::after_write_deferred();
}


// Fee rates (ppm, maker signed) + nonce are folded into UserAccount (per-user, co-read with the account on the hot
// placement path). Reads go through `load_account_ref` (Arc bump — never clones the usdc_balance
// String); writes RMW the account blob in place.

pub fn load_user_fee_rates<H: PerpHost>(
    context: &mut H,
    user: Address,
) -> Result<UserFeeRates, PerpError> {
    let a = load_account_ref(context, user)?;
    Ok(UserFeeRates {
        maker_fee_ppm: a.maker_fee_ppm,
        taker_fee_ppm: a.taker_fee_ppm,
    })
}

pub fn save_user_fee_rates<H: PerpHost>(
    context: &mut H,
    user: Address,
    rates: UserFeeRates,
) -> Result<(), PerpError> {
    mutate_account(context, user, |a| {
        a.maker_fee_ppm = rates.maker_fee_ppm;
        a.taker_fee_ppm = rates.taker_fee_ppm;
    })
}

/// The global maker-rebate bound `R` in ppm (`setMaxMakerRebate`); an absent key is 0, i.e.
/// rebates disabled. Byte tier, like the other parameterless scalars.
pub fn load_max_maker_rebate<H: PerpHost>(context: &mut H) -> Result<u64, PerpError> {
    let buf = load_blob(context, max_maker_rebate_key())?;
    if buf.is_empty() {
        return Ok(0);
    }
    decode(&buf)
}

/// Writes the maker-rebate bound `R` (ppm). Bounds are the caller's (`setMaxMakerRebate`).
pub fn save_max_maker_rebate<H: PerpHost>(context: &mut H, ppm: u64) -> Result<(), PerpError> {
    let buf = encode(&ppm)?;
    store_blob(context, max_maker_rebate_key(), &buf)
}

/// The per-market fee total (`getMarketFeeTotal`): a `u128`, read from either compact form (see
/// [`add_market_fee_total`]).
pub fn load_market_fee_total<H: PerpHost>(
    context: &mut H,
    market_id: u64,
) -> Result<u128, PerpError> {
    // Byte tier (the write side `add_market_fee_total` already uses store_blob) — off the Struct tier.
    let buf = load_blob(context, market_fee_total_key(market_id))?;
    if buf.is_empty() {
        return Ok(0);
    }
    decode(&buf)
}

/// Adds `amount` to the market's fee total, EXACTLY: the total is a `u128`, so this cannot fail
/// (beyond the storage layer). It runs after writes on both of its paths: `credit_fee_recipient`
/// in `finalize_apply`, and the match flush's `FeeCredit` replay, which also runs on a
/// liquidation's book leg inside the sweep. As a `u64` `checked_add` ("fee total overflow") it was
/// an `Err` after writes there. It only ever grows, by at most `u64::MAX` per credit, so `2^128`
/// needs `2^64` credits.
///
/// Encoded with [`encode_compact_u128`]: byte-identical to the former `u64` blob
/// while the total fits a `u64`.
pub fn add_market_fee_total<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    amount: u64,
) -> Result<(), PerpError> {
    if amount == 0 {
        return Ok(());
    }
    let total = load_market_fee_total(context, market_id)? + u128::from(amount);
    let buf = encode_compact_u128(total)?;
    store_blob(context, market_fee_total_key(market_id), &buf)
}

// ── PerpPosition ──────────────────────────────────────────────────────────────

/// The position of `(user, market)`. One that was never written reads as
/// [`crate::margin::margin_type::never_set_position`] — the default position, margin type CROSSED.
pub fn load_position<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
) -> Result<PerpPosition, PerpError> {
    use crate::typed_store::Resident;
    match typed_store_mut(context).position(user, market_id) {
        Resident::Hit(p) => return Ok(p.clone()),
        Resident::Deleted => return Ok(crate::margin::margin_type::never_set_position()),
        Resident::Miss => {}
    }
    Ok(cold_fill_position(context, user, market_id)?
        .map(|p| (*p).clone())
        .unwrap_or_else(crate::margin::margin_type::never_set_position))
}

/// Zero-copy position read (点1): `Arc<PerpPosition>`, no per-read clone. Defaulted like
/// [`load_position`] (absent → the never-set position) so call sites keep `p.field` (Deref)
/// ergonomics.
/// PURE reads only (margin / size / entry checks). Fill/settlement RMW keep [`load_position`] +
/// [`save_position`].
pub fn load_position_ref<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
) -> Result<std::sync::Arc<PerpPosition>, PerpError> {
    use crate::typed_store::Resident;
    // Hot path: resident Arc, refcount bump only.
    if let Some(arc) = typed_store_mut(context).position_arc(user, market_id) {
        return Ok(arc);
    }
    // Deleted (definitively absent) must NOT fall through to the stale committed store.
    if matches!(
        typed_store_mut(context).position(user, market_id),
        Resident::Deleted
    ) {
        return Ok(std::sync::Arc::new(crate::margin::margin_type::never_set_position()));
    }
    Ok(cold_fill_position(context, user, market_id)?
        .unwrap_or_else(|| std::sync::Arc::new(crate::margin::margin_type::never_set_position())))
}

/// Does saving `new` over the stored `old` amount end the position's life — go flat, or change sign?
/// [`save_position`] bumps `PerpPosition::generation` on exactly this.
#[inline]
pub(crate) fn position_life_ended(old: i64, new: i64) -> bool {
    old != 0 && (new == 0 || (old < 0) != (new < 0))
}

pub fn save_position<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
    pos: &PerpPosition,
    reason: AccountUpdateReason,
) -> Result<(), PerpError> {
    // Maintain the per-market open-position registry on an `amount` zero-crossing.
    // save_position is the single choke point for ALL position writes, so this hook
    // cannot be missed. The registry is only touched when membership changes
    // (open: 0 -> !=0, close: !=0 -> 0); every other save pays just one
    // typed-sub-map-cheap position read (the position is already resident).
    //
    // The SAME already-paid read supplies `old.margin` for the `Σ pos.margin` aggregate below —
    // which is the whole reason that aggregate is affordable here and the deleted `total_perp_collateral`
    // was not (see `types::UserAccount::total_position_margin`).
    let (old_amount, old_margin, old_generation, old_margin_type, old_quarantined, old_leg) = {
        let old = load_position_ref(context, user, market_id)?;
        let leg = crate::margin::margin_type::cross_leg_of(market_id, &old);
        (old.amount, old.margin, old.generation, old.margin_type, old.liq_quarantined, leg)
    };
    // `margin_type` is a SETTING with exactly one writer, `setMarginType`, which goes through
    // [`save_position_margin_type_only`]. Every other position write comes through here: fills,
    // funding, liquidation and ADL. None of them may move it. A path that rebuilt a position from a
    // default, or reset the byte, would silently put an ISOLATED user back on CROSSED (0) with no
    // event. Checked from the read the registry hook already pays for.
    debug_assert_eq!(
        old_margin_type, pos.margin_type,
        "save_position: {user} market {market_id} moved margin_type — only setMarginType \
         (save_position_margin_type_only) may write it"
    );
    // "A flat position holds no margin", enforced at the ONE door every `pos.margin` write comes
    // through rather than per market at snapshot time.
    //
    // This assertion used to live in `margin::view::index_account_wallet_balances`, per member market
    // of the per-user index, where it guarded the emit path's Σ walk: an order-list leg can flip index
    // membership (a placement adds a market, a cancel drops one) WITHOUT marking the user for a
    // snapshot, so a flat market carrying margin would have made a pure placement move
    // `totalWalletBalance` silently. That walk is GONE — `totalWalletBalance` reads the stored
    // aggregate and no longer depends on the index at all — so the argument is no longer
    // load-bearing. The INVARIANT is still true and still worth stating, and it belongs here: this is
    // where it can be violated, it is checked on every position write instead of only on markets that
    // happen to be in an index when a snapshot is published, and it is what makes
    // `Σ_index pos.margin == Σ_all pos.margin` (so `getAccount`'s index-driven cross-check below can
    // validate an aggregate maintained over ALL markets).
    //
    // ⚠️ IT COVERS `margin` AND NOTHING ELSE, and in particular NOT
    // `pos.cumulative_realized_pnl`. A flat position carrying a non-zero `cr` is the intended
    // state — that field is a lifetime statistic that has to survive a close and a reopen, which
    // is the whole reason it is stored (see `types::PerpPosition`). The argument above is about
    // MONEY: `Σ pos.margin` is half of a published balance, and `cr` is in no balance identity.
    debug_assert!(
        pos.amount != 0 || pos.margin == 0,
        "save_position: {user} market {market_id} written flat but holding margin {} — every close \
         must zero `margin` alongside `amount`",
        pos.margin
    );
    // CROSS MARGIN (P2): an effective-CROSSED position holds NO silo — `pos.margin` is Binance's
    // `isolatedWallet`, which is 0 on every cross row. Its collateral is the shared cross wallet
    // (`perp_wallet_balance`), its initial margin is DERIVED into `availableBalance` instead of
    // being moved out of the wallet, and its funding, PnL and fees settle against the wallet. A
    // non-zero margin here would be money counted twice: once in `Σ pos.margin`
    // (`totalWalletBalance`) and once as cross collateral by the account fold
    // (`margin::view::cross_fold`), which ignores it.
    //
    // A `debug_assert`, not an `[INVARIANT]` reject: this door is reached from the liquidation
    // sweep (every close leg and ADL fill writes through here), where an `Err` after writes is the
    // candidate's skip and QUARANTINE (T4) — a release-mode reject here would turn a reporting
    // invariant into a permanently unliquidatable position. It stays a `debug_assert`, so a
    // reporting invariant never becomes a skip. Total: `effective_margin_type` has no error path.
    debug_assert!(
        crate::margin::margin_type::effective_margin_type(pos) != crate::types::MarginType::Crossed
            || pos.margin == 0,
        "save_position: {user} market {market_id} is CROSSED in force but holds isolated margin {} \
         — a cross position's collateral is the cross wallet, never a silo",
        pos.margin
    );
    if old_amount == 0 && pos.amount != 0 {
        registry_add(context, market_id, user)?;
    } else if old_amount != 0 && pos.amount == 0 {
        registry_remove(context, market_id, user)?;
    }
    // ── The cross legs (`types::CrossLegs`) — THE single maintenance point (cross P4) ─────────
    //
    // This market's CROSS LEG — `amount`, `v_quote_balance`, `last_funding_index` of a position
    // CROSSED in force and non-zero (see `types::CrossLegs` for the invariant) — set from the
    // position being stored, so the cross health check (`margin::view::cross_health`) can price the
    // account from the account blob and this list, with no position walk. Compared against the
    // leg of the OLD position, from the same already-paid read: a write that moves none of the
    // three (a margin-only write, an isolated position, a `0 → 0` re-anchor) touches nothing; one
    // that does rewrites this user's one list key — only ever on a call that moves a cross
    // position, never on a placement or a cancel. Total but for the storage layer: setting a leg
    // returns only a storage-layer `Err` (a cold load of the list that does not decode), J4's one
    // allowed kind.
    //
    // BEFORE the position write, not after it: what follows that write can still return an `Err`
    // (the per-user index's cap). Every caller of a failed write is rolled back whole today — the
    // call shell's checkpoint, a batch's whole-transaction revert (T4), the sweep's per-candidate
    // checkpoint — so this order is belt-and-braces now: it was load-bearing under abort-forward,
    // when a batch KEPT a failed item's writes. A leg set after them would then be missing under a
    // stored non-zero CROSSED position, which the sweep, ADL and the flag's end judge by the legs
    // alone. Set first, the leg and the position are written together or not at all, whatever a
    // future caller keeps.
    let new_leg = crate::margin::margin_type::cross_leg_of(market_id, pos);
    if new_leg != old_leg {
        set_cross_leg(context, user, market_id, new_leg)?;
    }
    // ── `MarketHot::open_interest` — THE single maintenance point (freeze-round spec D3 / Q23) ──
    //
    // OI is the market's LONG side, `Σ max(amount, 0)`, moved here by this position's change of it
    // from the SAME already-paid read as the hooks above — every `amount` write in the engine comes
    // through this door (fills through the match flush: takers, makers, batches, signed and fired
    // orders, both liquidation book legs; ADL winners and losers; dust write-offs). The writes that
    // bypass it cannot move `amount`: `_leverage_only` / `_margin_type_only` /
    // `_reservation_only_after_funding` assert it unchanged, `_reservation_only` takes only the side
    // aggregates, `quarantine_position` / `rearm_position` write one flag. A flip counts only its
    // long side (it leaves through `max(new, 0) = 0` or arrives from `max(old, 0) = 0`); a
    // self-trade nets to nothing; a margin-only or funding write moves 0 and writes nothing.
    // Mid-call the two sides can differ (a flush saves its participants one by one, ADL its
    // winners before its loser); at the end of every call OI equals the short side too.
    //
    // Next to the cross leg, BEFORE the position write, for the same belt-and-braces reason: the
    // two are written together with the position or not at all, whatever a future caller keeps.
    // Saturating (total) — this door is reached from the liquidation sweep.
    apply_open_interest_delta(context, market_id, old_amount, pos.amount)?;
    // ── `PerpPosition::generation` — THE single maintenance point ──────────────────────────────
    //
    // A position's life ENDS when a non-zero `amount` goes to 0 or changes sign; the next one (or
    // the remainder of a flip) is a new generation. Detected here because this is the one door
    // every `amount` write comes through, from the SAME already-paid read as the registry hook —
    // no extra load. Set from the STORED value, overriding whatever the caller's struct carries:
    // the caller loaded the position and edited `amount` / `margin` / …, never this, so ownership
    // here means no call site has to remember it and a stale copy cannot roll it back. It is what
    // a position-bound conditional order is compared with: by the match that ends the position,
    // which cancels the ones of an older life (`trading::algo::cancel_dead_conditionals`, called by
    // its flush once every position is saved), and again when one that match missed would fire or
    // activate.
    //
    // Per SAVE, not per fill: a match flushes each participant once. That loses nothing, because
    // every fill one match applies to one participant moves their `amount` the same way (a maker's
    // orders a taker hits are all on one side; a self-trade's two legs net to zero), so "the saved
    // amount is 0 or of the other sign" is exactly "it reached zero on the way" — a position cannot
    // touch zero and come back to the same sign inside one save. The exception is a FOK that fills
    // its owner's own resting order among others: it may pass through zero and back, and the amounts
    // before and after are then those of one position, whose life did not end.
    let life_ended = position_life_ended(old_amount, pos.amount);
    let mut stored = pos.clone();
    stored.generation = if life_ended {
        old_generation.wrapping_add(1)
    } else {
        old_generation
    };
    // ── `PerpPosition::liq_quarantined` — owned here exactly like `generation` (T4) ────────────
    //
    // The quarantine protects THIS life of the position, so it ends with it: a full close or a
    // flip, by ANY route — a user order, a maker fill, a fired stop, an ADL fill (setLeverage
    // cannot end a life; a liquidation of the position itself is refused while it is
    // quarantined). Set from the STORED value, from the same already-paid read, overriding the
    // caller's copy; its only setter is `quarantine_position`, which runs between sweep
    // candidates, and its only other clearer the admin's `rearm_position` (v46 E,
    // `rearmLiquidation`), a top-level call of its own — neither between a caller's load and this
    // write — so a caller's copy always agrees, which the `debug_assert` holds every route to.
    debug_assert_eq!(
        pos.liq_quarantined, old_quarantined,
        "save_position: {user} market {market_id} — only quarantine_position / rearm_position \
         write liq_quarantined"
    );
    stored.liq_quarantined = old_quarantined && !life_ended;
    typed_store_mut(context).set_position(user, market_id, stored);
    crate::fault::after_write()?;
    // Per-user market index: the SAME zero-crossing, but evaluated AFTER the write — the
    // leave branch re-reads the position to decide whether the user still has anything here,
    // so it has to see the new `amount`.
    sync_user_market_membership(context, user, market_id, old_amount != 0, pos.amount != 0)?;
    // ── `Σ pos.margin` on the account blob — THE single maintenance point ──────────────────────
    //
    // `totalWalletBalance = perp_wallet_balance + Σ pos.margin` is a PUBLISHED field (both account
    // views and `AccountBalanceChanged`), and the Σ leg is now stored rather than walked, so the emit
    // path is one account load instead of an index load plus a position load per member market. The
    // delta comes from the `old_margin` the registry hook already paid for, so this costs no extra
    // read — only the account write, and only when the margin actually moved.
    //
    // ⚠️ This is the ONLY place the aggregate may be touched. `save_position` is the single door
    // for every `pos.margin` write (`TypedPerpStore::set_position` / `position_mut` /
    // `position_set_sides` have no caller outside this file's position routes — verified by grep,
    // and the last cannot reach `margin`), and `save_position_reservation_only`
    // takes only the side aggregates, so it cannot change `margin`, which is precisely why the
    // aggregate is cheap: it does NOT move on an order resting or being cancelled. A second
    // maintenance site, or one added to the reservation-only route, re-opens exactly the drift
    // `margin::view::index_account_scalars`' `debug_assertions` cross-check exists to catch.
    //
    // Conditional on a non-zero delta so the many saves that move only `amount` / `v_quote_balance`
    // do not dirty the account key for a no-op. Deterministic — the condition is a comparison of two
    // stored integers, identical on every node. (A leverage-only write does not reach here at all
    // any more; it has [`save_position_leverage_only`].)
    //
    // ── `UserAccount::open_position_count` — THE single maintenance point (cross P2) ─────────────
    //
    // The same zero-crossing the registry hook above acts on: `+1` when this market's position
    // opens from flat, `−1` when it closes to flat. A flip crosses no zero and moves nothing; a
    // `0 → 0` write (funding re-anchor, a dust write-off of a flat record) moves nothing. Folded
    // into the SAME account mutation as the margin aggregate, so an open or close whose margin
    // also moved still costs one account write.
    //
    // SATURATING, not checked: this door is reached from the liquidation sweep, where an `Err`
    // after writes is the candidate's skip and quarantine (T4). It stays total, so a reporting
    // invariant never becomes a skip. The count is bounded by `MAX_USER_MARKETS` (16) — a non-zero
    // position keeps its market in the per-user index — so neither end is reachable; the
    // `debug_assert`s say so, and `margin::view::index_account_scalars` re-walks the index against
    // the stored count.
    //
    // ── …and the closes the end of the call must SETTLE (cross P3) ─────────────────────────────
    //
    // A `−1` crossing can leave something behind that only the account's LAST close of a kind may
    // resolve, by whatever route it closed — a user order, a maker fill, a fired conditional, a
    // liquidation of either margin type, an ADL fill on either side:
    //
    // * the count reaches 0 — the last position, cross or isolated. With the wallet below zero at
    //   that point, the insurance fund clears it (owner decision Q8 — `risk::negative_balance`);
    // * a CROSSED position closes while the account is IN LIQUIDATION or QUARANTINED (either
    //   `liq_flags` bit, `has_liq_flags`) — if it was the last cross position, the flags must end
    //   with it (`risk::cross_liquidation::end_flag_without_cross_position`): no sweep visits an
    //   account that is in no cross market's registry, so nothing else would ever clear bit 0, and
    //   the quarantine (bit 1, T4) protects the account's cross positions, so it ends when the last
    //   of them closes.
    //
    // Neither is acted on HERE. This write is mid-path on every one of those routes: the caller
    // still holds the account it is about to write back (the match flush, both liquidation legs,
    // ADL — position BEFORE account), so a wallet credit made now would be overwritten by that
    // copy, and the wallet that decides the clearance is the one the call ENDS with (a taker's fee
    // is debited after its close is saved). So the user is only RECORDED, call-scoped, and the
    // end of the call settles it (`flush_account_snapshots`). The record costs a `BTreeMap` insert
    // on these closes only, from the account mutation the crossing makes anyway.
    let count_delta: i8 = match (old_amount != 0, pos.amount != 0) {
        (false, true) => 1,
        (true, false) => -1,
        _ => 0,
    };
    if pos.margin != old_margin || count_delta != 0 {
        // In `i128`, and TOTAL: two `i64` margins differ by < 2^64, and the stored `Σ` is `i128`
        // with `|Σ| < 2^68` (≤ `MAX_USER_MARKETS` positions of `i64` margin), so neither the delta
        // nor the new aggregate can overflow. This door is reached after the registry, cross-leg,
        // position and index writes above — and from the liquidation sweep, where an `Err` after
        // writes is the candidate's skip and quarantine (T4) — so an overflow check here would be
        // an `Err` after writes; there is none.
        let delta = i128::from(pos.margin) - i128::from(old_margin);
        let closed_crossed = count_delta == -1
            && crate::margin::margin_type::effective_margin_type(pos)
                == crate::types::MarginType::Crossed;
        // `mutate_account`'s two paths, not `mutate_account_balance`: this is not a WALLET move
        // (no `credit_perp`/`debit_perp`), and `save_position` marks the snapshot itself two lines
        // below, so marking here as well would be redundant. The edit reaches the two totals only
        // (`AccountTotals`), which is what lets the resident path record just them for the undo
        // log (`account_totals_mut`) instead of deep-copying the account.
        let edit = |t: crate::types::AccountTotals<'_>| {
            *t.total_position_margin += delta;
            match count_delta {
                1 => {
                    debug_assert!(
                        (*t.open_position_count as usize) < crate::types::MAX_USER_MARKETS,
                        "save_position: {user} opens a position with open_position_count {} \
                         already at MAX_USER_MARKETS",
                        t.open_position_count
                    );
                    *t.open_position_count = t.open_position_count.saturating_add(1);
                }
                -1 => {
                    debug_assert!(
                        *t.open_position_count > 0,
                        "save_position: {user} closes a position with open_position_count 0"
                    );
                    *t.open_position_count = t.open_position_count.saturating_sub(1);
                }
                _ => {}
            }
            count_delta == -1
                && (*t.open_position_count == 0 || (closed_crossed && t.has_liq_flags()))
        };
        let settle = if let Some(t) = typed_store_mut(context).account_totals_mut(user) {
            let settle = edit(t);
            crate::fault::after_write()?;
            settle
        } else {
            let mut a = load_account(context, user)?;
            let settle = edit(a.totals_mut());
            typed_store_mut(context).set_account(user, a);
            crate::fault::after_write()?;
            settle
        };
        if settle {
            typed_store_mut(context).note_account_to_settle(user, market_id);
        }
    }
    // Position state moved (`amount` / `v_quote_balance` / `margin`) ⇒ one snapshot at the end of
    // the call. Binance's `ACCOUNT_UPDATE` carries a `P[]` array for exactly this, and its own
    // trigger sentence is "since there's no change on positions" — so a change IS the trigger.
    // Aggregates-only writes must NOT come through here; they have
    // [`save_position_reservation_only`], and a leverage-only write has
    // [`save_position_leverage_only`].
    mark_account_snapshot_dirty(context, user, reason);
    Ok(())
}

/// Position write for the one path that touches ONLY `leverage`: `risk::set_leverage_core`.
///
/// # Why this route exists — `setLeverage` moves NOTHING this event publishes
///
/// `AccountBalanceChanged` carries three balances: `usdcBalance`, `totalCrossWalletBalance`
/// (= `perp_wallet_balance`) and `totalWalletBalance` (= that plus `Σ pos.margin`). A leverage
/// change writes none of them:
///
/// * it performs NO account write, so neither `usdc_balance` nor `perp_wallet_balance` can move;
/// * `risk::rebalance_order_margin_for_leverage` is a pure GATE — it takes `&PerpPosition`, writes
///   nothing and returns only `Ok`/`Err`, so changing leverage on a LIVE position does **not**
///   reallocate `pos.margin`; and `save_position`'s `Σ pos.margin` maintenance is conditional on
///   `pos.margin != old_margin`, which is why it never fired on this path either;
/// * `leverage` itself is not a field of this event (nor of Binance's `ACCOUNT_UPDATE.a.P[]`, whose
///   ten fields carry no leverage) — it has its own `LeverageChanged` log.
///
/// So routing it through [`save_position`] published a row that was byte-identical to the previous
/// state: a duplicate with no news in it. The `SELECTORS` note in [`crate::call`] already conceded
/// as much ("this snapshot carries no CHANGED field"), justifying it as the fail-safe direction. It
/// is not the fail-safe direction any more, because the row now has to carry a `reason`, and there is
/// no truthful reason for "nothing changed" — `Multiple`, `ADJUSTMENT` or `ORDER` would each be a
/// label a consumer would act on. The honest fix is the one a pure placement and a pure cancel
/// already use: a write route that marks nobody.
///
/// This is a STATIC, route-based argument, exactly like [`save_position_reservation_only`]'s — never
/// a before/after value comparison, which is the machinery `mark_account_snapshot_dirty` deleted for
/// cost. The `debug_assert`s below are what keep it static: everything except `leverage` must be
/// unchanged, or this route is being used by a path it does not describe.
pub fn save_position_leverage_only<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
    pos: PerpPosition,
) -> Result<(), PerpError> {
    #[cfg(debug_assertions)]
    {
        let old = load_position_ref(context, user, market_id)?;
        debug_assert_eq!(
            (position_state_fields(&old), old.margin_type),
            (position_state_fields(&pos), pos.margin_type),
            "save_position_leverage_only on a path that changed more than `leverage` — this route \
             marks NOBODY, so any other move would never reach the event stream"
        );
    }
    typed_store_mut(context).set_position(user, market_id, pos);
    crate::fault::after_write()
}

/// Position write for the one path that touches ONLY `margin_type`: `setMarginType`
/// (`margin_type::set_margin_type_core`).
///
/// The sibling of [`save_position_leverage_only`], on the same STATIC, route-based argument, and
/// stronger: a margin-type change is only ever allowed on a FLAT position with no order in the
/// market (`-4047` / `-4048` refuse anything else before this runs), so there is no `amount`, no
/// `margin`, no `Bid`/`Ask` for any published number to be derived from — nothing an
/// `AccountBalanceChanged` row or a `PositionChanged` row carries can move, and this route marks
/// nobody. The change has its own `MarginTypeChanged` log. Not [`save_position`]: there is no
/// zero-crossing (`amount` is 0 before and after), so the registry, the per-user market index and
/// `generation` have nothing to do — and a flat, order-free market is not in the user's index.
///
/// The `debug_assert`s keep it static: everything except `margin_type` must be unchanged, and the
/// position must be flat and order-free, or this route is being used by a path it does not
/// describe.
pub fn save_position_margin_type_only<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
    pos: PerpPosition,
) -> Result<(), PerpError> {
    #[cfg(debug_assertions)]
    {
        let old = load_position_ref(context, user, market_id)?;
        debug_assert_eq!(
            (position_state_fields(&old), old.leverage),
            (position_state_fields(&pos), pos.leverage),
            "save_position_margin_type_only on a path that changed more than `margin_type` — this \
             route marks NOBODY, so any other move would never reach the event stream"
        );
        debug_assert!(
            old.amount == 0 && old.total_buy_qty == 0 && old.total_sell_qty == 0,
            "save_position_margin_type_only on {user} market {market_id} with a position or \
             resting orders — `setMarginType` must have refused (-4047 / -4048)"
        );
    }
    typed_store_mut(context).set_position(user, market_id, pos);
    crate::fault::after_write()
}

/// Everything on a [`PerpPosition`] except its two SETTINGS (`leverage`, `margin_type`) — the
/// fields the settings-only routes ([`save_position_leverage_only`],
/// [`save_position_margin_type_only`]) assert they leave untouched.
#[cfg(debug_assertions)]
#[allow(clippy::type_complexity)]
fn position_state_fields(
    p: &PerpPosition,
) -> (i64, i64, i64, u64, u64, u64, u64, i128, i128, u64, bool) {
    (
        p.amount,
        p.v_quote_balance,
        p.margin,
        p.total_buy_qty,
        p.total_buy_notional,
        p.total_sell_qty,
        p.total_sell_notional,
        // `last_funding_index` too: only a funding settlement moves it, and a settings change
        // settles nothing.
        p.last_funding_index,
        // `cumulative_realized_pnl` too: nothing but a CLOSE may move it, and a settings change
        // closes nothing. It is not a balance, so unlike the fields above it would not desync a
        // published total — it would corrupt a lifetime statistic, silently.
        p.cumulative_realized_pnl,
        // And `generation`, owned by `save_position`: a stale copy written back here would revive
        // the position-bound conditional orders of a life that has ended.
        p.generation,
        // And the liquidation quarantine (T4), owned by `save_position`, set by
        // `quarantine_position` alone and otherwise cleared only by `rearm_position` (v46 E): a
        // settings route may neither set nor clear it.
        p.liq_quarantined,
    )
}

/// Sets `user`'s ISOLATED position in `market_id` QUARANTINED from liquidation (T4, owner decision
/// 3) — the liquidation sweep's call, after it rolled back a candidate whose attempt faulted
/// inside the candidate's own checkpoint. [`PerpPosition::liq_quarantined`]'s ONLY setter.
///
/// **Silent**, by construction: it writes the one flag on the stored position and nothing else —
/// no registry, no per-user index, no cross leg, no account, no snapshot mark, no settle record, no
/// log. The flag is in no published field (only the `getLiquidationQuarantine` view reads it, v46
/// E), so there is nothing to announce; the sweep's own skip event is the record. Idempotent: an
/// already-quarantined position is not re-written.
///
/// It runs BETWEEN candidates (after the faulted one's revert), so no caller holds a copy of the
/// position across it, and [`save_position`] — which carries the stored flag and clears it when the
/// position's life ends — sees it on its next read.
pub(crate) fn quarantine_position<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
) -> Result<(), PerpError> {
    let mut p = load_position(context, user, market_id)?;
    debug_assert!(
        p.amount != 0
            && crate::margin::margin_type::effective_margin_type(&p)
                != crate::types::MarginType::Crossed,
        "quarantine_position: {user} market {market_id} is flat or CROSSED in force — a cross \
         candidate's quarantine is its account's LIQ_FLAG_QUARANTINED"
    );
    if p.liq_quarantined {
        return Ok(());
    }
    p.liq_quarantined = true;
    typed_store_mut(context).set_position(user, market_id, p);
    crate::fault::after_write()
}

/// Clears `user`'s ISOLATED position's quarantine in `market_id` — the admin's
/// `rearmLiquidation(user, marketId, 0)` (v46 E, `docs/perpdex-v46-spec.md` Q64–Q66), once the
/// handler has checked that the position is non-zero, ISOLATED in force and flagged. Shaped like
/// [`quarantine_position`], its mirror: it writes the one flag on the stored position and nothing
/// else, silently (the handler logs `LiquidationRearmed`).
///
/// The flag's only clearer besides [`save_position`]'s end-of-life clear. It runs as its own
/// top-level admin call, so no caller holds a copy of the position across it — the argument that
/// makes [`quarantine_position`] safe between sweep candidates — and `save_position`'s assertion
/// and the settings routes' rule (`position_state_fields`: neither set nor clear it) hold
/// unchanged. Nothing is judged here: the next sweep that reaches the position probes it as
/// un-quarantined and applies the normal rules.
pub(crate) fn rearm_position<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
) -> Result<(), PerpError> {
    let mut p = load_position(context, user, market_id)?;
    debug_assert!(
        p.amount != 0
            && p.liq_quarantined
            && crate::margin::margin_type::effective_margin_type(&p)
                != crate::types::MarginType::Crossed,
        "rearm_position: {user} market {market_id} is flat, CROSSED in force or not quarantined"
    );
    p.liq_quarantined = false;
    typed_store_mut(context).set_position(user, market_id, p);
    crate::fault::after_write()
}

// ── Per-market open-position registry ──────────────────────────────────────
// The first enumerable set of open positions per market. Written by the
// save_position zero-crossing hook (above); enumerated by the liquidation sweep.
// Stored as raw concatenated 20-byte addresses (mirrors the level-FIFO
// pack_order_ids pattern); insertion order is preserved (deterministic across
// validators). An empty blob deletes the key. Membership is exact — closed
// positions are removed — so the set never grows unbounded.

fn unpack_addresses(buf: &[u8]) -> Result<Vec<Address>, PerpError> {
    if buf.len() % 20 != 0 {
        return Err(perp_err("corrupt position-registry blob"));
    }
    Ok(buf.chunks_exact(20).map(Address::from_slice).collect())
}

/// Loads the set of addresses with an open position in `market_id` (insertion order).
pub fn load_position_registry<H: PerpHost>(
    context: &mut H,
    market_id: u64,
) -> Result<Vec<Address>, PerpError> {
    unpack_addresses(&load_blob(context, position_registry_key(market_id))?)
}

/// Where `user` sits in a packed registry blob, if it is there — a scan of the 20-byte records in
/// place, with no `Vec<Address>` built.
fn registry_slot(buf: &[u8], user: Address) -> Result<Option<usize>, PerpError> {
    if !buf.len().is_multiple_of(20) {
        return Err(perp_err("corrupt position-registry blob"));
    }
    Ok(buf.chunks_exact(20).position(|a| a == user.as_slice()))
}

// The two membership edits work on the PACKED bytes: the blob read is edited in place — one
// record appended, or one cut out with the rest moved up, so the insertion order is the one
// unpack → push / retain → pack gave — and moved back into the overlay. Byte-identical to that
// round trip, without its `Vec<Address>`, its re-pack and its copy on the way out: a close in a
// market of M holders used to copy the M × 20-byte blob four times (P4 review, finding 7).

fn registry_add<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    user: Address,
) -> Result<(), PerpError> {
    let key = position_registry_key(market_id);
    let mut buf = load_blob(context, key)?;
    if registry_slot(&buf, user)?.is_none() {
        buf.extend_from_slice(user.as_slice());
        store_blob_owned(context, key, buf)?;
    }
    Ok(())
}

fn registry_remove<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    user: Address,
) -> Result<(), PerpError> {
    let key = position_registry_key(market_id);
    let mut buf = load_blob(context, key)?;
    // At most one record per user (`registry_add` appends only when absent). The last one leaving
    // stores the empty blob, which deletes the key.
    if let Some(i) = registry_slot(&buf, user)? {
        buf.drain(i * 20..(i + 1) * 20);
        store_blob_owned(context, key, buf)?;
    }
    Ok(())
}

// ── Per-user market index (`umkt`) ─────────────────────────────────────────
// The INVERSE of the per-market position registry above: for a user, which markets are they
// active in? "Active" means **a non-zero position OR at least one open order** — a resting book
// order or an untriggered conditional one (cross P3 review: a cross liquidation's cancel-all walks
// this index, and Binance cancels "all open orders of the trader", conditionals included) — the
// position registry cannot answer this, both because its direction is market → users and because
// it is blind to a market where the user holds only orders.
//
// Stored as an ASCENDING `Vec<u64>` in the typed store (same shape as the per-market price
// indexes). Ascending is what makes the blob CANONICAL: the same logical set reached by different
// operation orders serialises to the same bytes. Membership is exact — leaving a market removes
// the id, and emptying the set deletes the key (the `preg` convention) — so it never grows
// unbounded, and it is additionally capped at [`MAX_USER_MARKETS`].
//
// Maintained by [`sync_user_market_membership`], called from the write choke points of the
// activity predicate: [`save_position`] (position leg), [`save_buy_orders`] /
// [`save_sell_orders`] / [`insert_order_entry`] / [`remove_order_entry`] (order-list legs) and
// [`save_user_algo_orders`] (the conditional-order leg).
// NOTHING reads it yet — it is deliberately inert until the derived-ooIM admission path lands.

/// The markets `user` is active in (ascending). Empty when the user is flat everywhere.
pub fn load_user_markets<H: PerpHost>(
    context: &mut H,
    user: Address,
) -> Result<Vec<u64>, PerpError> {
    Ok((*load_user_markets_ref(context, user)?).clone())
}

/// Zero-clone read of [`load_user_markets`] (`Arc<Vec<u64>>`, refcount bump).
pub fn load_user_markets_ref<H: PerpHost>(
    context: &mut H,
    user: Address,
) -> Result<std::sync::Arc<Vec<u64>>, PerpError> {
    use crate::typed_store::Resident;
    if let Some(arc) = typed_store_mut(context).user_markets_arc(user) {
        return Ok(arc);
    }
    // Deleted (left the last market THIS block) is definitively empty — it must not fall through
    // to the committed store, which still holds the pre-delete set.
    if matches!(
        typed_store_mut(context).user_markets(user),
        Resident::Deleted
    ) {
        return Ok(std::sync::Arc::new(Vec::new()));
    }
    let arc = cold_load::<_, Vec<u64>>(context, user_markets_key(user))?;
    typed_store_mut(context).fill_user_markets(user, arc.clone());
    Ok(arc.unwrap_or_else(|| std::sync::Arc::new(Vec::new())))
}

/// The user's CROSS LEGS (`types::CrossLegs`, cross P4) — zero-clone (`Arc`, refcount bump);
/// empty for an account holding no position CROSSED in force (the key is deleted with its last
/// leg). Pure read, cache-fill only.
pub fn load_cross_legs_ref<H: PerpHost>(
    context: &mut H,
    user: Address,
) -> Result<std::sync::Arc<crate::types::CrossLegs>, PerpError> {
    use crate::typed_store::Resident;
    if let Some(arc) = typed_store_mut(context).cross_legs_arc(user) {
        return Ok(arc);
    }
    // Deleted (the last cross leg went THIS block) is definitively empty — it must not fall
    // through to the committed store, which still holds the pre-delete list.
    if matches!(typed_store_mut(context).cross_legs(user), Resident::Deleted) {
        return Ok(std::sync::Arc::new(crate::types::CrossLegs::default()));
    }
    let arc = cold_load::<_, crate::types::CrossLegs>(context, cross_legs_key(user))?;
    typed_store_mut(context).fill_cross_legs(user, arc.clone());
    Ok(arc.unwrap_or_default())
}

/// `user`'s cross health as memoized EARLIER IN THIS CALL (`margin::view::cross_health_for_adl`),
/// if the memo still holds for the inputs given — the stored `wallet` and the `legs` `Arc` just
/// read — and no market changed since ([`crate::typed_store::CrossHealthMemo`]): the health, and
/// the market whose leg it last priced with that leg's terms. Pure read.
pub fn cross_health_memo_hit<H: PerpHost>(
    context: &mut H,
    user: Address,
    wallet: i128,
    legs: &std::sync::Arc<crate::types::CrossLegs>,
) -> Option<(crate::margin::view::CrossHealth, u64, Option<crate::margin::view::CrossHealthLeg>)> {
    let store = typed_store_mut(context);
    let epoch = store.market_epoch();
    let m = store.cross_health_memo(user)?;
    if m.wallet != wallet || !std::sync::Arc::ptr_eq(&m.legs, legs) || m.market_epoch != epoch {
        return None;
    }
    let health = crate::margin::view::CrossHealth {
        w: wallet,
        e: m.e,
        cross_mm: m.cross_mm,
        has_cross: m.has_cross,
        faulted_legs: m.faulted_legs,
    };
    let leg = m.leg.map(|(upnl, mm, pending_funding)| crate::margin::view::CrossHealthLeg {
        market_id: m.leg_market,
        upnl,
        mm,
        pending_funding,
    });
    Some((health, m.leg_market, leg))
}

/// Records `health` and the terms `leg` of its leg in `leg_market`, priced from `wallet` and
/// `legs` against the markets as they are NOW, as `user`'s cross health for the rest of the call
/// ([`cross_health_memo_hit`]). Call-scoped, no storage key.
pub fn memo_cross_health<H: PerpHost>(
    context: &mut H,
    user: Address,
    wallet: i128,
    legs: std::sync::Arc<crate::types::CrossLegs>,
    health: &crate::margin::view::CrossHealth,
    leg_market: u64,
    leg: Option<crate::margin::view::CrossHealthLeg>,
) {
    let store = typed_store_mut(context);
    let memo = crate::typed_store::CrossHealthMemo {
        wallet,
        legs,
        market_epoch: store.market_epoch(),
        e: health.e,
        cross_mm: health.cross_mm,
        has_cross: health.has_cross,
        faulted_legs: health.faulted_legs,
        leg_market,
        leg: leg.map(|l| (l.upnl, l.mm, l.pending_funding)),
    };
    store.memo_cross_health(user, memo);
}

/// Room for `n` memoized cross health checks in this call ([`memo_cross_health`]) — ADL, about to
/// rank a market's `n` registered holders.
pub fn reserve_cross_health_memo<H: PerpHost>(context: &mut H, n: usize) {
    typed_store_mut(context).reserve_cross_health_memo(n);
}

/// Counts one more ADL ranking in the current call; returns how many there have been, this one
/// included. Call-scoped, no storage key.
pub fn note_adl_ranking<H: PerpHost>(context: &mut H) -> u32 {
    typed_store_mut(context).note_adl_ranking()
}

/// Opens the call's deferred mid-sample scope (v46 B, `docs/perpdex-v46-spec.md` Q33): until
/// [`take_deferred_mid_samples`], `risk::record_mid_price_sample_for_best_quote_change` only notes
/// its market. Call-scoped (cleared by [`begin_perp_call`]), no storage key. Opened only by
/// `modifyOrders(+Signed)` and `modifyOrder(+Signed)`.
pub fn begin_deferred_mid_samples<H: PerpHost>(context: &mut H) {
    typed_store_mut(context).begin_deferred_mid_samples();
}

/// While the deferred mid-sample scope is open, notes `market_id` and returns `true`; otherwise
/// `false` (record the sample now).
pub fn defer_mid_sample<H: PerpHost>(context: &mut H, market_id: u64) -> bool {
    typed_store_mut(context).defer_mid_sample(market_id)
}

/// Closes the deferred mid-sample scope; the noted markets, ascending.
pub fn take_deferred_mid_samples<H: PerpHost>(context: &mut H) -> Vec<u64> {
    typed_store_mut(context).take_deferred_mid_samples()
}

/// Tells the call shell that this call is refused with `writes` writes behind it, on purpose: see
/// `call::record_backstop_rollback`. Call-scoped (cleared by [`begin_perp_call`]), no storage key.
pub fn declare_rollback<H: PerpHost>(context: &mut H, writes: u64) {
    typed_store_mut(context).declare_rollback(writes);
}

/// The writes [`declare_rollback`] named in this call; 0 for almost every call.
pub fn declared_rollback<H: PerpHost>(context: &mut H) -> u64 {
    typed_store_mut(context).declared_rollback()
}

/// Whether this call already found `user` without a stale cross market at block time `now` (v46
/// C, spec Q47 / C4 — the negative-verdict memo of `margin::view::stale_cross_market`).
/// Call-scoped (cleared by [`begin_perp_call`]), no storage key.
pub fn stale_cross_none_memo<H: PerpHost>(context: &mut H, user: Address, now: u64) -> bool {
    typed_store_mut(context).stale_cross_none_memo(user, now)
}

/// Records the negative verdict [`stale_cross_none_memo`] reads, for the rest of the call.
pub fn memo_stale_cross_none<H: PerpHost>(context: &mut H, user: Address, now: u64) {
    typed_store_mut(context).memo_stale_cross_none(user, now);
}

/// Replaces the leg a still-valid memo of `user` carries ([`memo_cross_health`]) with the terms
/// of its leg in `leg_market`, priced against the same inputs.
pub fn memo_cross_health_leg<H: PerpHost>(
    context: &mut H,
    user: Address,
    leg_market: u64,
    leg: Option<crate::margin::view::CrossHealthLeg>,
) {
    if let Some(m) = typed_store_mut(context).cross_health_memo_mut(user) {
        m.leg_market = leg_market;
        m.leg = leg.map(|l| (l.upnl, l.mm, l.pending_funding));
    }
}

/// Sets (`Some`) or removes (`None`) `user`'s cross leg of `market_id` — the ONE writer of the
/// list, called by [`save_position`] and [`save_position_reservation_only_after_funding`] when the
/// leg their write implies moved. In place on a resident list; the list's last leg leaving deletes
/// the key.
fn set_cross_leg<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
    leg: Option<crate::types::CrossLegState>,
) -> Result<(), PerpError> {
    // Resident: one leg set in place, recorded as that leg alone (`cross_legs_set`).
    if let Some(emptied) = typed_store_mut(context).cross_legs_set(user, market_id, leg) {
        crate::fault::after_write()?;
        if emptied {
            typed_store_mut(context).remove_cross_legs(user);
            crate::fault::after_write()?;
        }
        return Ok(());
    }
    let mut legs = (*load_cross_legs_ref(context, user)?).clone();
    legs.set(market_id, leg);
    if legs.is_empty() {
        typed_store_mut(context).remove_cross_legs(user);
    } else {
        typed_store_mut(context).set_cross_legs(user, legs);
    }
    crate::fault::after_write()
}

/// Test-only: sets `user`'s cross leg of `market_id` through the list's one writer WITHOUT a
/// position write — the drift `margin::view::cross_health`'s `debug_assertions` walk exists to
/// catch, planted on purpose.
#[cfg(test)]
pub(crate) fn plant_cross_leg_for_test<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
    leg: Option<crate::types::CrossLegState>,
) -> Result<(), PerpError> {
    set_cross_leg(context, user, market_id, leg)
}

/// Pre-write admission gate for the [`MAX_USER_MARKETS`] cap.
///
/// Called from the VALIDATION phase of order placement — book (`who` = `"placeOrder"`) and
/// conditional (`"placeAlgoOrder"`) — the only ways a user can enter a market they are not already
/// in (a position can only appear through a fill of an order they placed; a maker fill, a
/// liquidation, an ADL or a funding settlement always acts on a market the user is already active
/// in). Pure read: it writes nothing, so it is a genuine reject in the validate-then-apply sense
/// and may precede every write on the path.
pub fn ensure_user_market_admission<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
    who: &str,
) -> Result<(), PerpError> {
    let markets = load_user_markets_ref(context, user)?;
    if markets.len() >= MAX_USER_MARKETS && markets.binary_search(&market_id).is_err() {
        return Err(perp_err(format!(
            "{who}: user market limit reached ({MAX_USER_MARKETS} markets)"
        )));
    }
    Ok(())
}

/// Resting BOOK orders `user` holds in `market_id`: the per-(user, market) buy list plus the sell
/// list. Each resting order has exactly one entry in its owner's list for its side (an entry
/// leaves the list when its order fills or is cancelled), so this is the exact count. Two `_ref`
/// probes, no decode on a warm list.
pub fn book_order_count<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
) -> Result<usize, PerpError> {
    Ok(load_buy_orders_ref(context, user, market_id)?.len()
        + load_sell_orders_ref(context, user, market_id)?.len())
}

/// Whether `user` holds any open order in `market_id`: a resting BOOK order (either side) or an
/// untriggered conditional (algo) order. Pure reads — the probe a cancel-all runs first, so an
/// account with nothing to cancel is answered without a single write (a cross episode's cancel
/// step and `cancelAllOrders`, v44 V5a).
pub fn has_open_orders<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
) -> Result<bool, PerpError> {
    Ok(book_order_count(context, user, market_id)? != 0
        || !load_user_algo_orders(context, user, market_id)?.is_empty())
}

/// Conditional orders `user`'s resting entries in `market_id` may still become: the TP/SL legs they
/// carry ([`crate::types::OrderEntry::attached_legs`], v47). Creating a leg can never be refused, so
/// each one is counted by the caps from the moment its entry is accepted
/// (`crate::trading::attached`):
///
/// ```text
/// live conditionals + reserved          <=  MAX_ALGO_ORDERS_PER_MARKET   (32)
/// book + live conditionals + reserved   <=  MAX_OPEN_ORDERS_PER_MARKET   (200)
/// ```
///
/// Two `_ref` probes, like [`book_order_count`].
pub fn reserved_tpsl_legs<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
) -> Result<usize, PerpError> {
    let legs_of = |list: &std::collections::VecDeque<OrderEntry>| -> usize {
        list.iter().map(|e| e.attached_legs.count_ones() as usize).sum()
    };
    Ok(legs_of(&*load_buy_orders_ref(context, user, market_id)?)
        + legs_of(&*load_sell_orders_ref(context, user, market_id)?))
}

/// Pre-write admission gate for [`crate::trading::algo::MAX_OPEN_ORDERS_PER_MARKET`] on the
/// ordinary
/// placement path: refuses when the user's open orders in this market — book buys + book sells +
/// untriggered conditionals, those its entries' TP/SL still reserve included
/// ([`reserved_tpsl_legs`]) — are already at the cap. Pure read, so a refusal is a genuine
/// (write-clean) reject. An order that carries TP/SL itself has its own gate,
/// [`ensure_tpsl_capacity`].
///
/// The caller decides WHETHER it applies (only to an order that can rest); this only counts.
///
/// The conditional list is read only when it could matter: with the reserved ones it never holds
/// more than [`crate::trading::algo::MAX_ALGO_ORDERS_PER_MARKET`] ids, so while the book count alone
/// is more than that
/// below the cap the answer is already "admit" and the extra (usually cold, usually empty) read is
/// skipped. Exact, not a heuristic — it is the same comparison with the algo term at its maximum.
pub fn ensure_open_order_capacity<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
) -> Result<(), PerpError> {
    use crate::trading::algo::{MAX_ALGO_ORDERS_PER_MARKET, MAX_OPEN_ORDERS_PER_MARKET};
    let book = book_order_count(context, user, market_id)?;
    if book + MAX_ALGO_ORDERS_PER_MARKET < MAX_OPEN_ORDERS_PER_MARKET {
        return Ok(());
    }
    let algo = load_user_algo_orders(context, user, market_id)?.len()
        + reserved_tpsl_legs(context, user, market_id)?;
    debug_assert!(
        algo <= MAX_ALGO_ORDERS_PER_MARKET,
        "conditional list of {user} in market {market_id} exceeds its own cap: {algo}"
    );
    if book + algo >= MAX_OPEN_ORDERS_PER_MARKET {
        return Err(perp_err("placeOrder: max open orders reached"));
    }
    Ok(())
}

/// [`ensure_open_order_capacity`] for an order that carries `legs` TP/SL triggers (v47), of EVERY
/// order kind: room for the legs, and for the order itself if it `can_rest`. First the conditional
/// cap, then the combined one. Pure read, pre-write.
///
/// `resting`: the order is in the book already, with this many triggers — `modifyOrder` changing
/// or ending it there — and the slots it holds are free for itself. `None` for one that is not.
pub fn ensure_tpsl_capacity<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
    legs: usize,
    can_rest: bool,
    resting: Option<usize>,
) -> Result<(), PerpError> {
    use crate::trading::algo::{MAX_ALGO_ORDERS_PER_MARKET, MAX_OPEN_ORDERS_PER_MARKET};
    let algo = load_user_algo_orders(context, user, market_id)?.len()
        + reserved_tpsl_legs(context, user, market_id)?
        - resting.unwrap_or(0)
        + legs;
    if algo > MAX_ALGO_ORDERS_PER_MARKET {
        return Err(perp_err(
            "placeOrderWithTpsl: too many open conditional orders in this market",
        ));
    }
    let book = book_order_count(context, user, market_id)? - usize::from(resting.is_some())
        + usize::from(can_rest);
    if book + algo > MAX_OPEN_ORDERS_PER_MARKET {
        return Err(perp_err("placeOrder: max open orders reached"));
    }
    Ok(())
}

/// Adds `market_id` to `user`'s set (idempotent; keeps it ascending).
///
/// The cap here is an INVARIANT backstop, not the enforcement point: every path that can reach it
/// passed [`ensure_user_market_admission`] before writing anything, so a full set at this point
/// means the gate was bypassed. It is reported rather than silently dropped — a dropped id would
/// desynchronise the index from the state it mirrors, which is exactly the bug the cap exists to
/// make impossible.
fn user_markets_add<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
) -> Result<(), PerpError> {
    let mut markets = load_user_markets(context, user)?;
    let Err(i) = markets.binary_search(&market_id) else {
        return Ok(()); // already a member — no write, so no spurious delta key
    };
    if markets.len() >= MAX_USER_MARKETS {
        return Err(perp_invariant_err(format!(
            "user market index: {user} exceeded {MAX_USER_MARKETS} markets entering market \
             {market_id} (admission gate bypassed?)"
        )));
    }
    markets.insert(i, market_id);
    typed_store_mut(context).set_user_markets(user, markets);
    crate::fault::after_write()
}

/// Removes `market_id` from `user`'s set; deletes the key when the set empties.
fn user_markets_remove<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
) -> Result<(), PerpError> {
    let mut markets = load_user_markets(context, user)?;
    let Ok(i) = markets.binary_search(&market_id) else {
        return Ok(()); // not a member — no write
    };
    markets.remove(i);
    if markets.is_empty() {
        typed_store_mut(context).remove_user_markets(user);
    } else {
        typed_store_mut(context).set_user_markets(user, markets);
    }
    crate::fault::after_write()
}

/// Ground truth of the membership predicate, read back from storage: does `user` hold a non-zero
/// position, any resting order or any untriggered conditional order in `market_id`?
fn user_market_is_active<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
) -> Result<bool, PerpError> {
    if load_position_ref(context, user, market_id)?.amount != 0 {
        return Ok(true);
    }
    if !load_buy_orders_ref(context, user, market_id)?.is_empty() {
        return Ok(true);
    }
    if !load_sell_orders_ref(context, user, market_id)?.is_empty() {
        return Ok(true);
    }
    Ok(!load_user_algo_orders(context, user, market_id)?.is_empty())
}

/// Per-write index maintenance, called AFTER one leg of the activity predicate (the position, the
/// buy list, the sell list or the conditional list) has been written, with that leg's own
/// before/after emptiness.
///
/// Only a leg TRANSITION can change membership, so the common case (`was == now`) costs a single
/// bool compare and touches no storage:
/// * leg became non-empty → the user is active here → insert (idempotent: a user who was already
///   in the market through another leg writes nothing).
/// * leg became empty → the user MIGHT have left; consult the other three legs and remove only if
///   all four are now inactive.
///
/// Evaluating this after the leg's own write is what makes it order-independent: whichever leg
/// moves last sees the other three in their final state, so any interleaving of the four writes
/// converges on the same set.
fn sync_user_market_membership<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
    leg_was_active: bool,
    leg_now_active: bool,
) -> Result<(), PerpError> {
    if leg_was_active == leg_now_active {
        return Ok(());
    }
    if leg_now_active {
        user_markets_add(context, user, market_id)
    } else if user_market_is_active(context, user, market_id)? {
        Ok(())
    } else {
        user_markets_remove(context, user, market_id)
    }
}

// ── Order entry lists (per-user per-market) ───────────────────────────────────

pub fn load_buy_orders<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
) -> Result<std::collections::VecDeque<OrderEntry>, PerpError> {
    use crate::typed_store::Resident;
    match typed_store_mut(context).buy_orders(user, market_id) {
        Resident::Hit(v) => return Ok(v.clone()),
        Resident::Deleted => return Ok(std::collections::VecDeque::new()),
        Resident::Miss => {}
    }
    let arc = cold_load::<_, std::collections::VecDeque<OrderEntry>>(context, user_buy_orders_key(user, market_id))?;
    typed_store_mut(context).fill_buy_orders(user, market_id, arc.clone());
    Ok(arc.map(|v| (*v).clone()).unwrap_or_default())
}

/// Zero-copy user buy-order-entry list (点1): `Arc<std::collections::VecDeque<OrderEntry>>`, no per-read clone. PURE reads
/// only (opposite-side snapshot in reservation calc / `.last()` / iteration). List edits use
/// [`insert_order_entry`] / [`remove_order_entry`].
pub fn load_buy_orders_ref<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
) -> Result<std::sync::Arc<std::collections::VecDeque<OrderEntry>>, PerpError> {
    use crate::typed_store::Resident;
    if let Some(arc) = typed_store_mut(context).buy_orders_arc(user, market_id) {
        return Ok(arc);
    }
    if matches!(
        typed_store_mut(context).buy_orders(user, market_id),
        Resident::Deleted
    ) {
        return Ok(std::sync::Arc::new(std::collections::VecDeque::new()));
    }
    let arc = cold_load::<_, std::collections::VecDeque<OrderEntry>>(context, user_buy_orders_key(user, market_id))?;
    typed_store_mut(context).fill_buy_orders(user, market_id, arc.clone());
    Ok(arc.unwrap_or_else(|| std::sync::Arc::new(std::collections::VecDeque::new())))
}

pub fn save_buy_orders<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
    entries: &std::collections::VecDeque<OrderEntry>,
) -> Result<(), PerpError> {
    let was_active = !load_buy_orders_ref(context, user, market_id)?.is_empty();
    // An EMPTY list is a stored value (msgpack `0x90`, key present) — never a delete.
    typed_store_mut(context).set_buy_orders(user, market_id, entries.iter().copied().collect());
    crate::fault::after_write()?;
    sync_user_market_membership(context, user, market_id, was_active, !entries.is_empty())?;
    Ok(())
}

pub fn load_sell_orders<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
) -> Result<std::collections::VecDeque<OrderEntry>, PerpError> {
    use crate::typed_store::Resident;
    match typed_store_mut(context).sell_orders(user, market_id) {
        Resident::Hit(v) => return Ok(v.clone()),
        Resident::Deleted => return Ok(std::collections::VecDeque::new()),
        Resident::Miss => {}
    }
    let arc = cold_load::<_, std::collections::VecDeque<OrderEntry>>(context, user_sell_orders_key(user, market_id))?;
    typed_store_mut(context).fill_sell_orders(user, market_id, arc.clone());
    Ok(arc.map(|v| (*v).clone()).unwrap_or_default())
}

/// Zero-copy user sell-order-entry list (点1): `Arc<std::collections::VecDeque<OrderEntry>>`, no per-read clone. PURE reads
/// only. List edits use [`insert_order_entry`] / [`remove_order_entry`].
pub fn load_sell_orders_ref<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
) -> Result<std::sync::Arc<std::collections::VecDeque<OrderEntry>>, PerpError> {
    use crate::typed_store::Resident;
    if let Some(arc) = typed_store_mut(context).sell_orders_arc(user, market_id) {
        return Ok(arc);
    }
    if matches!(
        typed_store_mut(context).sell_orders(user, market_id),
        Resident::Deleted
    ) {
        return Ok(std::sync::Arc::new(std::collections::VecDeque::new()));
    }
    let arc = cold_load::<_, std::collections::VecDeque<OrderEntry>>(context, user_sell_orders_key(user, market_id))?;
    typed_store_mut(context).fill_sell_orders(user, market_id, arc.clone());
    Ok(arc.unwrap_or_else(|| std::sync::Arc::new(std::collections::VecDeque::new())))
}

pub fn save_sell_orders<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
    entries: &std::collections::VecDeque<OrderEntry>,
) -> Result<(), PerpError> {
    let was_active = !load_sell_orders_ref(context, user, market_id)?.is_empty();
    typed_store_mut(context).set_sell_orders(user, market_id, entries.iter().copied().collect());
    crate::fault::after_write()?;
    sync_user_market_membership(context, user, market_id, was_active, !entries.is_empty())?;
    Ok(())
}

// ── Order-list edits (op-specific) ────────────────────────────────────────────
// The two edits a per-user order list ever takes — rest (insert at) and cancel (remove at). Each
// runs IN PLACE on a live-resident list through the typed store's op (CoW lift on the first write,
// no load/store clone round-trip; #21 靶子2), else loads the list (cache/cold), edits it and stores
// it back with `set_*_orders`. Both paths keep the side effects the former closure-based
// `mutate_buy_orders`/`mutate_sell_orders` had, exactly: the key is written (+1) even when a
// cancel's locate fails, and the per-user market index follows the list's emptiness before/after.
// Byte-identical to load → modify → `save_*_orders`: the block-end serialization is the same
// msgpack.

/// The order-list namespace's slow path: load (cache/cold) → `edit` → `set_*_orders`. Returns the
/// edit's result and the list's emptiness before/after.
fn edit_order_list_slow<H: PerpHost, R>(
    context: &mut H,
    side: Side,
    user: Address,
    market_id: u64,
    edit: impl FnOnce(&mut std::collections::VecDeque<OrderEntry>) -> R,
) -> Result<(R, bool, bool), PerpError> {
    let mut entries = match side {
        Side::Buy => load_buy_orders(context, user, market_id)?,
        Side::Sell => load_sell_orders(context, user, market_id)?,
    };
    let was = !entries.is_empty();
    let r = edit(&mut entries);
    let now = !entries.is_empty();
    match side {
        Side::Buy => typed_store_mut(context).set_buy_orders(user, market_id, entries),
        Side::Sell => typed_store_mut(context).set_sell_orders(user, market_id, entries),
    }
    crate::fault::after_write()?;
    Ok((r, was, now))
}

/// Inserts `entry` into `user`'s `side` order list in `market_id` at `locate(&list)` (rest).
pub fn insert_order_entry<H: PerpHost>(
    context: &mut H,
    side: Side,
    user: Address,
    market_id: u64,
    locate: &impl Fn(&std::collections::VecDeque<OrderEntry>) -> usize,
    entry: OrderEntry,
) -> Result<(), PerpError> {
    // Emptiness before/after drives the per-user market index (free here: the list is in hand).
    let (was_active, now_active) =
        match typed_store_mut(context).orders_insert(side, user, market_id, locate, entry) {
            Some(was) => {
                crate::fault::after_write()?;
                (was, true)
            }
            None => {
                let ((), was, now) =
                    edit_order_list_slow(context, side, user, market_id, |list| {
                        list.insert(locate(list), entry);
                    })?;
                (was, now)
            }
        };
    sync_user_market_membership(context, user, market_id, was_active, now_active)
}

/// Removes the entry at `locate(&list)` from `user`'s `side` order list in `market_id` (cancel)
/// and returns it, or `locate`'s error. A failed locate still writes the (unchanged) list — the
/// key is marked on the fast path, re-stored on the slow one — as the closure form always did.
/// A market-index error outranks `locate`'s.
pub fn remove_order_entry<H: PerpHost>(
    context: &mut H,
    side: Side,
    user: Address,
    market_id: u64,
    locate: &impl Fn(&std::collections::VecDeque<OrderEntry>) -> Result<usize, PerpError>,
) -> Result<OrderEntry, PerpError> {
    let (removed, was_active, now_active) =
        match typed_store_mut(context).orders_remove(side, user, market_id, locate) {
            Some((was, removed, now)) => {
                crate::fault::after_write()?;
                (removed, was, now)
            }
            None => edit_order_list_slow(context, side, user, market_id, |list| {
                locate(list).map(|at| {
                    list.remove(at).expect("a located order-list index is in bounds")
                })
            })?,
        };
    sync_user_market_membership(context, user, market_id, was_active, now_active)?;
    removed
}

// ── Full Order struct ─────────────────────────────────────────────────────────

pub fn load_order<H: PerpHost>(
    context: &mut H,
    order_id: &[u8; 32],
) -> Result<Option<Order>, PerpError> {
    use crate::typed_store::Resident;
    match typed_store_mut(context).order(order_id) {
        Resident::Hit(o) => return Ok(Some(o.clone())),
        // Deleted-this-block (delete-on-terminal) reads as not-found — never the stale committed row.
        Resident::Deleted => return Ok(None),
        Resident::Miss => {}
    }
    let arc = cold_load::<_, Order>(context, order_key(order_id))?;
    typed_store_mut(context).fill_order(order_id, arc.clone());
    Ok(arc.map(|o| (*o).clone()))
}

/// Zero-copy order read (点1): `Arc<Order>`, no per-read clone. PURE reads only (dup check / FOK
/// feasibility / field reads). Mutating an order keeps [`load_order`] + [`save_order`].
pub fn load_order_ref<H: PerpHost>(
    context: &mut H,
    order_id: &[u8; 32],
) -> Result<Option<std::sync::Arc<Order>>, PerpError> {
    use crate::typed_store::Resident;
    if let Some(arc) = typed_store_mut(context).order_arc(order_id) {
        return Ok(Some(arc));
    }
    if matches!(typed_store_mut(context).order(order_id), Resident::Deleted) {
        return Ok(None);
    }
    let arc = cold_load::<_, Order>(context, order_key(order_id))?;
    typed_store_mut(context).fill_order(order_id, arc.clone());
    Ok(arc)
}

pub fn save_order<H: PerpHost>(
    context: &mut H,
    order_id: &[u8; 32],
    order: &Order,
) -> Result<(), PerpError> {
    typed_store_mut(context).set_order(order_id, order.clone());
    crate::fault::after_write()
}

/// Deletes an order record (delete-on-terminal): a resident tombstone in the typed store —
/// `load_order` → `None` for the rest of the block, and the block delta emits empty bytes (the
/// store DELETE convention), byte-identical to the old empty-blob write. A save-then-delete in the
/// same block reads back absent. Callers use this the instant an order reaches a terminal status
/// so the order map only ever holds live (Open/PartiallyFilled) orders.
pub fn delete_order<H: PerpHost>(
    context: &mut H,
    order_id: &[u8; 32],
) -> Result<(), PerpError> {
    typed_store_mut(context).remove_order(order_id);
    crate::fault::after_write()
}

// ── Global trade counter ──────────────────────────────────────────────────────

/// Atomically increment and return the *current* trade ID for a market, then store the
/// incremented value.  Returns 0 for the first trade in that market, 1 for the second, etc.
/// Trade IDs are per-market so that indexers can use them directly as `fromId` cursors.
pub fn next_trade_id<H: PerpHost>(
    context: &mut H,
    market_id: u64,
) -> Result<u64, PerpError> {
    // Byte tier (off the Struct tier); always writes the incremented counter.
    let buf = load_blob(context, trade_count_key(market_id))?;
    let current: u64 = if buf.is_empty() { 0 } else { decode(&buf)? };
    let nbuf = encode(&(current + 1))?;
    store_blob(context, trade_count_key(market_id), &nbuf)?;
    Ok(current)
}

// ── User nonce (folded into UserAccount) ────────────────────────────────────────

pub fn load_user_nonce<H: PerpHost>(
    context: &mut H,
    user: Address,
) -> Result<u64, PerpError> {
    Ok(load_account_ref(context, user)?.nonce)
}

/// Sets `user`'s nonce — [`mutate_account`]'s two paths, with the resident one through the typed
/// store's `account_set_nonce`, which records only the nonce for the undo log (the per-placement
/// bump would otherwise deep-copy the account, `usdc_balance` String included, every call).
pub fn save_user_nonce<H: PerpHost>(
    context: &mut H,
    user: Address,
    nonce: u64,
) -> Result<(), PerpError> {
    if typed_store_mut(context).account_set_nonce(user, nonce) {
        return crate::fault::after_write();
    }
    let mut a = load_account(context, user)?;
    a.nonce = nonce;
    typed_store_mut(context).set_account(user, a);
    crate::fault::after_write()
}

// ── Market ────────────────────────────────────────────────────────────────────

pub fn load_market<H: PerpHost>(
    context: &mut H,
    market_id: u64,
) -> Result<Option<Market>, PerpError> {
    use crate::typed_store::Resident;
    match typed_store_mut(context).market(market_id) {
        Resident::Hit(m) => return Ok(Some(m.clone())),
        Resident::Deleted => return Ok(None),
        Resident::Miss => {}
    }
    Ok(cold_fill_market(context, market_id)?.map(|m| (*m).clone()))
}

/// Zero-copy market read (点1): `Arc<Market>`, no per-read clone. PURE reads only (params / mark /
/// funding). RMW (funding/config writes) keep [`load_market`] + [`save_market`].
pub fn load_market_ref<H: PerpHost>(
    context: &mut H,
    market_id: u64,
) -> Result<Option<std::sync::Arc<Market>>, PerpError> {
    use crate::typed_store::Resident;
    // Hot path: resident Arc, refcount bump only.
    if let Some(arc) = typed_store_mut(context).market_arc(market_id) {
        return Ok(Some(arc));
    }
    // Deleted (definitively absent) must NOT fall through to the stale committed store.
    if matches!(
        typed_store_mut(context).market(market_id),
        Resident::Deleted
    ) {
        return Ok(None);
    }
    cold_fill_market(context, market_id)
}

pub fn save_market<H: PerpHost>(
    context: &mut H,
    market: &Market,
) -> Result<(), PerpError> {
    typed_store_mut(context).set_market(market.market_id, market.clone());
    crate::fault::after_write()
}

/// In-place RMW of the Market blob (mirror of [`mutate_account`]): fast-path mutates the value
/// resident in the typed store (CoW lift on first write, in-place thereafter); slow-path loads
/// once → mutate → store. Used by [`save_mark_price`] to set the mark field without a full
/// load+save owned clone pair. Errors on a market that was never saved (rather than fabricate a
/// phantom zero Market) — every caller (`updateIndexPrice`, tests) writes the full Market first,
/// so this never fires in practice.
fn mutate_market<H: PerpHost, R>(
    context: &mut H,
    market_id: u64,
    f: impl FnOnce(&mut Market) -> R,
) -> Result<R, PerpError> {
    // Fast path: resident in the typed store → in-place &mut.
    if let Some(m) = typed_store_mut(context).market_mut(market_id) {
        let r = f(m);
        crate::fault::after_write()?;
        return Ok(r);
    }
    // Cold/deleted: materialize once (fills the store), mutate, store the result.
    let mut m = load_market(context, market_id)?
        .ok_or_else(|| perp_err("mutate_market: unknown market"))?;
    let r = f(&mut m);
    typed_store_mut(context).set_market(market_id, m);
    crate::fault::after_write()?;
    Ok(r)
}

// ── Per-market hot scalars (grouped: MarketHot) ─────────────────────────────────
// best bid/ask + last traded + open interest (the PER-TRADE scalars) live in ONE blob → co-access
// = one probe/decode/Arc, one cache line, one coalesced write. (Mark price is NOT here — it is
// write-rare + co-read with config, so it lives in the Market blob; see [`load_mark_price`].)

pub fn load_market_hot<H: PerpHost>(
    context: &mut H,
    market_id: u64,
) -> Result<MarketHot, PerpError> {
    use crate::typed_store::Resident;
    match typed_store_mut(context).market_hot(market_id) {
        Resident::Hit(h) => return Ok(h.clone()),
        Resident::Deleted => return Ok(MarketHot::default()),
        Resident::Miss => {}
    }
    let arc = cold_load::<_, MarketHot>(context, market_hot_key(market_id))?;
    typed_store_mut(context).fill_market_hot(market_id, arc.clone());
    Ok(arc.map(|h| (*h).clone()).unwrap_or_default())
}

/// In-place RMW of a market's hot scalars (mirror of [`mutate_account`]): fast-path mutates the
/// value resident in the typed store (CoW lift on first write, one write coalesced across scalar
/// setters); slow-path loads once → mutate → store. Byte-identical final blob to a load→modify→save.
fn mutate_market_hot<H: PerpHost, R>(
    context: &mut H,
    market_id: u64,
    f: impl FnOnce(&mut MarketHot) -> R,
) -> Result<R, PerpError> {
    if let Some(h) = typed_store_mut(context).market_hot_mut(market_id) {
        let r = f(h);
        crate::fault::after_write()?;
        return Ok(r);
    }
    let mut h = load_market_hot(context, market_id)?;
    let r = f(&mut h);
    typed_store_mut(context).set_market_hot(market_id, h);
    crate::fault::after_write()?;
    Ok(r)
}

// ── Mark price (a field of the Market blob) ─────────────────────────────────────
// Callers already holding `&Market` (validate band check, the match walk) should read
// `market.mark_price` directly — zero extra probe. These helpers are for callers WITHOUT the
// Market in hand (and for tests); they read via the Arc (no clone) / RMW the Market field.

pub fn load_mark_price<H: PerpHost>(
    context: &mut H,
    market_id: u64,
) -> Result<u64, PerpError> {
    Ok(load_market_ref(context, market_id)?
        .map(|m| m.mark_price)
        .unwrap_or(0))
}

/// The mark and the window it was computed at, in ONE `Market` write (v46 C, spec Q38): the
/// production writer of both [`Market::mark_price`] and its mirror [`Market::mark_ts`] — the
/// normal oracle push, with its floored window. A halted push writes neither.
pub fn save_mark<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    price: u64,
    window: u64,
) -> Result<(), PerpError> {
    mutate_market(context, market_id, |m| {
        m.mark_price = price;
        m.mark_ts = window;
    })
}

/// The fixture / bench shorthand: [`save_mark`] stamped with the BLOCK time — a mark "fresh as of
/// this block" for the stale-price guard (v46 C). No production path calls it; the oracle push
/// calls [`save_mark`] with its own window. A fixture that re-stamps a mark after a push therefore
/// also makes that mark fresh (`Market::mark_ts` ≥ the push's `IndexPriceState::mark_ts`).
pub fn save_mark_price<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    price: u64,
) -> Result<(), PerpError> {
    let now = context.timestamp();
    save_mark(context, market_id, price, now)
}

/// Set [`crate::types::Market::deferred_work`] — the "a sweep stopped on its budget" hint.
///
/// A named setter rather than exposing `mutate_market`, matching `save_mark_price`: the field is a
/// one-byte flag, and its writers (`risk::run_liquidations`, `liquidate()`, a cross episode for
/// another market) are responsible for calling this ONLY when the value actually changes. Writing
/// `0` over `0` would turn a no-op `drainDeferredWork` poll — the common case for a keeper — into a
/// storage write per call.
pub fn save_deferred_work<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    deferred: bool,
) -> Result<(), PerpError> {
    let v = u8::from(deferred);
    mutate_market(context, market_id, |m| m.deferred_work = v)
}

// ── Open interest (freeze-round spec D3) ──────────────────────────────────────

/// The market's open interest (`getOpenInterest`): `Σ max(amount, 0)` over its positions, in base
/// units — see [`MarketHot::open_interest`]. 0 for a market with no `mhot` blob (an unknown one
/// included).
pub fn load_open_interest<H: PerpHost>(
    context: &mut H,
    market_id: u64,
) -> Result<u128, PerpError> {
    Ok(load_market_hot(context, market_id)?.open_interest())
}

/// Moves the market's open interest by the change of ONE position's long side,
/// `max(new, 0) − max(old, 0)` — called by [`save_position`] alone (spec Q23), and only when that
/// change is non-zero, so a write that moves only a short, or no `amount` at all, never touches
/// `mhot`. Total but for the storage layer ([`MarketHot::apply_open_interest_delta`] saturates).
fn apply_open_interest_delta<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    old_amount: i64,
    new_amount: i64,
) -> Result<(), PerpError> {
    let delta = i128::from(new_amount.max(0)) - i128::from(old_amount.max(0));
    if delta == 0 {
        return Ok(());
    }
    mutate_market_hot(context, market_id, |h| h.apply_open_interest_delta(delta))
}

// ── Order book: price level lists ─────────────────────────────────────────────
// The active price levels per side are a SORTED `Vec<u64>` (ascending). Present-check /
// insert-position use `binary_search` = O(log n) (NOT a linear `contains`); insert/remove are
// O(n) memmove of contiguous u64 — trivially cheap at real book depth. This reverts catalog #22's
// `BTreeSet<u64>`, which was O(log n) insert/remove but paid node allocation, pointer-chasing
// iteration, and — worst — O(n log n)+n-alloc cross-block cold rebuild and slower per-block
// serialization. A 3-way A/B (2026-07-20) showed sorted-Vec+binary_search beats BTreeSet at every
// depth. The Vec is kept ascending so its msgpack bytes are byte-identical to the BTreeSet's (both
// serialize as an ascending array) → commitment UNCHANGED, no CHAIN change. Side order for BBO:
//   * asks — best = min = `.first()`; walk lowest-first = `.iter()`.
//   * bids — best = max = `.last()`;  walk highest-first = `.iter().rev()`.

// The insert / remove themselves live in perp-core (`typed_store::{sorted_insert, sorted_remove}`,
// driven by `TypedPerpStore::{prices_insert, prices_remove}`).

/// Fills the typed store's bid-price index from the cold store if not resident this block.
fn ensure_bid_prices_resident<H: PerpHost>(
    context: &mut H,
    market_id: u64,
) -> Result<(), PerpError> {
    use crate::typed_store::Resident;
    if matches!(typed_store_mut(context).bid_prices(market_id), Resident::Miss) {
        let arc = cold_load::<_, Vec<u64>>(context, bid_prices_key(market_id))?;
        typed_store_mut(context).fill_bid_prices(market_id, arc);
    }
    Ok(())
}

fn ensure_ask_prices_resident<H: PerpHost>(
    context: &mut H,
    market_id: u64,
) -> Result<(), PerpError> {
    use crate::typed_store::Resident;
    if matches!(typed_store_mut(context).ask_prices(market_id), Resident::Miss) {
        let arc = cold_load::<_, Vec<u64>>(context, ask_prices_key(market_id))?;
        typed_store_mut(context).fill_ask_prices(market_id, arc);
    }
    Ok(())
}

// ── Conditional (algo) order trigger index ────────────────────────────────────────────────────
//
// Deliberately NOT routed through the typed store, unlike the book's `bid_prices`: every edit reads
// and writes its blobs whole. An ordinary taker pays for that too, not only a tick or a placement
// (v47: filling an entry with TP/SL arms its legs, ending a position removes the orders bound to
// it), and both the price lists and the levels grow with the orders of every user. So both are raw
// bytes, and what arms or retires many orders in one call goes through `algo_index_insert_many` /
// `algo_index_remove_many`, which write each blob once.
//
// Sort orders are load-bearing — see `perp_core::keys`. Both lists are walked from the FRONT and
// the walk stops at the first price that does not fire, so the scan is proportional to how far the
// mark moved, not to how many algo orders exist.
//
// A price list is stored RAW, `price0(8 BE) ++ price1(8 BE) ++ …`, as the trailing stops' pending
// activation prices are; only the two loads and `save_algo_prices` below know that. A list without
// prices is the empty blob, which deletes the key.

/// The prices of a list's blob, refused when they are not whole 8-byte records.
fn unpack_algo_prices(buf: &[u8]) -> Result<Vec<u64>, PerpError> {
    if !buf.len().is_multiple_of(8) {
        return Err(perp_err("corrupt trigger-price list blob"));
    }
    Ok(buf.chunks_exact(8).map(|p| u64::from_be_bytes(p.try_into().unwrap())).collect())
}

/// Trigger prices (ASC) of algo orders firing on `mark >= trigger`.
pub fn load_algo_up_prices<H: PerpHost>(
    context: &mut H,
    market_id: u64,
) -> Result<Vec<u64>, PerpError> {
    unpack_algo_prices(&load_blob(context, algo_up_prices_key(market_id))?)
}

/// Trigger prices (DESC) of algo orders firing on `mark <= trigger`.
pub fn load_algo_down_prices<H: PerpHost>(
    context: &mut H,
    market_id: u64,
) -> Result<Vec<u64>, PerpError> {
    unpack_algo_prices(&load_blob(context, algo_down_prices_key(market_id))?)
}

fn load_algo_prices<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    trigger_up: bool,
) -> Result<Vec<u64>, PerpError> {
    if trigger_up {
        load_algo_up_prices(context, market_id)
    } else {
        load_algo_down_prices(context, market_id)
    }
}

fn save_algo_prices<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    trigger_up: bool,
    prices: &[u64],
) -> Result<(), PerpError> {
    let key = if trigger_up {
        algo_up_prices_key(market_id)
    } else {
        algo_down_prices_key(market_id)
    };
    let mut buf = Vec::with_capacity(prices.len() * 8);
    for price in prices {
        buf.extend_from_slice(&price.to_be_bytes());
    }
    store_blob_owned(context, key, buf)
}

/// Where `price` sits in the direction's sorted list, or where it would go. ASC for the up list,
/// DESC for the down list — both so the sweep walks from the front.
fn algo_price_slot(prices: &[u64], trigger_up: bool, price: u64) -> Result<usize, usize> {
    if trigger_up {
        prices.binary_search(&price)
    } else {
        prices.binary_search_by(|p| price.cmp(p))
    }
}

// A trigger level is stored RAW, `id0(32) ++ id1(32) ++ …`, in placement order — the book level's
// layout without its live count (every id here is live). The edits below work on the packed bytes in
// place, as the position registry's do: a level has no size limit, and one edit of a 10,000-id
// msgpack list costs milliseconds. A level left without ids is the empty blob, which deletes the
// key: trigger prices follow the market, so rows left behind would pile up for ever.

fn algo_level_key(market_id: u64, trigger_up: bool, trigger_price: u64) -> B256 {
    if trigger_up {
        algo_up_level_key(market_id, trigger_price)
    } else {
        algo_down_level_key(market_id, trigger_price)
    }
}

/// The packed ids of the trigger level at `key`, refused — as [`unpack_order_ids`] refuses them —
/// when they are not whole 32-byte records.
fn load_algo_level_packed<H: PerpHost>(
    context: &mut H,
    key: B256,
) -> Result<Vec<u8>, PerpError> {
    let buf = load_blob(context, key)?;
    if !buf.len().is_multiple_of(32) {
        return Err(perp_err("corrupt order-id queue blob"));
    }
    Ok(buf)
}

/// Cuts every id `gone` accepts out of a packed level, keeping the others in order. `false` when
/// there was none.
fn drop_packed_ids(buf: &mut Vec<u8>, gone: impl Fn(&[u8]) -> bool) -> bool {
    let held = buf.len();
    let mut kept = 0;
    for at in (0..held).step_by(32) {
        if gone(&buf[at..at + 32]) {
            continue;
        }
        if kept != at {
            buf.copy_within(at..at + 32, kept);
        }
        kept += 32;
    }
    buf.truncate(kept);
    kept != held
}

/// Algo order ids queued at one trigger price, in placement order.
pub fn load_algo_level<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    trigger_up: bool,
    trigger_price: u64,
) -> Result<Vec<[u8; 32]>, PerpError> {
    unpack_order_ids(&load_blob(context, algo_level_key(market_id, trigger_up, trigger_price))?)
}

/// One conditional order's place in the fixed trigger index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AlgoIndexSlot {
    pub trigger_up: bool,
    pub trigger_price: u64,
    pub order_id: [u8; 32],
}

/// The slots of one direction, sorted by price; at one price they keep the order given.
fn algo_slots_by_price(slots: &[AlgoIndexSlot], trigger_up: bool) -> Vec<&AlgoIndexSlot> {
    let mut of_direction: Vec<_> = slots.iter().filter(|s| s.trigger_up == trigger_up).collect();
    of_direction.sort_by_key(|s| s.trigger_price);
    of_direction
}

/// Insert an algo order into the trigger index: its level FIFO, and its trigger price into the
/// direction's sorted list if this is the first order at that price.
pub fn algo_index_insert<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    trigger_up: bool,
    trigger_price: u64,
    order_id: [u8; 32],
) -> Result<(), PerpError> {
    algo_index_insert_many(
        context,
        market_id,
        &[AlgoIndexSlot { trigger_up, trigger_price, order_id }],
    )
}

/// [`algo_index_insert`] for several orders at once: the same index as inserting them one by one in
/// the order given, with ONE write per level and at most one price-list write per direction. One
/// match can arm many conditionals, often at the same round-number trigger, and each single insert
/// rewrites its whole level (and, for a new price, the direction's whole list).
pub fn algo_index_insert_many<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    slots: &[AlgoIndexSlot],
) -> Result<(), PerpError> {
    for trigger_up in [true, false] {
        let slots = algo_slots_by_price(slots, trigger_up);
        let mut new_prices = Vec::new();
        for level_slots in slots.chunk_by(|a, b| a.trigger_price == b.trigger_price) {
            let price = level_slots[0].trigger_price;
            let key = algo_level_key(market_id, trigger_up, price);
            let mut level = load_algo_level_packed(context, key)?;
            if level.is_empty() {
                new_prices.push(price);
            }
            level.reserve(level_slots.len() * 32);
            for slot in level_slots {
                level.extend_from_slice(&slot.order_id);
            }
            store_blob_owned(context, key, level)?;
        }
        if new_prices.is_empty() {
            continue;
        }
        let mut prices = load_algo_prices(context, market_id, trigger_up)?;
        let held = prices.len();
        for price in new_prices {
            if let Err(i) = algo_price_slot(&prices, trigger_up, price) {
                prices.insert(i, price);
            }
        }
        if prices.len() != held {
            save_algo_prices(context, market_id, trigger_up, &prices)?;
        }
    }
    Ok(())
}

/// Remove an algo order from the trigger index. When its level empties, the level's key is deleted
/// and its price dropped from the sorted list, so the sweep never walks a price with nothing behind
/// it. An id that is not there writes nothing.
pub fn algo_index_remove<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    trigger_up: bool,
    trigger_price: u64,
    order_id: &[u8; 32],
) -> Result<(), PerpError> {
    algo_index_remove_many(
        context,
        market_id,
        &[AlgoIndexSlot { trigger_up, trigger_price, order_id: *order_id }],
    )
}

/// [`algo_index_remove`] for several orders at once: the same index as removing them one by one, in
/// any order, with at most ONE write per level and one price-list write per direction. Idempotent
/// like the single one: a slot that is not indexed is passed over, and a level that holds none of
/// its slots is not written.
pub fn algo_index_remove_many<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    slots: &[AlgoIndexSlot],
) -> Result<(), PerpError> {
    for trigger_up in [true, false] {
        let slots = algo_slots_by_price(slots, trigger_up);
        let mut emptied = Vec::new();
        for level_slots in slots.chunk_by(|a, b| a.trigger_price == b.trigger_price) {
            let price = level_slots[0].trigger_price;
            let key = algo_level_key(market_id, trigger_up, price);
            let mut level = load_algo_level_packed(context, key)?;
            // Sorted, so that a crowded level costs a binary search per id it holds, not a scan.
            let mut gone: Vec<&[u8]> = level_slots.iter().map(|s| &s.order_id[..]).collect();
            gone.sort_unstable();
            if !drop_packed_ids(&mut level, |id| gone.binary_search(&id).is_ok()) {
                continue; // none of them is indexed here (already removed)
            }
            if level.is_empty() {
                emptied.push(price);
            }
            store_blob_owned(context, key, level)?;
        }
        if emptied.is_empty() {
            continue;
        }
        let mut prices = load_algo_prices(context, market_id, trigger_up)?;
        let held = prices.len();
        for price in emptied {
            if let Ok(i) = algo_price_slot(&prices, trigger_up, price) {
                prices.remove(i);
            }
        }
        if prices.len() != held {
            save_algo_prices(context, market_id, trigger_up, &prices)?;
        }
    }
    Ok(())
}

/// Drop the FIRST `n` ids of the trigger level at (`trigger_up`, `trigger_price`) in ONE level
/// write — the market-wide cancel's level drain (v44 V5b, spec Q46), where
/// [`algo_index_remove`] would rewrite the level once per id (O(K·L) on a crowded round-number
/// level). An emptied level is DELETED and its price dropped from the direction's sorted list.
/// `n == 0` writes nothing; `n` past the level's length is `[INVARIANT]` (the caller counted ids it
/// read from this very level), and so is an emptied level whose price the list does not hold (the
/// caller walked that price off this very list, so a miss means the list is corrupt, and the price
/// would stay listed over a deleted level).
pub fn algo_index_remove_front<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    trigger_up: bool,
    trigger_price: u64,
    n: usize,
) -> Result<(), PerpError> {
    if n == 0 {
        return Ok(());
    }
    let key = algo_level_key(market_id, trigger_up, trigger_price);
    let mut level = load_algo_level_packed(context, key)?;
    let held = level.len() / 32;
    if n > held {
        return Err(perp_invariant_err(format!(
            "algo_index_remove_front: {n} ids to drop from a level of {held} (market {market_id}, \
             price {trigger_price}, up: {trigger_up})"
        )));
    }
    level.drain(..n * 32);
    store_blob_owned(context, key, level)?;
    if n < held {
        return Ok(());
    }
    let mut prices = load_algo_prices(context, market_id, trigger_up)?;
    let Ok(i) = algo_price_slot(&prices, trigger_up, trigger_price) else {
        return Err(perp_invariant_err(format!(
            "algo_index_remove_front: the emptied level's price {trigger_price} is not in the \
             sorted list (market {market_id}, up: {trigger_up})"
        )));
    };
    prices.remove(i);
    save_algo_prices(context, market_id, trigger_up, &prices)
}

/// Live algo order ids a user holds in a market.
pub fn load_user_algo_orders<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
) -> Result<Vec<[u8; 32]>, PerpError> {
    Ok(cold_load::<_, Vec<[u8; 32]>>(context, user_algo_orders_key(user, market_id))?
        .map(|v| (*v).clone())
        .unwrap_or_default())
}

/// Write `user`'s live conditional-order ids in `market_id`. The conditional list is a leg of the
/// per-user market index's activity predicate (an untriggered conditional is an open order the
/// account's cancel-all must reach), so its emptiness is read before the write and the index synced
/// after it, exactly like the book-order lists.
pub fn save_user_algo_orders<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
    ids: &[[u8; 32]],
) -> Result<(), PerpError> {
    let was_active = !load_user_algo_orders(context, user, market_id)?.is_empty();
    store_blob(
        context,
        user_algo_orders_key(user, market_id),
        &encode(&ids.to_vec())?,
    )?;
    sync_user_market_membership(context, user, market_id, was_active, !ids.is_empty())
}

/// Active bid price levels (best = max).
pub fn load_bid_prices<H: PerpHost>(
    context: &mut H,
    market_id: u64,
) -> Result<Vec<u64>, PerpError> {
    use crate::typed_store::Resident;
    match typed_store_mut(context).bid_prices(market_id) {
        Resident::Hit(v) => return Ok(v.clone()),
        Resident::Deleted => return Ok(Vec::new()),
        Resident::Miss => {}
    }
    let arc = cold_load::<_, Vec<u64>>(context, bid_prices_key(market_id))?;
    typed_store_mut(context).fill_bid_prices(market_id, arc.clone());
    Ok(arc.map(|v| (*v).clone()).unwrap_or_default())
}

/// Zero-copy active bid prices (点1): `Arc<Vec<u64>>`, no per-read clone. PURE reads only
/// (BBO / matching walk — bids walk `.iter().rev()`, best = `.last()`). Edits use
/// [`insert_bid_price`] / [`remove_bid_price`].
pub fn load_bid_prices_ref<H: PerpHost>(
    context: &mut H,
    market_id: u64,
) -> Result<std::sync::Arc<Vec<u64>>, PerpError> {
    use crate::typed_store::Resident;
    if let Some(arc) = typed_store_mut(context).bid_prices_arc(market_id) {
        return Ok(arc);
    }
    if matches!(typed_store_mut(context).bid_prices(market_id), Resident::Deleted) {
        return Ok(std::sync::Arc::new(Vec::new()));
    }
    let arc = cold_load::<_, Vec<u64>>(context, bid_prices_key(market_id))?;
    typed_store_mut(context).fill_bid_prices(market_id, arc.clone());
    Ok(arc.unwrap_or_else(|| std::sync::Arc::new(Vec::new())))
}

pub fn save_bid_prices<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    prices: &Vec<u64>,
) -> Result<(), PerpError> {
    typed_store_mut(context).set_bid_prices(market_id, prices.clone());
    crate::fault::after_write()
}

/// Active ask price levels (best = min).
pub fn load_ask_prices<H: PerpHost>(
    context: &mut H,
    market_id: u64,
) -> Result<Vec<u64>, PerpError> {
    use crate::typed_store::Resident;
    match typed_store_mut(context).ask_prices(market_id) {
        Resident::Hit(v) => return Ok(v.clone()),
        Resident::Deleted => return Ok(Vec::new()),
        Resident::Miss => {}
    }
    let arc = cold_load::<_, Vec<u64>>(context, ask_prices_key(market_id))?;
    typed_store_mut(context).fill_ask_prices(market_id, arc.clone());
    Ok(arc.map(|v| (*v).clone()).unwrap_or_default())
}

/// Zero-copy active ask prices (点1): `Arc<Vec<u64>>`, no per-read clone. PURE reads only
/// (asks walk `.iter()`, best = `.first()`).
pub fn load_ask_prices_ref<H: PerpHost>(
    context: &mut H,
    market_id: u64,
) -> Result<std::sync::Arc<Vec<u64>>, PerpError> {
    use crate::typed_store::Resident;
    if let Some(arc) = typed_store_mut(context).ask_prices_arc(market_id) {
        return Ok(arc);
    }
    if matches!(typed_store_mut(context).ask_prices(market_id), Resident::Deleted) {
        return Ok(std::sync::Arc::new(Vec::new()));
    }
    let arc = cold_load::<_, Vec<u64>>(context, ask_prices_key(market_id))?;
    typed_store_mut(context).fill_ask_prices(market_id, arc.clone());
    Ok(arc.unwrap_or_else(|| std::sync::Arc::new(Vec::new())))
}

pub fn save_ask_prices<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    prices: &Vec<u64>,
) -> Result<(), PerpError> {
    typed_store_mut(context).set_ask_prices(market_id, prices.clone());
    crate::fault::after_write()
}

// (Removed the key-based `mutate_level` — superseded by the typed store's op-specific level edits,
// `TypedPerpStore::{level_push, level_decr}`; the RAW-codec level path no longer flows through the
// type-erased overlay.)

// ── Order book: FIFO queue at a price level ───────────────────────────────────

/// Packs an order-id FIFO queue as raw concatenated 32-byte ids — the most compact form for a
/// homogeneous fixed-size-id list, with zero msgpack overhead (P4/#20), the inverse of
/// `unpack_order_ids`. Test-only since the seen log replaced the last production caller (the
/// per-bucket seen index); the round-trip test keeps the shared layout pinned.
#[cfg(test)]
fn pack_order_ids(queue: &[[u8; 32]]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(queue.len() * 32);
    for id in queue {
        buf.extend_from_slice(id);
    }
    buf
}

/// Cold read for a level (raw codec): cross-block decoded store (Arc<LevelBlob>, zero clone) →
/// committed bytes → `unpack_level` once. Mirrors [`cold_load`] but for the non-msgpack level blob.
fn cold_load_level<H: PerpHost>(
    context: &mut H,
    key: B256,
) -> Result<Option<std::sync::Arc<LevelBlob>>, PerpError> {
    if let Some(arc) = context.perp_load_arc(key)? {
        if let Ok(b) = std::sync::Arc::downcast::<LevelBlob>(arc) {
            return Ok(Some(b));
        }
    }
    let buf = load_blob(context, key)?;
    if buf.is_empty() {
        return Ok(None);
    }
    Ok(Some(std::sync::Arc::new(unpack_level(&buf)?)))
}

// (Removed `ser_level` / `clone_level` — the overlay deferred-`Struct` level serializer + cloner.
// The typed store serializes levels directly via `pack_level` in its `take_delta`; the raw-codec
// level path no longer uses the type-erased overlay's fn-pointer machinery.)

/// Reads a resident bid level blob (typed store) or cold-loads + fills it. A cold-absent level is
/// the empty default (count 0, no ids) — same as `unpack_level("")`.
fn bid_level_blob<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    price: u64,
) -> Result<std::sync::Arc<LevelBlob>, PerpError> {
    if let Some(arc) = typed_store_mut(context).bid_level_arc(market_id, price) {
        return Ok(arc);
    }
    if typed_store_mut(context).bid_level_resident(market_id, price) {
        return Ok(std::sync::Arc::new(LevelBlob::default())); // resident cold-absent (fill None)
    }
    let arc = cold_load_level(context, bid_level_key(market_id, price))?;
    typed_store_mut(context).fill_bid_level(market_id, price, arc.clone());
    Ok(arc.unwrap_or_else(|| std::sync::Arc::new(LevelBlob::default())))
}

fn ask_level_blob<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    price: u64,
) -> Result<std::sync::Arc<LevelBlob>, PerpError> {
    if let Some(arc) = typed_store_mut(context).ask_level_arc(market_id, price) {
        return Ok(arc);
    }
    if typed_store_mut(context).ask_level_resident(market_id, price) {
        return Ok(std::sync::Arc::new(LevelBlob::default()));
    }
    let arc = cold_load_level(context, ask_level_key(market_id, price))?;
    typed_store_mut(context).fill_ask_level(market_id, price, arc.clone());
    Ok(arc.unwrap_or_else(|| std::sync::Arc::new(LevelBlob::default())))
}

/// Makes the `side` level at (`market_id`, `price`) resident in the typed store (cold-fill on the
/// block's first touch) — the precondition of the level ops (`level_push` / `level_decr`).
fn ensure_level_resident<H: PerpHost>(
    context: &mut H,
    side: Side,
    market_id: u64,
    price: u64,
) -> Result<(), PerpError> {
    let resident = match side {
        Side::Buy => typed_store_mut(context).bid_level_resident(market_id, price),
        Side::Sell => typed_store_mut(context).ask_level_resident(market_id, price),
    };
    if !resident {
        match side {
            Side::Buy => {
                let arc = cold_load_level(context, bid_level_key(market_id, price))?;
                typed_store_mut(context).fill_bid_level(market_id, price, arc);
            }
            Side::Sell => {
                let arc = cold_load_level(context, ask_level_key(market_id, price))?;
                typed_store_mut(context).fill_ask_level(market_id, price, arc);
            }
        }
    }
    Ok(())
}

/// Reads a bid level's FIFO ids (for tests / callers that only need the ids).
pub fn load_bid_level<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    price: u64,
) -> Result<Vec<[u8; 32]>, PerpError> {
    Ok(bid_level_blob(context, market_id, price)?.ids.clone())
}

/// Zero-copy bid level read (点1): `Arc<LevelBlob>` (ids + count).
pub fn load_bid_level_arc<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    price: u64,
) -> Result<std::sync::Arc<LevelBlob>, PerpError> {
    bid_level_blob(context, market_id, price)
}

/// Writes a bid level (live `count` + `ids`).
pub fn save_bid_level<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    price: u64,
    count: u64,
    ids: &[[u8; 32]],
) -> Result<(), PerpError> {
    typed_store_mut(context).set_bid_level(
        market_id,
        price,
        LevelBlob {
            count,
            ids: ids.to_vec(),
        },
    );
    crate::fault::after_write()
}

/// Reads an ask level's FIFO ids.
pub fn load_ask_level<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    price: u64,
) -> Result<Vec<[u8; 32]>, PerpError> {
    Ok(ask_level_blob(context, market_id, price)?.ids.clone())
}

/// Zero-copy ask level read (点1): `Arc<LevelBlob>` (ids + count).
pub fn load_ask_level_arc<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    price: u64,
) -> Result<std::sync::Arc<LevelBlob>, PerpError> {
    ask_level_blob(context, market_id, price)
}

/// Writes an ask level (live `count` + `ids`).
pub fn save_ask_level<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    price: u64,
    count: u64,
    ids: &[[u8; 32]],
) -> Result<(), PerpError> {
    typed_store_mut(context).set_ask_level(
        market_id,
        price,
        LevelBlob {
            count,
            ids: ids.to_vec(),
        },
    );
    crate::fault::after_write()
}

// ── Order book helpers ────────────────────────────────────────────────────────

/// Insert `price` into the active bid price set if not already present. O(log n) binary_search + O(n) memmove.
pub fn insert_bid_price<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    price: u64,
) -> Result<(), PerpError> {
    // Conditional write: the key is marked (delta membership) ONLY when the price is newly
    // inserted, preserving the "no store when already present" commitment semantics. Materialize
    // first (cold fill), then the store's op.
    ensure_bid_prices_resident(context, market_id)?;
    typed_store_mut(context).prices_insert(Side::Buy, market_id, price);
    crate::fault::after_write()
}

/// Insert `price` into the active ask price set if not already present. O(log n) binary_search + O(n) memmove.
pub fn insert_ask_price<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    price: u64,
) -> Result<(), PerpError> {
    ensure_ask_prices_resident(context, market_id)?;
    typed_store_mut(context).prices_insert(Side::Sell, market_id, price);
    crate::fault::after_write()
}

/// Remove `price` from the active bid price set (call when level becomes empty). O(log n).
/// An unconditional write (marked even when the price is absent), like the old load → remove → save.
pub fn remove_bid_price<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    price: u64,
) -> Result<(), PerpError> {
    ensure_bid_prices_resident(context, market_id)?;
    typed_store_mut(context).prices_remove(Side::Buy, market_id, price);
    crate::fault::after_write()
}

/// Remove `price` from the active ask price set (call when level becomes empty). O(log n).
/// An unconditional write, see [`remove_bid_price`].
pub fn remove_ask_price<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    price: u64,
) -> Result<(), PerpError> {
    ensure_ask_prices_resident(context, market_id)?;
    typed_store_mut(context).prices_remove(Side::Sell, market_id, price);
    crate::fault::after_write()
}

/// Rest an order at a bid level: push its id to the FIFO AND bump the live count, in ONE in-place
/// blob write (was push + a separate incr_level_count on a separate key).
pub fn push_bid_order<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    price: u64,
    order_id: [u8; 32],
) -> Result<(), PerpError> {
    ensure_level_resident(context, Side::Buy, market_id, price)?;
    typed_store_mut(context).level_push(Side::Buy, market_id, price, order_id);
    crate::fault::after_write()
}

/// Rest an order at an ask level. See [`push_bid_order`].
pub fn push_ask_order<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    price: u64,
    order_id: [u8; 32],
) -> Result<(), PerpError> {
    ensure_level_resident(context, Side::Sell, market_id, price)?;
    typed_store_mut(context).level_push(Side::Sell, market_id, price, order_id);
    crate::fault::after_write()
}

// ── Per-level live-order count (lazy-queue) ────────────────────────────────────
// The count of LIVE (Open/PartiallyFilled) orders at a level, stored IN the level blob next to the
// FIFO ids (Obs-1 merge: one key, not two). lazy-queue leaves cancelled/filled ids in the FIFO
// (swept by the next match walk), so `ids.len()` no longer tracks liveness — `count` is the
// authoritative "is the level empty?" signal. Maintained by: rest (push +1), cancel (decr −1),
// cancel-all (decr −live), and the match walk (`SaveLevel` carries the post-walk survivor count).
// An order `modifyOrder` moves is the exception: it lives on, so its id leaves the FIFO at once
// ([`remove_level_id`]).
// count == 0 → the whole level blob is deleted (stale ids discarded).

pub fn load_bid_count<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    price: u64,
) -> Result<u64, PerpError> {
    Ok(bid_level_blob(context, market_id, price)?.count)
}

pub fn load_ask_count<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    price: u64,
) -> Result<u64, PerpError> {
    Ok(ask_level_blob(context, market_id, price)?.count)
}

/// Takes the live order `order_id` out of its level's FIFO; the count stays, for the caller to
/// lower ([`decr_level_count`]).
///
/// A cancel leaves the id behind, dead because the order's record is gone. An order that goes on
/// living (`modifyOrder`) must not leave it: the id would find the record again, and with it a place
/// the order has given up. So an id is in at most one FIFO, at most once. O(depth).
pub fn remove_level_id<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    side: Side,
    price: u64,
    order_id: &[u8; 32],
) -> Result<(), PerpError> {
    let level = match side {
        Side::Buy => bid_level_blob(context, market_id, price)?,
        Side::Sell => ask_level_blob(context, market_id, price)?,
    };
    let mut ids = level.ids.clone();
    let Some(at) = ids.iter().position(|id| id == order_id) else {
        return Err(perp_invariant_err(format!(
            "the {side:?} level {price} of market {market_id} does not list its live order 0x{}",
            primitives::hex::encode(order_id)
        )));
    };
    ids.remove(at);
    match side {
        Side::Buy => save_bid_level(context, market_id, price, level.count, &ids),
        Side::Sell => save_ask_level(context, market_id, price, level.count, &ids),
    }
}

/// Decrement a side's level count by `n` (orders removed: cancel / bulk-cancel). Returns the new
/// count. On reaching 0 the level is EMPTY → the FIFO ids are cleared so the blob packs to empty
/// (delete); the caller still removes the price from the index. Saturates at 0.
pub fn decr_level_count<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    side: Side,
    price: u64,
    n: u64,
) -> Result<u64, PerpError> {
    ensure_level_resident(context, side, market_id, price)?;
    let count = typed_store_mut(context).level_decr(side, market_id, price, n);
    crate::fault::after_write()?;
    Ok(count)
}

// ── Best bid / ask cache ──────────────────────────────────────────────────────
// Field accessors on the grouped [`MarketHot`] blob (0 = "no orders on that side"). Kept in sync
// with the sorted price lists so callers can avoid loading the full list for a PostOnly / spread
// check.

pub fn load_best_bid<H: PerpHost>(
    context: &mut H,
    market_id: u64,
) -> Result<u64, PerpError> {
    Ok(load_market_hot(context, market_id)?.best_bid)
}

pub fn save_best_bid<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    price: u64,
) -> Result<(), PerpError> {
    mutate_market_hot(context, market_id, |h| h.best_bid = price)
}

pub fn load_best_ask<H: PerpHost>(
    context: &mut H,
    market_id: u64,
) -> Result<u64, PerpError> {
    Ok(load_market_hot(context, market_id)?.best_ask)
}

pub fn save_best_ask<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    price: u64,
) -> Result<(), PerpError> {
    mutate_market_hot(context, market_id, |h| h.best_ask = price)
}

/// Re-derive best_bid from the current bid price list (already in journal cache after matching).
/// Call this after any operation that may have removed the top bid level.
pub fn refresh_best_bid<H: PerpHost>(
    context: &mut H,
    market_id: u64,
) -> Result<u64, PerpError> {
    let prices = load_bid_prices(context, market_id)?;
    let best = prices.last().copied().unwrap_or(0); // bids: best = max
    save_best_bid(context, market_id, best)?;
    Ok(best)
}

/// Re-derive best_ask from the current ask price list (already in journal cache after matching).
/// Call this after any operation that may have removed the top ask level.
pub fn refresh_best_ask<H: PerpHost>(
    context: &mut H,
    market_id: u64,
) -> Result<u64, PerpError> {
    let prices = load_ask_prices(context, market_id)?;
    let best = prices.first().copied().unwrap_or(0);
    save_best_ask(context, market_id, best)?;
    Ok(best)
}
// ── API key (ed25519 signed orders) ──────────────────────────────────────────

pub fn load_api_key<H: PerpHost>(
    context: &mut H,
    user: Address,
    key_id: u8,
) -> Result<Option<ApiKey>, PerpError> {
    let buf = load_blob(context, api_key_key(user, key_id))?;
    if buf.is_empty() {
        return Ok(None);
    }
    Ok(Some(decode(&buf)?))
}

pub fn save_api_key<H: PerpHost>(
    context: &mut H,
    user: Address,
    key_id: u8,
    key: ApiKey,
) -> Result<(), PerpError> {
    let buf = encode(&key)?;
    store_blob(context, api_key_key(user, key_id), &buf)?;
    // Track this key_id in the user's id list (deduplicated).
    let mut ids = load_api_key_ids(context, user)?;
    if !ids.contains(&key_id) {
        ids.push(key_id);
        ids.sort_unstable();
        save_api_key_ids(context, user, &ids)?;
    }
    Ok(())
}

pub fn delete_api_key<H: PerpHost>(
    context: &mut H,
    user: Address,
    key_id: u8,
) -> Result<(), PerpError> {
    store_blob(context, api_key_key(user, key_id), &[])?;
    let mut ids = load_api_key_ids(context, user)?;
    ids.retain(|&id| id != key_id);
    save_api_key_ids(context, user, &ids)
}

pub fn load_api_key_ids<H: PerpHost>(
    context: &mut H,
    user: Address,
) -> Result<Vec<u8>, PerpError> {
    let buf = load_blob(context, api_key_ids_key(user))?;
    if buf.is_empty() {
        return Ok(vec![]);
    }
    decode(&buf)
}

fn save_api_key_ids<H: PerpHost>(
    context: &mut H,
    user: Address,
    ids: &[u8],
) -> Result<(), PerpError> {
    let buf = encode(&ids)?;
    store_blob(context, api_key_ids_key(user), &buf)
}

// ── Role addresses ────────────────────────────────────────────────────────────

pub fn load_oracle<H: PerpHost>(context: &mut H) -> Result<Address, PerpError> {
    let buf = load_blob(context, oracle_key())?;
    if buf.is_empty() {
        return Ok(Address::ZERO);
    }
    decode(&buf)
}

pub fn save_oracle<H: PerpHost>(
    context: &mut H,
    oracle: Address,
) -> Result<(), PerpError> {
    let buf = encode(&oracle)?;
    store_blob(context, oracle_key(), &buf)
}

pub fn load_market_manager<H: PerpHost>(context: &mut H) -> Result<Address, PerpError> {
    let buf = load_blob(context, market_manager_key())?;
    if buf.is_empty() {
        return Ok(Address::ZERO);
    }
    decode(&buf)
}

pub fn save_market_manager<H: PerpHost>(
    context: &mut H,
    manager: Address,
) -> Result<(), PerpError> {
    let buf = encode(&manager)?;
    store_blob(context, market_manager_key(), &buf)
}

/// The guardian address (the emergency switches' second role); `Address::ZERO` when unset.
pub fn load_guardian<H: PerpHost>(context: &mut H) -> Result<Address, PerpError> {
    let buf = load_blob(context, guardian_key())?;
    if buf.is_empty() {
        return Ok(Address::ZERO);
    }
    decode(&buf)
}

/// Writes the guardian address (`Address::ZERO` revokes the role). Gated by the caller.
pub fn save_guardian<H: PerpHost>(
    context: &mut H,
    guardian: Address,
) -> Result<(), PerpError> {
    let buf = encode(&guardian)?;
    store_blob(context, guardian_key(), &buf)
}

// ── Custody vault ─────────────────────────────────────────────────────────────

/// The CURRENT custody vault — the one caller `vaultDeposit` / `vaultWithdraw` accept;
/// `Address::ZERO` while none is set. Byte tier, encoded like the guardian (bin8(20)).
pub fn load_vault<H: PerpHost>(context: &mut H) -> Result<Address, PerpError> {
    let buf = load_blob(context, vault_key())?;
    if buf.is_empty() {
        return Ok(Address::ZERO);
    }
    decode(&buf)
}

/// Writes the current custody vault. An ORDINARY (non-sticky) write on purpose: a vault
/// transaction that reverts after the engine call must undo it. Validation (non-zero, a contract,
/// set once by `initVault`) is the caller's.
pub fn save_vault<H: PerpHost>(context: &mut H, vault: Address) -> Result<(), PerpError> {
    let buf = encode(&vault)?;
    store_blob(context, vault_key(), &buf)
}

/// The pending vault change (`proposeVaultChange`'s 72-hour timelock); `None` while none is
/// pending. Byte tier, positional `PendingVaultChange`. A change that expired untouched still reads
/// back — expiry is the caller's comparison against `expires_at`, never a delete.
pub fn load_pending_vault_change<H: PerpHost>(
    context: &mut H,
) -> Result<Option<PendingVaultChange>, PerpError> {
    let buf = load_blob(context, pending_vault_key())?;
    if buf.is_empty() {
        return Ok(None);
    }
    decode(&buf).map(Some)
}

/// Writes the pending vault change; `None` writes the empty value (a delete), the `gsts` way, so
/// "no change pending" has the one encoding of an absent key. An ORDINARY (non-sticky) write:
/// a reverting transaction must undo it. Validation is the callers'.
pub fn save_pending_vault_change<H: PerpHost>(
    context: &mut H,
    pending: Option<&PendingVaultChange>,
) -> Result<(), PerpError> {
    match pending {
        None => store_blob(context, pending_vault_key(), &[]),
        Some(p) => {
            let buf = encode(p)?;
            store_blob(context, pending_vault_key(), &buf)
        }
    }
}

// ── Two-step admin transfer ───────────────────────────────────────────────────

/// The admin nomination (`transferAdmin`); `None` while none is pending. Byte tier, positional
/// `PendingAdmin` (v44 V2c: the nominee AND its block time, like `pvlt`). A nomination that expired
/// untouched still reads back — expiry is the caller's comparison against `expires_at`, never a
/// delete.
pub fn load_pending_admin<H: PerpHost>(
    context: &mut H,
) -> Result<Option<PendingAdmin>, PerpError> {
    let buf = load_blob(context, pending_admin_key())?;
    if buf.is_empty() {
        return Ok(None);
    }
    decode(&buf).map(Some)
}

/// Writes the admin nomination; `None` (no nomination) writes the empty value (a delete), so an
/// absent key is the one encoding of "none" and a stored nominee is never zero (the caller maps a
/// zero nomination to `None`). An ORDINARY (non-sticky) write.
pub fn save_pending_admin<H: PerpHost>(
    context: &mut H,
    pending: Option<&PendingAdmin>,
) -> Result<(), PerpError> {
    match pending {
        None => store_blob(context, pending_admin_key(), &[]),
        Some(p) => {
            debug_assert!(p.pending != Address::ZERO, "a zero nomination is stored as a delete");
            let buf = encode(p)?;
            store_blob(context, pending_admin_key(), &buf)
        }
    }
}

// ── Trading-fee recipient (freeze-round spec D5) ──────────────────────────────

/// The SEPARATELY SET fee recipient (`setFeeRecipient`) — the STORED value; `Address::ZERO` while
/// none is set. Byte tier, encoded like the admin (bin8(20)). What the fees actually go to is
/// [`load_fee_recipient`].
pub fn load_fee_recipient_raw<H: PerpHost>(context: &mut H) -> Result<Address, PerpError> {
    let buf = load_blob(context, fee_recipient_key())?;
    if buf.is_empty() {
        return Ok(Address::ZERO);
    }
    decode(&buf)
}

/// Writes the separately set fee recipient; `Address::ZERO` (none — the fees follow the admin)
/// writes the empty value (a delete), the `padm` way, so an absent key is the one encoding of
/// "none". An ORDINARY (non-sticky) write. Validation is the caller's (`setFeeRecipient`).
pub fn save_fee_recipient_raw<H: PerpHost>(
    context: &mut H,
    recipient: Address,
) -> Result<(), PerpError> {
    if recipient == Address::ZERO {
        return store_blob(context, fee_recipient_key(), &[]);
    }
    let buf = encode(&recipient)?;
    store_blob(context, fee_recipient_key(), &buf)
}

/// **The EFFECTIVE fee recipient** (spec Q29 / Q35): the separately set one when there is one,
/// else the admin — read NOW, so a change applies from the next fee credited. `Address::ZERO` only
/// while neither is set (before `initAdmin`); every fee credit refuses that
/// (`placeOrder: fee recipient not initialised`). One read when a recipient is set, two otherwise.
pub fn load_fee_recipient<H: PerpHost>(context: &mut H) -> Result<Address, PerpError> {
    Ok(load_fee_recipient_stored_and_effective(context)?.1)
}

/// `(stored, effective)` — the separately set recipient as stored ([`load_fee_recipient_raw`];
/// zero = none set) and the EFFECTIVE one [`load_fee_recipient`] resolves from it, read once
/// (`getFeeRecipient`, spec Q29). The one place the "stored, else the admin" rule is written.
pub fn load_fee_recipient_stored_and_effective<H: PerpHost>(
    context: &mut H,
) -> Result<(Address, Address), PerpError> {
    let stored = load_fee_recipient_raw(context)?;
    if stored != Address::ZERO {
        return Ok((stored, stored));
    }
    Ok((stored, load_admin(context)?))
}

// ── Global trading state (emergency stop) ─────────────────────────────────────

/// The global trading state — the global status and the withdrawal pause. Byte tier, like the
/// other parameterless globals. An absent key is the default: normal, withdrawals open.
pub fn load_global_trading_state<H: PerpHost>(
    context: &mut H,
) -> Result<GlobalTradingState, PerpError> {
    let buf = load_blob(context, global_status_key())?;
    if buf.is_empty() {
        return Ok(GlobalTradingState::default());
    }
    decode(&buf)
}

/// Writes the global trading state. The DEFAULT state is written as the empty value — the key
/// becomes absent — so a switch flipped and flipped back leaves no blob behind and the absent key
/// stays the one encoding of "normal, open". Validation (a status code of at most 2) is the
/// callers'.
pub fn save_global_trading_state<H: PerpHost>(
    context: &mut H,
    state: &GlobalTradingState,
) -> Result<(), PerpError> {
    if state.is_default() {
        return store_blob(context, global_status_key(), &[]);
    }
    let buf = encode(state)?;
    store_blob(context, global_status_key(), &buf)
}

// ── Global withdrawal limit (freeze-round spec D2) ────────────────────────────

/// The global withdrawal limit and its window of hourly buckets — withdrawn, deposited and the peak
/// net outflow per hour (`wdlm`). Byte tier, like the other parameterless globals. An absent key is
/// the default: no limit, nothing recorded.
pub fn load_withdrawal_window<H: PerpHost>(
    context: &mut H,
) -> Result<WithdrawalWindow, PerpError> {
    let buf = load_blob(context, withdrawal_limit_key())?;
    if buf.is_empty() {
        return Ok(WithdrawalWindow::default());
    }
    decode(&buf)
}

/// Writes the withdrawal window. The DEFAULT state (no limit, no bucket) is written as the empty
/// value — the key becomes absent — the `gsts` way, so it stays the one encoding of "no limit,
/// nothing recorded". An ORDINARY (non-sticky) write: a reverting vault transaction undoes its
/// record with it (spec Q19). Pruning is the callers' (`WithdrawalWindow::record_withdrawal` /
/// `record_deposit` / `record_exempt_withdrawal` prune themselves).
pub fn save_withdrawal_window<H: PerpHost>(
    context: &mut H,
    window: &WithdrawalWindow,
) -> Result<(), PerpError> {
    if window.is_default() {
        return store_blob(context, withdrawal_limit_key(), &[]);
    }
    let buf = encode(window)?;
    store_blob(context, withdrawal_limit_key(), &buf)
}

/// **The trading status IN FORCE for `market`**: the stricter of its own status and the global
/// one (`TradingStatus::effective`). One byte-tier read — the global blob — on top of the market the
/// caller already holds.
pub fn effective_trading_status<H: PerpHost>(
    context: &mut H,
    market: &Market,
) -> Result<TradingStatus, PerpError> {
    let global = load_global_trading_state(context)?;
    Ok(TradingStatus::effective(market.status, global.global_status))
}

// ── Index price state ─────────────────────────────────────────────────────────

pub fn load_index_price_state<H: PerpHost>(
    context: &mut H,
    market_id: u64,
) -> Result<IndexPriceState, PerpError> {
    let buf = load_blob(context, index_price_state_key(market_id))?;
    if buf.is_empty() {
        return Ok(IndexPriceState::default());
    }
    decode(&buf)
}

pub fn save_index_price_state<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    state: &IndexPriceState,
) -> Result<(), PerpError> {
    let buf = encode(state)?;
    store_blob(context, index_price_state_key(market_id), &buf)
}

// ── Index mode state (book-EWMA accumulator + handover ramp) ──────────────────

pub fn load_index_mode_state<H: PerpHost>(
    context: &mut H,
    market_id: u64,
) -> Result<IndexModeState, PerpError> {
    let buf = load_blob(context, index_mode_state_key(market_id))?;
    if buf.is_empty() {
        return Ok(IndexModeState::default());
    }
    decode(&buf)
}

pub fn save_index_mode_state<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    state: &IndexModeState,
) -> Result<(), PerpError> {
    let buf = encode(state)?;
    store_blob(context, index_mode_state_key(market_id), &buf)
}

// ── Price mid window (30s MA basis input) ─────────────────────────────────────

pub fn load_index_price_history<H: PerpHost>(
    context: &mut H,
    market_id: u64,
) -> Result<IndexPriceHistory, PerpError> {
    let buf = load_blob(context, index_price_history_key(market_id))?;
    if buf.is_empty() {
        return Ok(IndexPriceHistory::default());
    }
    decode(&buf)
}

pub fn save_index_price_history<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    history: &IndexPriceHistory,
) -> Result<(), PerpError> {
    let buf = encode(history)?;
    store_blob(context, index_price_history_key(market_id), &buf)
}

pub fn load_price_basis_ewma<H: PerpHost>(
    context: &mut H,
    market_id: u64,
) -> Result<PriceBasisEwma, PerpError> {
    let buf = load_blob(context, price_basis_ewma_key(market_id))?;
    if buf.is_empty() {
        return Ok(PriceBasisEwma::default());
    }
    decode(&buf)
}

pub fn save_price_basis_ewma<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    state: &PriceBasisEwma,
) -> Result<(), PerpError> {
    let buf = encode(state)?;
    store_blob(context, price_basis_ewma_key(market_id), &buf)
}

pub fn load_price_basis_window<H: PerpHost>(
    context: &mut H,
    market_id: u64,
) -> Result<PriceBasisWindow, PerpError> {
    let buf = load_blob(context, price_basis_window_key(market_id))?;
    if buf.is_empty() {
        return Ok(PriceBasisWindow::default());
    }
    decode(&buf)
}

pub fn save_price_basis_window<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    window: &PriceBasisWindow,
) -> Result<(), PerpError> {
    let buf = encode(window)?;
    store_blob(context, price_basis_window_key(market_id), &buf)
}

/// Clear `market_id`'s price2 basis state — the 30 s mid window and the EWMA basis — the basis reset
/// of a market-wide cancel that ends `done` (v44 V5b, spec Q47). Writes only a blob that is
/// PRESENT (an empty write deletes the key), so a repeated `done` call writes nothing; absent,
/// they read back as an empty window and `{basis_scaled: 0, last_sample_ts: 0}`, so the next push
/// computes price2 = index until a real quote is sampled. The index history, the last traded price
/// and the mark are left alone. Returns how many blobs it deleted.
pub fn clear_price_basis<H: PerpHost>(
    context: &mut H,
    market_id: u64,
) -> Result<u32, PerpError> {
    let mut deleted = 0;
    for key in [price_basis_window_key(market_id), price_basis_ewma_key(market_id)] {
        if !load_blob(context, key)?.is_empty() {
            store_blob(context, key, &[])?;
            deleted += 1;
        }
    }
    Ok(deleted)
}

// ── Last traded price (contract price) ───────────────────────────────────────
// Field accessor on the grouped [`MarketHot`] blob.

pub fn load_last_traded_price<H: PerpHost>(
    context: &mut H,
    market_id: u64,
) -> Result<u64, PerpError> {
    Ok(load_market_hot(context, market_id)?.last_traded)
}

pub fn save_last_traded_price<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    price: u64,
) -> Result<(), PerpError> {
    #[cfg(feature = "test-fork")]
    let counts = context.fork().is_active(crate::fork::PerpFork::TestNext);
    mutate_market_hot(context, market_id, |h| {
        h.last_traded = price;
        #[cfg(feature = "test-fork")]
        if counts {
            h.test_trades += 1;
        }
    })
}

// ── Funding state ─────────────────────────────────────────────────────────────

pub fn load_funding_state<H: PerpHost>(
    context: &mut H,
    market_id: u64,
) -> Result<FundingState, PerpError> {
    let buf = load_blob(context, funding_state_key(market_id))?;
    if buf.is_empty() {
        return Ok(FundingState::default());
    }
    decode(&buf)
}

/// Writes a market's [`FundingState`] — and is the ONE door through which its
/// `cumulative_funding_index` moves, so it also keeps the index's MIRROR on the `Market` blob
/// ([`Market::cumulative_funding_index`]) equal to it.
///
/// The mirror lets an account fold price each cross position's pending funding from the
/// `{Market, position}` pair it already loads, without a third load per market. `FundingState`
/// stays the source of truth: settlement reads it, the folds read the copy, and
/// `funding::compute_funding_settlement` cross-checks the two in `debug_assertions` builds.
///
/// The mirror is written ONLY when it differs, so the oracle's between-epoch save (which rewrites
/// `next_funding_ts` bookkeeping with an unchanged index) does not touch the `Market` here — it is
/// rewritten by `save_mark_price` on that same tick regardless. A market that does not exist has
/// nothing to mirror into (no production path saves funding state for one).
pub fn save_funding_state<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    state: &FundingState,
) -> Result<(), PerpError> {
    let buf = encode(state)?;
    store_blob(context, funding_state_key(market_id), &buf)?;
    let index = state.cumulative_funding_index;
    let stale = load_market_ref(context, market_id)?
        .is_some_and(|m| m.cumulative_funding_index != index);
    if stale {
        mutate_market(context, market_id, |m| m.cumulative_funding_index = index)?;
    }
    Ok(())
}

// ── Insurance Fund ────────────────────────────────────────────────────────────

/// The insurance fund balance (`getInsuranceFund`): a SIGNED `i128`, read from either compact form
/// (see [`save_insurance_fund`]); an absent key is 0.
///
/// Signed (owner decision O15, `docs/perpdex-vault-custody-spec.md` §11): a deficit the fund cannot
/// cover takes it below zero instead of being socialised, so a negative balance IS the on-chain
/// record of the uncovered shortfall, and every later inflow (a clearance fee, an admin deposit)
/// fills it first. Nothing gates on its sign except the insurance-fund withdrawal (A-4).
///
/// Every writer moves it with `i128` SATURATING arithmetic and a `debug_assert!` on the bound (Q23):
/// each credit or debit is at most `u64::MAX` (an absorption) or `2^127` (a negative wallet's
/// clearance), so the bound needs some `2^64` operations — unreachable — and the writers stay
/// TOTAL (only the storage layer errs).
pub fn load_insurance_fund<H: PerpHost>(context: &mut H) -> Result<i128, PerpError> {
    let buf = load_blob(context, insurance_fund_key())?;
    if buf.is_empty() {
        return Ok(0);
    }
    decode(&buf)
}

/// Stores the insurance fund balance with [`encode_compact_i128`]: a plain msgpack int while it
/// fits an `i64` — byte-identical, on `[0, i64::MAX]`, to the former unsigned compact form (and to
/// the `u64` blob before it) — and a 16-byte `bin` beyond.
pub fn save_insurance_fund<H: PerpHost>(
    context: &mut H,
    balance: i128,
) -> Result<(), PerpError> {
    let buf = encode_compact_i128(balance)?;
    store_blob(context, insurance_fund_key(), &buf)
}

/// Absorb ALL of `deficit` into the insurance fund (O15: never capped — what the fund cannot cover
/// takes it below zero). Returns `(absorbed, uncovered)`: `absorbed` is always `deficit`, and
/// `uncovered = deficit − min(deficit, max(0, b))` — the part the balance `b` BEFORE the
/// absorption did not cover (Q22's `InsuranceFundDepleted.badDebt`), positive exactly when the fund
/// crosses from `≥ 0` to `< 0` or was already below zero.
///
/// Writes `b − deficit`, saturating (Q23): `deficit ≤ u64::MAX`, so saturation needs a fund already
/// within `u64::MAX` of `i128::MIN` — about `2^63` maximal absorptions, unreachable.
pub fn absorb_from_insurance_fund<H: PerpHost>(
    context: &mut H,
    deficit: u64,
) -> Result<(u64, u64), PerpError> {
    let balance = load_insurance_fund(context)?;
    // `min(deficit, max(0, b))`, exact and total: a balance past `u64::MAX` covers any `u64`.
    let covered = u64::try_from(balance.max(0)).map_or(deficit, |b| deficit.min(b));
    let uncovered = deficit - covered;
    let new_balance = balance.saturating_sub(i128::from(deficit));
    debug_assert!(
        balance.checked_sub(i128::from(deficit)) == Some(new_balance),
        "insurance fund saturated at i128::MIN absorbing {deficit} from {balance}"
    );
    save_insurance_fund(context, new_balance)?;
    Ok((deficit, uncovered))
}

/// The pending insurance-fund withdrawal (`proposeInsuranceFundWithdrawal`'s 72-hour timelock);
/// `None` while none is pending. Byte tier, positional `PendingIfWithdrawal`. One that expired
/// untouched still reads back — expiry is the caller's comparison against `expires_at`.
pub fn load_pending_if_withdrawal<H: PerpHost>(
    context: &mut H,
) -> Result<Option<PendingIfWithdrawal>, PerpError> {
    let buf = load_blob(context, pending_if_withdrawal_key())?;
    if buf.is_empty() {
        return Ok(None);
    }
    decode(&buf).map(Some)
}

/// Writes the pending insurance-fund withdrawal; `None` writes the empty value (a delete), the
/// `gsts` way. An ORDINARY (non-sticky) write: a reverting transaction must undo it. Validation is
/// the callers'.
pub fn save_pending_if_withdrawal<H: PerpHost>(
    context: &mut H,
    pending: Option<&PendingIfWithdrawal>,
) -> Result<(), PerpError> {
    match pending {
        None => store_blob(context, pending_if_withdrawal_key(), &[]),
        Some(p) => {
            let buf = encode(p)?;
            store_blob(context, pending_if_withdrawal_key(), &buf)
        }
    }
}

// ── Signed-order replay guard (seen-signature set) ─────────────────────────────
// The seen-signature markers and the paged FIFO "seen log" that indexes them for GC — see
// `seen_log`'s module docs. Every write there goes through `store_blob_sticky(_owned)` above (the
// failpoint hook-coverage scan reads `seen_log.rs` too).

pub(crate) mod seen_log;

pub use seen_log::{
    gc_seen_buckets, is_signature_seen, last_perp_seen_log_corrupt_page, mark_signature_seen,
    LAST_SEEN_LOG_CORRUPT_PAGE, PERP_SEEN_LOG_CORRUPT_PAGE_COUNT,
};
#[cfg(test)]
pub(crate) use seen_log::{SEEN_BUCKET_WIDTH_SECS, SEEN_RETENTION_BUCKETS};

// ── Premium index accumulator ─────────────────────────────────────────────────

pub fn load_premium_accumulator<H: PerpHost>(
    context: &mut H,
    market_id: u64,
) -> Result<PremiumIndexAccumulator, PerpError> {
    let buf = load_blob(context, premium_accumulator_key(market_id))?;
    if buf.is_empty() {
        return Ok(PremiumIndexAccumulator::default());
    }
    decode(&buf)
}

pub fn save_premium_accumulator<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    acc: &PremiumIndexAccumulator,
) -> Result<(), PerpError> {
    let buf = encode(acc)?;
    store_blob(context, premium_accumulator_key(market_id), &buf)
}

/// Deletes a market's premium accumulator (an empty value marks the key absent; the next load
/// returns the default, "no epoch running"): `updateMarket` clearing the funding clock when funding
/// is switched off or on (SIDE-1, `risk::market::funding_clock_change`).
pub fn clear_premium_accumulator<H: PerpHost>(
    context: &mut H,
    market_id: u64,
) -> Result<(), PerpError> {
    store_blob(context, premium_accumulator_key(market_id), &[])
}

#[cfg(test)]
mod commitment_tests;

#[cfg(test)]
mod size_probe_tests;

/// Permanent guard for the P4/#20 blob encoding (positional msgpack + serde_bytes byte-arrays +
/// serde_repr integer enums + raw-packed order-id queues). The golden commitment test only detects
/// DRIFT (any byte change re-pins it); these `decode(encode(v)) == v` checks catch a SELF-CONSISTENT
/// mis-round-trip on a field the golden scenario never stresses — negative i128s, bytes > 0x7F in
/// fixed arrays, every enum discriminant, defaulted middle fields at extremes. Value-equality is
/// required: for positional encoding `encode∘decode` is a byte-identity, so a byte round-trip would
/// be vacuously true.
#[cfg(test)]
mod encoding_roundtrip_tests;

/// The liquidation quarantine's state and lifecycle (T4): `quarantine_position` is silent,
/// `save_position` carries `PerpPosition::liq_quarantined` while the position lives and clears it
/// when its life ends, and the account's `LIQ_FLAG_QUARANTINED` ends with its last cross position.
#[cfg(test)]
mod quarantine_tests;
