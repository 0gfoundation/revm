//! API key management: register / revoke / query ed25519 signing keys.

use alloy_primitives::IntoLogData;
use alloy_sol_types::SolCall;
use crate::host::PerpHost;
use primitives::{Address, Bytes, FixedBytes, Log};

use crate::{
    batch::BatchArrayLayout,
        errors::perp_err,
    interface::IPerpDex::{
        self, getApiKeyCall, getApiKeyPermissionsCall, getApiKeyPermissionsReturn,
        getApiKeyReturn, getApiKeysCall, getApiKeysReturn, registerApiKeyCall,
        registerApiKeyWithPermissionsCall, revokeApiKeyCall, revokeApiKeySignedCall,
    },
    storage,
    types::{ApiKey, API_KEY_PERM_ALL, MAX_API_KEY_MARKETS},
    PERP_DEX_ADDRESS,
    PerpError,
};

/// Both registration selectors' expiry rule (v46 D, owner decision D2): a key that would be expired
/// on arrival is refused — `expiry != 0 && expiry <= block timestamp`, the very instant
/// [`crate::account::signing::check_api_key_expiry`] calls a key expired. `0` (never) passes.
fn refuse_expired_on_arrival<H: PerpHost>(
    context: &mut H,
    sel: &str,
    expiry: u64,
) -> Result<(), PerpError> {
    if expiry != 0 && expiry <= context.timestamp() {
        return Err(perp_err(format!("{sel}: expiry must be 0 or in the future")));
    }
    Ok(())
}

/// `registerApiKey(uint8 keyId, bytes32 pubkey, uint64 expiry)`
///
/// v46 D: refuses a past expiry ([`refuse_expired_on_arrival`]) and stores the LEGACY permission
/// scope ([`ApiKey::legacy`]: TRANSFER, every market) — which re-registering a restricted slot
/// through this selector WIDENS to. The event is unchanged: `ApiKeyRegistered` alone.
pub fn run_register_api_key<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = registerApiKeyCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("registerApiKey: invalid calldata"))?;

    let pubkey: [u8; 32] = args.pubkey.0;
    if pubkey == [0u8; 32] {
        return Err(perp_err("registerApiKey: pubkey cannot be zero"));
    }
    refuse_expired_on_arrival(context, "registerApiKey", args.expiry)?;

    storage::save_api_key(
        context,
        caller,
        args.keyId,
        ApiKey::legacy(pubkey, args.expiry),
    )?;

    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::ApiKeyRegistered {
            user: caller,
            keyId: args.keyId,
            pubkey: args.pubkey,
            expiry: args.expiry,
        }
        .to_log_data(),
    });

    Ok(Bytes::new())
}

/// Where `registerApiKeyWithPermissions`' `marketIds` lives, for the length pre-check (v46 D,
/// `docs/perpdex-v46-spec.md` Q52): five head words (`keyId`, `pubkey`, `expiry`, `permissions`,
/// the array's offset), so the array's head is word 4 and its canonical tail `5 × 32` = `0xa0`;
/// `uint64` elements are one word each.
const REGISTER_MARKETS_LAYOUT: BatchArrayLayout =
    BatchArrayLayout { head_word: 4, tail_offset: 0xa0, elem_size: 32 };

/// `registerApiKeyWithPermissions(uint8 keyId, bytes32 pubkey, uint64 expiry, uint8 permissions,
/// uint64[] marketIds)` — `registerApiKey` with a permission scope (v46 D, spec Q51–Q55, Q61).
///
/// Every check comes before the one write (validate-then-apply), in the spec's order:
///
/// 1. the `marketIds` length, BEFORE decoding ([`REGISTER_MARKETS_LAYOUT`], the batch selectors'
///    memory-DoS guard): a length word the calldata cannot back, or a non-canonical offset, is
///    `invalid calldata`; a well-formed length over [`MAX_API_KEY_MARKETS`] is `too many markets`.
///    The decoded length stays authoritative (step 6);
/// 2. the calldata;
/// 3. `pubkey cannot be zero`;
/// 4. `expiry must be 0 or in the future` ([`refuse_expired_on_arrival`]);
/// 5. `unknown permission bits` — any bit outside [`API_KEY_PERM_ALL`];
/// 6. `too many markets (max 30)`, on the decoded list;
/// 7. `duplicate marketId`;
/// 8. `unknown market` — each id loaded.
///
/// The whitelist is stored sorted ascending (membership is a binary search). The slot is
/// overwritten as `registerApiKey` overwrites it. Logs `ApiKeyRegistered`, then, at the next log
/// index, `ApiKeyPermissionsSet` with the stored scope (spec Q61: indexers pair the two by
/// adjacency). Allowed through `asSubAccount`, so a master can scope its sub's keys.
pub fn run_register_api_key_with_permissions<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    const SEL: &str = "registerApiKeyWithPermissions";
    // The pre-check's own refusal texts, not the batch helpers' (spec Q52, N3).
    let n = REGISTER_MARKETS_LAYOUT
        .checked_len(input_bytes)
        .map_err(|_| perp_err(format!("{SEL}: invalid calldata")))?;
    let too_many = || perp_err(format!("{SEL}: too many markets (max {MAX_API_KEY_MARKETS})"));
    if n > MAX_API_KEY_MARKETS {
        return Err(too_many());
    }
    let args = registerApiKeyWithPermissionsCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err(format!("{SEL}: invalid calldata")))?;

    let pubkey: [u8; 32] = args.pubkey.0;
    if pubkey == [0u8; 32] {
        return Err(perp_err(format!("{SEL}: pubkey cannot be zero")));
    }
    refuse_expired_on_arrival(context, SEL, args.expiry)?;
    if args.permissions & !API_KEY_PERM_ALL != 0 {
        return Err(perp_err(format!("{SEL}: unknown permission bits")));
    }
    let mut markets = args.marketIds;
    if markets.len() > MAX_API_KEY_MARKETS {
        return Err(too_many());
    }
    markets.sort_unstable();
    if markets.windows(2).any(|w| w[0] == w[1]) {
        return Err(perp_err(format!("{SEL}: duplicate marketId")));
    }
    for &market_id in &markets {
        if storage::load_market_ref(context, market_id)?.is_none() {
            return Err(perp_err(format!("{SEL}: unknown market")));
        }
    }

    // ── every check passed; the one write ──
    let key = ApiKey { pubkey, expiry: args.expiry, permissions: args.permissions, markets };
    let logged = (key.permissions, key.markets.clone());
    storage::save_api_key(context, caller, args.keyId, key)?;

    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::ApiKeyRegistered {
            user: caller,
            keyId: args.keyId,
            pubkey: args.pubkey,
            expiry: args.expiry,
        }
        .to_log_data(),
    });
    // Spec Q61: the NEXT log index, so an indexer pairs the two by adjacency.
    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::ApiKeyPermissionsSet {
            user: caller,
            keyId: args.keyId,
            permissions: logged.0,
            marketIds: logged.1,
        }
        .to_log_data(),
    });

    Ok(Bytes::new())
}

/// `revokeApiKey(uint8 keyId)`
pub fn run_revoke_api_key<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = revokeApiKeyCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("revokeApiKey: invalid calldata"))?;
    revoke_api_key_core(context, caller, args.keyId)
}

/// The body of `revokeApiKey` for `user`'s slot `key_id` — shared by the direct call (`user` = the
/// caller) and `revokeApiKeySigned` (`user` = the signed `account`, `key_id` = the key that
/// signed). Same write, same event.
pub(crate) fn revoke_api_key_core<H: PerpHost>(
    context: &mut H,
    user: Address,
    key_id: u8,
) -> Result<Bytes, PerpError> {
    storage::delete_api_key(context, user, key_id)?;

    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::ApiKeyRevoked {
            user,
            keyId: key_id,
        }
        .to_log_data(),
    });

    Ok(Bytes::new())
}

/// `revokeApiKeySigned(address account, uint64 timestamp, uint64 recvWindow, uint8 keyId,
/// bytes signature)` — an API key revokes ITSELF (v46 A2, `docs/perpdex-v46-spec.md` Q9–Q15).
///
/// The target is the key that signed, `(account, keyId)`: there is no target argument, so no key
/// can name another (Q11 — a leaked key must not be able to lock the owner out of its OTHER keys;
/// those go through the wallet's `revokeApiKey`, or each key's own signature). The shared signed
/// preamble ([`crate::account::signing::authenticate_and_burn`]) runs unchanged — so an EXPIRED key
/// cannot revoke itself by signature (it signs nothing; the wallet cleans it up) — then
/// [`revoke_api_key_core`]. There is no refusal after the burn: the key was just loaded. Every
/// other signature of that key not yet submitted is dead from the next call on: its preamble fails
/// at the key load, before any write.
///
/// Canonical message, fixed length, integers big-endian:
/// `"perpdex_v1_key_revoke"(21) || chainId(8) || account(20) || timestamp(8) || recvWindow(8)
///  || keyId(1)` — 66 bytes.
pub fn run_revoke_api_key_signed<H: PerpHost>(
    input_bytes: &[u8],
    context: &mut H,
) -> Result<Bytes, PerpError> {
    use crate::account::signing::{authenticate_and_burn, put, write_signed_header};
    let args = revokeApiKeySignedCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("revokeApiKeySigned: invalid calldata"))?;

    let mut msg = [0u8; 66];
    let mut c = write_signed_header(&mut msg, b"perpdex_v1_key_revoke", context.chain_id());
    c = put(&mut msg, c, args.account.as_slice());
    c = put(&mut msg, c, &args.timestamp.to_be_bytes());
    c = put(&mut msg, c, &args.recvWindow.to_be_bytes());
    c = put(&mut msg, c, &[args.keyId]);
    debug_assert_eq!(c, msg.len(), "revokeApiKeySigned message layout");

    authenticate_and_burn(
        context,
        "revokeApiKeySigned",
        args.account,
        args.keyId,
        args.timestamp,
        args.recvWindow,
        &msg,
        &args.signature,
    )?;
    // ── the signature is spent ──
    // No permission check, ever (v46 D, spec Q56): a key may always revoke itself.
    revoke_api_key_core(context, args.account, args.keyId)
}

/// `getApiKey(address user, uint8 keyId) returns (bytes32 pubkey, uint64 expiry)`
pub fn run_get_api_key<H: PerpHost>(
    input_bytes: &[u8],
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = getApiKeyCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("getApiKey: invalid calldata"))?;

    let (pubkey, expiry) = storage::load_api_key(context, args.user, args.keyId)?
        .map(|k| (FixedBytes(k.pubkey), k.expiry))
        .unwrap_or_default();

    Ok(Bytes::from(getApiKeyCall::abi_encode_returns(
        &getApiKeyReturn { pubkey, expiry },
    )))
}

/// `getApiKeyPermissions(address user, uint8 keyId) returns (bool registered, uint8 permissions,
/// uint64[] marketIds)` (v46 D, spec Q60) — the slot's scope; `(false, 0, [])` for an empty slot.
/// A legacy key reads `(true, 0x01, [])`.
pub fn run_get_api_key_permissions<H: PerpHost>(
    input_bytes: &[u8],
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = getApiKeyPermissionsCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("getApiKeyPermissions: invalid calldata"))?;

    let ret = match storage::load_api_key(context, args.user, args.keyId)? {
        Some(k) => getApiKeyPermissionsReturn {
            registered: true,
            permissions: k.permissions,
            marketIds: k.markets,
        },
        None => getApiKeyPermissionsReturn {
            registered: false,
            permissions: 0,
            marketIds: Vec::new(),
        },
    };
    Ok(Bytes::from(getApiKeyPermissionsCall::abi_encode_returns(&ret)))
}

/// `getApiKeys(address user) returns (uint8[] keyIds, bytes32[] pubkeys, uint64[] expiries)`
pub fn run_get_api_keys<H: PerpHost>(
    input_bytes: &[u8],
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = getApiKeysCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("getApiKeys: invalid calldata"))?;

    let ids = storage::load_api_key_ids(context, args.user)?;
    let mut pubkeys = Vec::with_capacity(ids.len());
    let mut expiries = Vec::with_capacity(ids.len());

    for &id in &ids {
        let (pk, exp) = storage::load_api_key(context, args.user, id)?
            .map(|k| (FixedBytes(k.pubkey), k.expiry))
            .unwrap_or_default();
        pubkeys.push(pk);
        expiries.push(exp);
    }

    Ok(Bytes::from(getApiKeysCall::abi_encode_returns(
        &getApiKeysReturn {
            keyIds: ids,
            pubkeys,
            expiries,
        },
    )))
}

#[cfg(test)]
mod signed_tests;
