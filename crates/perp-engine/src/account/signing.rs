//! Signed-entrypoint helpers shared by every `*Signed` call: the best-effort seen-signature GC
//! that follows the replay-marker burn, the recv-window and API-key expiry checks, the
//! signed-message domain header, and ed25519 verification.

use crate::{errors::perp_err, host::PerpHost, storage, types::ApiKey, PerpError};
use ed25519_dalek::{Signature, VerifyingKey};
use primitives::{keccak256, Address};

/// Best-effort seen-signature GC, on the block clock (`storage::gc_seen_buckets` reads it from
/// the host — the one clock the seen log opens pages on).
///
/// The GC is pure housekeeping — it drops replay markers whose recv window expired a full
/// retention margin ago — but it is a fallible WRITE, and it runs after the signature has been
/// burned. The burn is sticky, so an `Err` here would revert a call whose signature stays spent:
/// that signature becomes permanently unusable while its work never happened. So an ordinary error
/// is dropped on the floor (the GC's own deletes are sticky too, so a partial pass stays). A
/// half-done pass is harmless by the same retention argument (`storage::gc_seen_buckets`): the
/// markers it dropped can no longer cause a false reject, its deletes are idempotent, and the next
/// signed call's GC resumes the seen log at the cursor it persisted — a page it did not finish is
/// finished then, so nothing leaks. (The fault sweeps list this as one of the places a reject is
/// absorbed by contract.)
///
/// A [`PerpError::Fatal`] still propagates — that is a node/DB fault, not a housekeeping
/// failure, and it must not be masked (same rule `drive_batch` applies to per-item errors).
pub(crate) fn gc_seen_buckets_best_effort<H: PerpHost>(context: &mut H) -> Result<(), PerpError> {
    match storage::gc_seen_buckets(context) {
        Err(PerpError::Fatal(e)) => Err(PerpError::Fatal(e)),
        _ => Ok(()),
    }
}

// ── Timestamp / recvWindow helpers ────────────────────────────────────────────

/// The longest recv window a signed message may ask for, in seconds. The seen log's retention is
/// pinned above it at compile time (`storage::seen_log`).
pub(crate) const MAX_RECV_WINDOW: u64 = 60;
/// Seconds a signed message's timestamp may lead the block clock.
pub(crate) const CLOCK_SKEW_ALLOWANCE: u64 = 5;

pub(crate) fn check_api_key_expiry<H: PerpHost>(
    context: &mut H,
    key: &ApiKey,
) -> Result<(), &'static str> {
    if key.expiry == 0 {
        return Ok(());
    }
    let block_ts: u64 = context.timestamp();
    if block_ts >= key.expiry {
        return Err("api key has expired");
    }
    Ok(())
}

pub(crate) fn check_recv_window<H: PerpHost>(
    context: &mut H,
    timestamp: u64,
    recv_window: u64,
) -> Result<(), &'static str> {
    let block_ts: u64 = context.timestamp();
    let window = recv_window.min(MAX_RECV_WINDOW);

    // `saturating_add` (T2, RV): a comparison only, and verdict-preserving — a bound past
    // `u64::MAX` admits every `u64` timestamp, which the saturated `u64::MAX` does too. The plain `+`
    // panicked under overflow-checks and wrapped in release (refusing every timestamp then) for a
    // block timestamp within `CLOCK_SKEW_ALLOWANCE` of `u64::MAX`.
    if timestamp > block_ts.saturating_add(CLOCK_SKEW_ALLOWANCE) {
        return Err("timestamp is in the future");
    }
    if block_ts.saturating_sub(timestamp) > window {
        return Err("timestamp expired (outside recvWindow)");
    }
    Ok(())
}

// ── Signed-message domain ─────────────────────────────────────────────────────

/// Writes `prefix || chainId(8 BE)` at the head of a signed message; returns the offset just past
/// it. Every signed entrypoint starts here, so the domain is defined once rather than seven times.
///
/// # Why the chain id is in the message
///
/// Without it a signed payload is valid on EVERY deployment that shares the `perpdex_v1_*` prefix:
/// testnet, mainnet, and both sides of any fork. The seen-signature replay guard does not help —
/// it is per-chain state, so burning a signature on one chain leaves it live on the others. An
/// observer only needs the owner to have registered the same ed25519 key on both (routine — the
/// same key management usually spans environments) and the ~65s recv window to still be open.
/// `transferFromPerpSigned` is the sharpest case: a legitimate withdrawal on A replays as an
/// unauthorised one on B.
///
/// This is EIP-155 / EIP-712's `chainId`, with the prefix playing `name` + `version`. We do NOT
/// bind the contract address: there is exactly one PerpDEX precompile address and it is the same
/// on every deployment, so it would separate nothing.
///
/// ⚠️ Callers write the rest of the message with a CURSOR, not hardcoded offsets. The offsets used
/// to be literals, and adding this field shifted every one of them — exactly the edit where a
/// silent off-by-one produces a message that still verifies against itself and against nothing
/// else. Each site ends with a `debug_assert_eq!` on the final cursor.
#[inline]
pub(crate) fn write_signed_header(buf: &mut [u8], prefix: &[u8], chain_id: u64) -> usize {
    let p = prefix.len();
    buf[..p].copy_from_slice(prefix);
    buf[p..p + 8].copy_from_slice(&chain_id.to_be_bytes());
    p + 8
}

/// Appends `bytes` at `cursor`, returning the new cursor.
#[inline]
pub(crate) fn put(buf: &mut [u8], cursor: usize, bytes: &[u8]) -> usize {
    buf[cursor..cursor + bytes.len()].copy_from_slice(bytes);
    cursor + bytes.len()
}

// ── The signed preamble ───────────────────────────────────────────────────────

/// **The signed preamble of every signed selector** — all seventeen run it, in this order and with
/// these texts (`docs/perpdex-v46-spec.md` Q3; the eleven older selectors spelled it out inline
/// until it was shared):
///
/// 1. the key in `(account, key_id)` — `<sel>: no api key registered for account`;
/// 2. [`check_recv_window`] — `<sel>: timestamp is in the future` / `… expired (outside
///    recvWindow)`;
/// 3. [`check_api_key_expiry`] — `<sel>: api key has expired`;
/// 4. [`verify_ed25519`] over `msg` — `<sel>: signature verification failed` (and the key / length
///    texts);
/// 5. the duplicate probe on `keccak256(signature)` — `<sel>: duplicate signature (already
///    submitted)`;
///
/// all pure reads, so a refusal up to here spends nothing; then
///
/// 6. the sticky burn ([`storage::mark_signature_seen`], the call's first write) and the
///    best-effort GC ([`gc_seen_buckets_best_effort`]).
///
/// `msg` is the selector's canonical message, built by the caller (pure: it does not depend on the
/// key, and the chain id it carries is a pure read, so building it before step 1 changes nothing
/// observable). Returns the verified key: every check the caller runs after this returns — first
/// the key's permission scope (v46 D, spec §5.7: [`refuse_unless_key_permits_market`] and its
/// siblings), then its core's refusals — comes AFTER the burn, so a refusal that can lift later
/// still spends the signature (TS-3b).
///
/// # Why the burn sits where it does
///
/// A signed one-shot authorization is consumed by SUBMISSION, not by success — exactly how an
/// Ethereum nonce is spent by a failed transaction. The burn is a STICKY write
/// (`storage::store_blob_sticky`): it survives the call shell's rollback of the rejected work and
/// the frame revert a rejected call triggers (a revert undoes, then re-applies the sticky writes it
/// undid), so the burn outlives the reject it exists to outlive. Only a discarded transaction (a
/// `Fatal`, a handler error) loses it — and then nothing of the call happened at all. Burning only
/// on success left a REJECTED signature replayable for the rest of its recv window (≤ 65 s),
/// reachable whenever the rejection was TRANSIENT (a FOK that could not fill, a PostOnly that would
/// have crossed, a halted market, an insufficient balance): an observer then landed the call at a
/// moment its owner believed it had failed.
///
/// ⚠️ Two invariants hold this together, and both are load-bearing:
///   * the burn stays AFTER [`verify_ed25519`] — burning before authentication would let anyone
///     write replay markers from arbitrary bytes;
///   * ONLY the replay-guard namespace is sticky (the markers and the seen log:
///     [`storage::mark_signature_seen`] / `storage::gc_seen_buckets`). Anything a core writes
///     before its own reject is rolled back by the shell and counted by its validate-then-apply
///     witness, exactly as on the direct path.
///
/// The GC is best-effort ([`gc_seen_buckets_best_effort`]): a fallible write running after a
/// sticky burn, so surfacing its `Err` would revert a call whose signature is already spent.
#[allow(clippy::too_many_arguments)]
pub(crate) fn authenticate_and_burn<H: PerpHost>(
    context: &mut H,
    sel: &str,
    account: Address,
    key_id: u8,
    timestamp: u64,
    recv_window: u64,
    msg: &[u8],
    signature: &[u8],
) -> Result<ApiKey, PerpError> {
    authenticate_and_burn_hashed(
        context,
        sel,
        account,
        key_id,
        timestamp,
        recv_window,
        msg,
        signature,
    )
    .map(|(api_key, _)| api_key)
}

/// [`authenticate_and_burn`], also returning the replay marker it burned — `keccak256(signature)`,
/// which `placeOrderSigned`, `placeOrderWithTpslSigned` and `placeAlgoOrderSigned` take as the new
/// order's id, so the signature is hashed once.
#[allow(clippy::too_many_arguments)]
pub(crate) fn authenticate_and_burn_hashed<H: PerpHost>(
    context: &mut H,
    sel: &str,
    account: Address,
    key_id: u8,
    timestamp: u64,
    recv_window: u64,
    msg: &[u8],
    signature: &[u8],
) -> Result<(ApiKey, [u8; 32]), PerpError> {
    let api_key = storage::load_api_key(context, account, key_id)?
        .ok_or_else(|| perp_err(format!("{sel}: no api key registered for account")))?;

    check_recv_window(context, timestamp, recv_window)
        .map_err(|e| perp_err(format!("{sel}: {e}")))?;

    check_api_key_expiry(context, &api_key).map_err(|e| perp_err(format!("{sel}: {e}")))?;

    verify_ed25519(&api_key.pubkey, msg, signature).map_err(|e| perp_err(format!("{sel}: {e}")))?;

    let sig_hash: [u8; 32] = keccak256(signature).0;
    if storage::is_signature_seen(context, &sig_hash)? {
        return Err(perp_err(format!(
            "{sel}: duplicate signature (already submitted)"
        )));
    }

    // ── last pre-write fault has passed; the first write happens here ──
    // Spent by SUBMISSION, not by success: see the function doc.
    storage::mark_signature_seen(context, &sig_hash, timestamp)?;
    gc_seen_buckets_best_effort(context)?;
    Ok((api_key, sig_hash))
}

// ── v46 D: the key's permission scope ─────────────────────────────────────────

/// The scope refusal of a signed call for a market outside its key's whitelist (v46 D,
/// `docs/perpdex-v46-spec.md` §5.7), after `<sel>: `. The order paths use the `placeOrder` /
/// `cancelOrder` texts whatever the selector ([`PLACE_KEY_MARKET_REJECT`],
/// [`CANCEL_KEY_MARKET_REJECT`]), so the batch table maps each to one reason.
pub(crate) const KEY_MARKET_NOT_PERMITTED: &str = "api key not permitted for this market";

/// The TRANSFER refusal of the two signed transfers (v46 D, spec Q59), after `<sel>: `.
pub(crate) const KEY_TRANSFER_NOT_PERMITTED: &str = "api key lacks the transfer permission";

/// A signed new order outside its key's whitelist — `placeOrderSigned`, a `batchPlaceOrdersSigned`
/// item (batch reason 39, `PlaceKeyMarketNotPermitted`), a `modifyOrdersSigned` new order.
pub(crate) const PLACE_KEY_MARKET_REJECT: &str =
    "placeOrder: api key not permitted for this market";

/// A signed book cancel whose TARGET is outside its key's whitelist — `cancelOrderSigned`, a
/// `batchCancelOrdersSigned` item (batch reason 5, `KeyMarketNotPermitted`), a
/// `modifyOrdersSigned` cancel.
pub(crate) const CANCEL_KEY_MARKET_REJECT: &str =
    "cancelOrder: api key not permitted for this market";

/// **The key's market scope** (v46 D, spec Q56–Q57): refuses with `<sel>: api key not permitted
/// for this market` unless `market_id` is in `key`'s whitelist (an empty whitelist admits every
/// market). `sel` is `placeOrder` / `cancelOrder` / `modifyOrder` on the order paths (one text per
/// path; the batch table maps the first two), the selector's own name elsewhere.
///
/// ⚠️ Called AFTER the signature burn, always (TS-3b): the scope is stored state that
/// re-registering the same `keyId` can WIDEN, so a refused signature left unspent could be relayed
/// and executed within its window once the slot was widened. A selector with a `marketId` argument
/// checks it FIRST after the burn, before its core's own refusals — `cancelAlgoOrderSigned`
/// included: its argument is authoritative because its core refuses a mismatch (D7). Pure: no read.
pub(crate) fn refuse_unless_key_permits_market(
    key: &ApiKey,
    market_id: u64,
    sel: &str,
) -> Result<(), PerpError> {
    if key.permits_market(market_id) {
        return Ok(());
    }
    Err(perp_err(format!("{sel}: {KEY_MARKET_NOT_PERMITTED}")))
}

/// **The TRANSFER bit** (v46 D, spec Q59): refuses with `<sel>: api key lacks the transfer
/// permission` unless `key` holds `API_KEY_PERM_TRANSFER`. The two signed transfers only, after
/// the burn like every scope refusal. Pure.
pub(crate) fn refuse_unless_key_permits_transfer(
    key: &ApiKey,
    sel: &str,
) -> Result<(), PerpError> {
    if key.permits_transfer() {
        return Ok(());
    }
    Err(perp_err(format!("{sel}: {KEY_TRANSFER_NOT_PERMITTED}")))
}

/// The market a signed BOOK cancel of `order_id` by `account` must be scoped to: `Some` iff the
/// order exists, is `account`'s and is not an untriggered conditional — the three refusals
/// `cancelOrder` decides first (`order not found`, `not owner`, `order not cancellable (…)`), which
/// therefore keep their own texts (reasons 1–3) over the scope's (spec Q57, D7). `None`: the core
/// refuses it itself. One write-free order read (cache-fill), which the core then re-reads from the
/// cache. For book cancels only: `cancelAlgoOrderSigned` is scoped by its `marketId` argument.
pub(crate) fn owned_book_order_market<H: PerpHost>(
    context: &mut H,
    account: Address,
    order_id: &[u8; 32],
) -> Result<Option<u64>, PerpError> {
    Ok(storage::load_order(context, order_id)?
        .filter(|o| o.owner == account.0 .0 && o.trigger_price == 0)
        .map(|o| o.market_id))
}

/// **The scope check of a signed book cancel** (spec Q57, §5.7): after the burn, the target's
/// market ([`owned_book_order_market`]) must be in `key`'s whitelist —
/// [`CANCEL_KEY_MARKET_REJECT`] (batch reason 5). A target the core refuses anyway (absent,
/// another account's, an untriggered conditional) passes here and gets the core's text. A key with
/// no whitelist covers every market, so it reads nothing.
pub(crate) fn refuse_unless_key_permits_book_cancel<H: PerpHost>(
    context: &mut H,
    key: &ApiKey,
    account: Address,
    order_id: &[u8; 32],
) -> Result<(), PerpError> {
    if key.markets.is_empty() {
        return Ok(());
    }
    match owned_book_order_market(context, account, order_id)? {
        Some(market_id) => refuse_unless_key_permits_market(key, market_id, "cancelOrder"),
        None => Ok(()),
    }
}

// ── ed25519 helpers ───────────────────────────────────────────────────────────

/// ⚠️ `verify_strict`, not `verify`, and the seen-signature replay guard DEPENDS on that.
///
/// Every signed entrypoint keys its replay marker on `keccak256(signature)` — the signature BYTES,
/// not the message. So the guard is only sound while an observed valid signature cannot be
/// transformed into a different signature that is also valid over the same message: a malleated
/// copy would hash differently, miss the seen marker, and (for `placeOrderSigned`) derive a fresh
/// orderId as well, walking straight past the guard.
///
/// `verify_strict` is what rules that out — it rejects non-canonical encodings and small-order
/// public keys. Downgrading it to `verify` would weaken the replay guards at a distance, from a
/// change site that looks unrelated to replay.
pub(crate) fn verify_ed25519(
    pubkey_bytes: &[u8; 32],
    message: &[u8],
    signature_bytes: &[u8],
) -> Result<(), &'static str> {
    let pubkey =
        VerifyingKey::from_bytes(pubkey_bytes).map_err(|_| "invalid ed25519 public key")?;
    let sig_arr: &[u8; 64] = signature_bytes
        .try_into()
        .map_err(|_| "signature must be 64 bytes")?;
    let signature = Signature::from_bytes(sig_arr);
    pubkey
        .verify_strict(message, &signature)
        .map_err(|_| "signature verification failed")
}

#[cfg(test)]
mod recv_window_tests {
    use super::check_recv_window;
    use crate::host::InMemoryHost;

    /// T2 (RV): a block timestamp within the skew allowance of `u64::MAX` neither panics (a debug
    /// build used to) nor refuses every timestamp (a release build used to: the bound wrapped to 2).
    #[test]
    fn the_future_skew_bound_saturates_at_the_top_of_the_clock() {
        let mut h = InMemoryHost::new(u64::MAX - 2);
        assert_eq!(check_recv_window(&mut h, u64::MAX, 5_000), Ok(()));
        assert_eq!(check_recv_window(&mut h, u64::MAX - 2, 5_000), Ok(()));
        assert_eq!(
            check_recv_window(&mut h, u64::MAX - 63, 5_000),
            Err("timestamp expired (outside recvWindow)"),
            "the window is still clamped to 60 s"
        );
        // An ordinary clock: the bound is unchanged.
        let mut h = InMemoryHost::new(1_000);
        assert_eq!(check_recv_window(&mut h, 1_005, 60), Ok(()));
        assert_eq!(check_recv_window(&mut h, 1_006, 60), Err("timestamp is in the future"));
    }
}
