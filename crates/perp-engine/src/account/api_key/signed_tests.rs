//! v46 A2 — `revokeApiKeySigned` (`docs/perpdex-v46-spec.md` §2.2, §5.2, §6.3, §7.2 A2): an API
//! key revokes ITSELF, through the shared signed preamble, with the direct call's write and event.

use super::*;
use crate::account::signing::{put, write_signed_header};
use crate::interface::IPerpDex::{
    cancelAllOrdersSignedCall, createSubAccountCall, getApiKeysCall, placeOrderSignedCall,
    revokeApiKeySignedCall, transferToPerpSignedCall, ApiKeyRevoked,
};
use crate::{run_perp_dex_call, types::Market};
use alloy_sol_types::SolEvent;
use context::{BlockEnv, CfgEnv, Context, ContextTr, Journal, JournalTr, TxEnv};
use database::InMemoryDB;
use ed25519_dalek::{Signer, SigningKey};
use primitives::{address, hardfork::SpecId, keccak256, U256};

const ALICE: Address = address!("1111111111111111111111111111111111111111");
const RELAYER: Address = address!("5555555555555555555555555555555555555555");
const MARKET_ID: u64 = 1;
/// The block clock, and the timestamp every signature carries.
const T: u64 = 1_000;
const RECV: u64 = 60;
const GAS: u64 = 10_000_000;

type TestCtx = Context<BlockEnv, TxEnv, CfgEnv, InMemoryDB, Journal<InMemoryDB>, ()>;

fn key(seed: u8) -> SigningKey {
    SigningKey::from_bytes(&[seed; 32])
}

/// A market, and ALICE's keys: slot 1 (seed 1) and slot 2 (seed 2), at block `T`.
fn world() -> TestCtx {
    crate::margin::margin_type::test_gate::isolated_by_default();
    let mut ctx: TestCtx = Context::new(InMemoryDB::default(), SpecId::CANCUN);
    for a in [crate::PERP_DEX_ADDRESS, ALICE, RELAYER] {
        JournalTr::load_account(ctx.journal_mut(), a).unwrap();
    }
    ctx.block.timestamp = U256::from(T);
    crate::tests::save_live_market(
        &mut ctx,
        &Market {
            market_id: MARKET_ID,
            base_decimals: 8,
            price_decimals: 9,
            tick_size: 1_000_000_000,
            step_size: 1_000_000,
            min_quantity: 1_000_000,
            max_quantity: 1_000_000_000,
            max_price: 100_000_000_000_000,
            price_update_interval: 15,
            status: 0,
            funding_interval: 0,
            interest_rate: 0,
            liquidation_fee_rate_bps: 0,
            price_band_bps: 0,
            mark_price: 100_000_000_000,
            tiers: crate::types::MarginTiers::default(),
            basis_mode: 0,
            deferred_work: 0,
            cumulative_funding_index: 0,
            maker_fee_ppm: 0,
            taker_fee_ppm: 0,
            min_notional: 0,
            mark_ts: 0,
        },
    )
    .unwrap();
    register(&mut ctx, ALICE, 1, 1, 0);
    register(&mut ctx, ALICE, 2, 2, 0);
    ctx
}

fn register(ctx: &mut TestCtx, user: Address, key_id: u8, seed: u8, expiry: u64) {
    let k = ApiKey::legacy(key(seed).verifying_key().to_bytes(), expiry);
    storage::save_api_key(ctx, user, key_id, k).unwrap();
}

fn sign(ctx: &TestCtx, sk: &SigningKey, prefix: &[u8], fields: &[&[u8]]) -> Bytes {
    let len = prefix.len() + 8 + fields.iter().map(|f| f.len()).sum::<usize>();
    let mut msg = vec![0u8; len];
    let mut c = write_signed_header(&mut msg, prefix, ctx.chain_id());
    for f in fields {
        c = put(&mut msg, c, f);
    }
    assert_eq!(c, msg.len());
    sk.sign(&msg).to_bytes().to_vec().into()
}

/// `account`'s key in slot `key_id`, signed by `sk`, revoking itself.
fn revoke(ctx: &TestCtx, sk: &SigningKey, account: Address, key_id: u8, ts: u64) -> Vec<u8> {
    let signature = sign(
        ctx,
        sk,
        b"perpdex_v1_key_revoke",
        &[account.as_slice(), &ts.to_be_bytes(), &RECV.to_be_bytes(), &[key_id]],
    );
    revokeApiKeySignedCall { account, timestamp: ts, recvWindow: RECV, keyId: key_id, signature }
        .abi_encode()
}

/// ALICE's signed cancel-all of the market, by slot `key_id`.
fn cancel_all(ctx: &TestCtx, sk: &SigningKey, key_id: u8) -> Vec<u8> {
    let signature = sign(
        ctx,
        sk,
        b"perpdex_v1_mass_cancel",
        &[
            ALICE.as_slice(),
            &MARKET_ID.to_be_bytes(),
            &T.to_be_bytes(),
            &RECV.to_be_bytes(),
            &[key_id],
        ],
    );
    cancelAllOrdersSignedCall {
        account: ALICE,
        marketId: MARKET_ID,
        timestamp: T,
        recvWindow: RECV,
        keyId: key_id,
        signature,
    }
    .abi_encode()
}

/// ALICE's signed spot → perp transfer of 1, by slot `key_id`.
fn to_perp(ctx: &TestCtx, sk: &SigningKey, key_id: u8) -> Vec<u8> {
    let amount = 1u64;
    let signature = sign(
        ctx,
        sk,
        b"perpdex_v1_xfer_to",
        &[
            ALICE.as_slice(),
            &amount.to_be_bytes(),
            &T.to_be_bytes(),
            &RECV.to_be_bytes(),
            &[key_id],
        ],
    );
    transferToPerpSignedCall {
        account: ALICE,
        amount,
        timestamp: T,
        recvWindow: RECV,
        keyId: key_id,
        signature,
    }
    .abi_encode()
}

/// ALICE's signed GTC bid of 1 at `price` on the market, by slot `key_id`.
fn place(ctx: &TestCtx, sk: &SigningKey, key_id: u8, price: u64) -> Vec<u8> {
    let (qty, client) = (1u64, [0u8; 16]);
    let signature = sign(
        ctx,
        sk,
        b"perpdex_v1_order",
        &[
            ALICE.as_slice(),
            &MARKET_ID.to_be_bytes(),
            &[0],
            &price.to_be_bytes(),
            &qty.to_be_bytes(),
            &[0, 0],
            &client,
            &T.to_be_bytes(),
            &RECV.to_be_bytes(),
            &[key_id, 0],
        ],
    );
    placeOrderSignedCall {
        account: ALICE,
        marketId: MARKET_ID,
        side: 0,
        price,
        quantity: qty,
        orderType: 0,
        tif: 0,
        clientOrderId: client.into(),
        timestamp: T,
        recvWindow: RECV,
        keyId: key_id,
        signature,
        flags: 0,
    }
    .abi_encode()
}

fn sig_hash_of(signature: &[u8]) -> [u8; 32] {
    keccak256(signature).0
}

fn revoke_hash(input: &[u8]) -> [u8; 32] {
    sig_hash_of(&revokeApiKeySignedCall::abi_decode(input).unwrap().signature)
}

/// `Ok(return)` or `Err(revert reason)`, and the call's logs.
fn send(ctx: &mut TestCtx, caller: Address, input: &[u8]) -> (Result<Bytes, String>, Vec<Log>) {
    let _ = JournalTr::take_logs(ctx.journal_mut());
    let out = run_perp_dex_call(input, GAS, caller, U256::ZERO, false, ctx)
        .expect("a call must succeed or revert cleanly, not hard-fail");
    let logs = JournalTr::take_logs(ctx.journal_mut());
    let res = if out.reverted {
        use alloy_sol_types::SolError as _;
        Err(alloy_sol_types::Revert::abi_decode(&out.bytes).unwrap().reason)
    } else {
        Ok(out.bytes)
    };
    (res, logs)
}

fn writes(ctx: &mut TestCtx) -> u64 {
    JournalTr::perp_write_count(ctx.journal_mut())
}

fn key_ids(ctx: &mut TestCtx, user: Address) -> Vec<u8> {
    let (ret, _) = send(ctx, RELAYER, &getApiKeysCall { user }.abi_encode());
    getApiKeysCall::abi_decode_returns(&ret.unwrap()).unwrap().keyIds
}

#[track_caller]
fn refused_clean(ctx: &mut TestCtx, input: &[u8], hash: [u8; 32], want: &str) {
    let w = writes(ctx);
    let (res, logs) = send(ctx, RELAYER, input);
    assert_eq!(res.unwrap_err(), want);
    assert_eq!(writes(ctx), w, "{want}: a write");
    assert!(logs.is_empty(), "{want}: a log");
    assert!(!storage::is_signature_seen(ctx, &hash).unwrap(), "{want}: burned");
}

/// **§7.2 A2 test 1.** Key 1 revokes itself, relayed by a stranger: its slot is empty, the id list
/// keeps only key 2, `ApiKeyRevoked(ALICE, 1)` is the one log. Key 1's other pending signatures (an
/// order, a cancel-all, a transfer) are then refused write-free at the key check, before anything
/// — their markers included — is written; key 2 still signs.
#[test]
fn a_key_revokes_itself_and_its_pending_signatures_die() {
    let mut ctx = world();
    let price = storage::load_mark_price(&mut ctx, MARKET_ID).unwrap() / 2;
    let pending_place = place(&ctx, &key(1), 1, price);
    let pending_cancel_all = cancel_all(&ctx, &key(1), 1);
    let pending_transfer = to_perp(&ctx, &key(1), 1);
    let input = revoke(&ctx, &key(1), ALICE, 1, T);

    let (res, logs) = send(&mut ctx, RELAYER, &input);
    assert_eq!(res.unwrap(), Bytes::new());
    assert_eq!(logs.len(), 1);
    let ev = ApiKeyRevoked::decode_raw_log(logs[0].data.topics(), &logs[0].data.data).unwrap();
    assert_eq!((ev.user, ev.keyId), (ALICE, 1));
    assert!(storage::load_api_key(&mut ctx, ALICE, 1).unwrap().is_none(), "slot 1 is empty");
    assert!(storage::load_api_key(&mut ctx, ALICE, 2).unwrap().is_some(), "slot 2 is not");
    assert_eq!(key_ids(&mut ctx, ALICE), vec![2]);
    assert!(storage::is_signature_seen(&mut ctx, &revoke_hash(&input)).unwrap(), "spent");

    let h = sig_hash_of(&placeOrderSignedCall::abi_decode(&pending_place).unwrap().signature);
    refused_clean(
        &mut ctx,
        &pending_place,
        h,
        "placeOrderSigned: no api key registered for account",
    );
    let h =
        sig_hash_of(&cancelAllOrdersSignedCall::abi_decode(&pending_cancel_all).unwrap().signature);
    refused_clean(
        &mut ctx,
        &pending_cancel_all,
        h,
        "cancelAllOrdersSigned: no api key registered for account",
    );
    let h =
        sig_hash_of(&transferToPerpSignedCall::abi_decode(&pending_transfer).unwrap().signature);
    refused_clean(
        &mut ctx,
        &pending_transfer,
        h,
        "transferToPerpSigned: no api key registered for account",
    );
    let alive = cancel_all(&ctx, &key(2), 2);
    let (res, _) = send(&mut ctx, RELAYER, &alive);
    assert!(res.is_ok(), "key 2 is alive: {res:?}");
}

/// **§7.2 A2 test 2.** There is no way to name ANOTHER key: the target is the slot that signed.
/// Key 1's signature sent as slot 2 (over a message naming slot 1, or naming slot 2) verifies
/// against slot 2's public key and fails — nothing written, both keys alive.
#[test]
fn a_key_cannot_revoke_another_key() {
    let mut ctx = world();
    // Signed by key 1 over a message naming slot 2.
    let input = revoke(&ctx, &key(1), ALICE, 2, T);
    let bad_signature = "revokeApiKeySigned: signature verification failed";
    refused_clean(&mut ctx, &input, revoke_hash(&input), bad_signature);
    // Key 1's own revoke (message naming slot 1) with the calldata's keyId rewritten to 2.
    let mut call = revokeApiKeySignedCall::abi_decode(&revoke(&ctx, &key(1), ALICE, 1, T)).unwrap();
    call.keyId = 2;
    let input = call.abi_encode();
    refused_clean(&mut ctx, &input, revoke_hash(&input), bad_signature);
    assert_eq!(key_ids(&mut ctx, ALICE), vec![1, 2]);
}

/// **§7.2 A2 test 3.** An EXPIRED key cannot revoke itself by signature (the shared preamble checks
/// the expiry before the signature): refused before the burn, nothing written — the wallet's
/// `revokeApiKey` removes it.
#[test]
fn an_expired_key_cannot_revoke_itself() {
    let mut ctx = world();
    register(&mut ctx, ALICE, 3, 3, T); // expired at the block (`block_ts >= expiry`)
    let input = revoke(&ctx, &key(3), ALICE, 3, T);
    refused_clean(&mut ctx, &input, revoke_hash(&input), "revokeApiKeySigned: api key has expired");
    assert_eq!(key_ids(&mut ctx, ALICE), vec![1, 2, 3]);
    // The window and the signature are checked too, all before the burn.
    let old = revoke(&ctx, &key(1), ALICE, 1, T - RECV - 1);
    refused_clean(
        &mut ctx,
        &old,
        revoke_hash(&old),
        "revokeApiKeySigned: timestamp expired (outside recvWindow)",
    );
    let ahead = revoke(&ctx, &key(1), ALICE, 1, T + 6);
    let ahead_text = "revokeApiKeySigned: timestamp is in the future";
    refused_clean(&mut ctx, &ahead, revoke_hash(&ahead), ahead_text);
    let none = revoke(&ctx, &key(9), ALICE, 9, T);
    let none_text = "revokeApiKeySigned: no api key registered for account";
    refused_clean(&mut ctx, &none, revoke_hash(&none), none_text);
}

/// **§7.2 A2 test 4.** A replay of a landed revoke is refused at the key check (the key is gone)
/// and writes nothing; once the same public key is re-registered in the slot, the same bytes are
/// a duplicate — the marker stayed. A sub-account's own key revokes itself with `account` = the
/// sub, leaving the master's keys alone.
#[test]
fn replays_are_refused_and_a_sub_revokes_its_own_key() {
    let mut ctx = world();
    let input = revoke(&ctx, &key(1), ALICE, 1, T);
    assert!(send(&mut ctx, RELAYER, &input).0.is_ok());
    let w = writes(&mut ctx);
    let (res, logs) = send(&mut ctx, RELAYER, &input);
    assert_eq!(res.unwrap_err(), "revokeApiKeySigned: no api key registered for account");
    assert_eq!(writes(&mut ctx), w);
    assert!(logs.is_empty());
    register(&mut ctx, ALICE, 1, 1, 0);
    let (res, _) = send(&mut ctx, RELAYER, &input);
    assert_eq!(res.unwrap_err(), "revokeApiKeySigned: duplicate signature (already submitted)");
    assert!(storage::load_api_key(&mut ctx, ALICE, 1).unwrap().is_some(), "not revoked again");

    let (ret, _) = send(&mut ctx, ALICE, &createSubAccountCall { name: "bot".into() }.abi_encode());
    let sub = createSubAccountCall::abi_decode_returns(&ret.unwrap()).unwrap();
    register(&mut ctx, sub, 1, 7, 0);
    let input = revoke(&ctx, &key(7), sub, 1, T);
    assert!(send(&mut ctx, RELAYER, &input).0.is_ok());
    assert!(key_ids(&mut ctx, sub).is_empty(), "the sub's key is gone");
    assert_eq!(key_ids(&mut ctx, ALICE), vec![1, 2], "the master's are not");
}

/// EOA-direct only, like every signed selector: from a contract frame the caller gate refuses it
/// before anything runs.
#[test]
fn a_contract_cannot_relay_a_revoke() {
    let mut ctx = world();
    let input = revoke(&ctx, &key(1), ALICE, 1, T);
    ctx.journal_mut().inner.depth = 2;
    ctx.journal_mut().set_precompile_call_target(Some(crate::PERP_DEX_ADDRESS));
    let gate = "perpdex: signed calls must be sent directly by an EOA";
    refused_clean(&mut ctx, &input, revoke_hash(&input), gate);
    ctx.journal_mut().set_precompile_call_target(None);
    ctx.journal_mut().inner.depth = 0;
    assert!(send(&mut ctx, RELAYER, &input).0.is_ok());
}

/// **§7.2 A2 test 5.** A RESTRICTED key (v46 D: no TRANSFER bit, a whitelist naming no market the
/// call could touch) still revokes itself — `revokeApiKeySigned` reads no scope (spec Q56).
#[test]
fn a_restricted_key_still_revokes_itself() {
    let mut ctx = world();
    let mut k = ApiKey::legacy(key(4).verifying_key().to_bytes(), 0);
    (k.permissions, k.markets) = (0, vec![MARKET_ID]);
    storage::save_api_key(&mut ctx, ALICE, 4, k).unwrap();
    // The same key is refused where its scope applies: the TRANSFER bit.
    let transfer = to_perp(&ctx, &key(4), 4);
    let (res, _) = send(&mut ctx, RELAYER, &transfer);
    assert_eq!(res.unwrap_err(), "transferToPerpSigned: api key lacks the transfer permission");
    let input = revoke(&ctx, &key(4), ALICE, 4, T);
    let (res, logs) = send(&mut ctx, RELAYER, &input);
    assert_eq!(res.unwrap(), Bytes::new());
    let ev = ApiKeyRevoked::decode_raw_log(logs[0].data.topics(), &logs[0].data.data).unwrap();
    assert_eq!((ev.user, ev.keyId), (ALICE, 4));
    assert_eq!(key_ids(&mut ctx, ALICE), vec![1, 2]);
}
