//! API key management: register / revoke / query ed25519 signing keys.

use alloy_primitives::IntoLogData;
use alloy_sol_types::SolCall;
use crate::host::PerpHost;
use primitives::{Address, Bytes, FixedBytes, Log};

use crate::{
        errors::perp_err,
    interface::IPerpDex::{
        self, getApiKeyCall, getApiKeyReturn, getApiKeysCall, getApiKeysReturn,
        registerApiKeyCall, revokeApiKeyCall, revokeApiKeySignedCall,
    },
    storage,
    types::ApiKey,
    PERP_DEX_ADDRESS,
    PerpError,
};

/// `registerApiKey(uint8 keyId, bytes32 pubkey, uint64 expiry)`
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

    storage::save_api_key(
        context,
        caller,
        args.keyId,
        ApiKey {
            pubkey,
            expiry: args.expiry,
        },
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
