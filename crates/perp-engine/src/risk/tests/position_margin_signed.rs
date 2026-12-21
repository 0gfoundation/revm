//! v46 A1 — `addPositionMarginSigned` / `removePositionMarginSigned` (`docs/perpdex-v46-spec.md`
//! §2.1, §5.1, §6.1–§6.2, §7.2 A1).
//!
//! The signed twins run the direct calls' cores behind the shared signed preamble, so the pinned
//! property is PARITY: for every outcome of the direct call — accepted, each cap refusal, `-4049`,
//! no position, amount 0, unknown market, halted — the signed call (relayed by a stranger) writes
//! exactly what the direct call writes, logs exactly what it logs and answers the same text, plus
//! its own replay burn and nothing else. Then the replay rules every signed selector follows:
//! spent by submission (every post-burn refusal), nothing written by a pre-burn refusal, the two
//! directions' prefixes kept apart, EOA-direct only, refused through `asSubAccount`, and a sub's
//! own key signing for the sub.

use super::*;
use crate::account::signing::{put, write_signed_header};
use crate::interface::IPerpDex::{
    addPositionMarginSignedCall, asSubAccountCall, createSubAccountCall,
    removePositionMarginSignedCall,
};
use crate::types::{ApiKey, MarginType};
use ed25519_dalek::{Signer, SigningKey};
use primitives::{keccak256, Bytes, Log, B256};
use std::collections::BTreeMap;

/// The block clock, and the timestamp every signature carries.
const T: u64 = 1_000;
const RECV: u64 = 60;
const GAS: u64 = 10_000_000;
/// The relayer of every signed call: holds no role and no state.
const RELAYER: Address = address!("5555555555555555555555555555555555555555");
const KEY_SEED: [u8; 32] = [0x46; 32];

fn sk() -> SigningKey {
    SigningKey::from_bytes(&KEY_SEED)
}

/// The risk suite's market and ALICE's $50 wallet, at block `T`, with ALICE's key in slot 0.
fn world() -> TestCtx {
    let mut ctx = make_ctx();
    ctx.block.timestamp = U256::from(T);
    JournalTr::load_account(ctx.journal_mut(), RELAYER).unwrap();
    setup_market(&mut ctx);
    register(&mut ctx, ALICE, 0, 0);
    ctx
}

fn register(ctx: &mut TestCtx, user: Address, key_id: u8, expiry: u64) {
    let key = ApiKey { pubkey: sk().verifying_key().to_bytes(), expiry };
    storage::save_api_key(ctx, user, key_id, key).unwrap();
}

/// The signed message of either twin, with every field explicit.
#[allow(clippy::too_many_arguments)]
fn signed_input_full(
    prefix: &[u8],
    add: bool,
    account: Address,
    market_id: u64,
    amount: u64,
    timestamp: u64,
    key_id: u8,
    chain_id: u64,
) -> Vec<u8> {
    let mut msg = vec![0u8; prefix.len() + 8 + 20 + 8 + 8 + 8 + 8 + 1];
    let mut c = write_signed_header(&mut msg, prefix, chain_id);
    c = put(&mut msg, c, account.as_slice());
    c = put(&mut msg, c, &market_id.to_be_bytes());
    c = put(&mut msg, c, &amount.to_be_bytes());
    c = put(&mut msg, c, &timestamp.to_be_bytes());
    c = put(&mut msg, c, &RECV.to_be_bytes());
    c = put(&mut msg, c, &[key_id]);
    assert_eq!(c, msg.len());
    let signature: Bytes = sk().sign(&msg).to_bytes().to_vec().into();
    if add {
        addPositionMarginSignedCall {
            account,
            marketId: market_id,
            amount,
            timestamp,
            recvWindow: RECV,
            keyId: key_id,
            signature,
        }
        .abi_encode()
    } else {
        removePositionMarginSignedCall {
            account,
            marketId: market_id,
            amount,
            timestamp,
            recvWindow: RECV,
            keyId: key_id,
            signature,
        }
        .abi_encode()
    }
}

fn prefix(add: bool) -> &'static [u8] {
    if add {
        b"perpdex_v1_margin_add"
    } else {
        b"perpdex_v1_margin_remove"
    }
}

/// ALICE's well-formed signed add (`add`) or remove of `amount` on `market_id`, at block `T`.
fn signed_input(ctx: &TestCtx, add: bool, market_id: u64, amount: u64) -> Vec<u8> {
    let chain = ctx.chain_id();
    signed_input_full(prefix(add), add, ALICE, market_id, amount, T, 0, chain)
}

fn direct_input(add: bool, market_id: u64, amount: u64) -> Vec<u8> {
    if add {
        addPositionMarginCall { marketId: market_id, amount }.abi_encode()
    } else {
        removePositionMarginCall { marketId: market_id, amount }.abi_encode()
    }
}

/// The `keccak256(signature)` a signed call's replay marker is keyed on.
fn sig_hash(input: &[u8]) -> [u8; 32] {
    let sig = if input[..4] == addPositionMarginSignedCall::SELECTOR {
        addPositionMarginSignedCall::abi_decode(input).unwrap().signature
    } else {
        removePositionMarginSignedCall::abi_decode(input).unwrap().signature
    };
    keccak256(sig.as_ref()).0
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

/// The replay guard's namespaces: the markers (`seen`) and the seen log (`snlm`, `snlp`).
fn is_replay_guard_key(k: &B256) -> bool {
    [b"seen", b"snlm", b"snlp"].iter().any(|p| k.0[..4] == p[..])
}

/// The block's net perp delta so far, by key, WITHOUT the replay guard's keys.
fn delta_without_burn(ctx: &TestCtx) -> BTreeMap<B256, Vec<u8>> {
    ctx.journal_ref()
        .inner
        .clone()
        .take_perp_delta()
        .into_iter()
        .filter(|(k, _)| !is_replay_guard_key(k))
        .map(|(k, e)| (k, e.bytes))
        .collect()
}

/// The full net perp delta so far, by key.
fn full_delta(ctx: &TestCtx) -> BTreeMap<B256, Vec<u8>> {
    ctx.journal_ref()
        .inner
        .clone()
        .take_perp_delta()
        .into_iter()
        .map(|(k, e)| (k, e.bytes))
        .collect()
}

fn halt_market(ctx: &mut TestCtx) {
    let mut m = storage::load_market(ctx, MARKET_ID).unwrap().unwrap();
    m.status = crate::types::TRADING_STATUS_HALTED;
    storage::save_market(ctx, &m).unwrap();
}

/// ALICE flat, but CROSSED: `-4049` comes before the position check.
fn crossed_flat(ctx: &mut TestCtx) {
    let mut p = storage::load_position(ctx, ALICE, MARKET_ID).unwrap();
    p.margin_type = MarginType::Crossed as u8;
    storage::save_position_margin_type_only(ctx, ALICE, MARKET_ID, p).unwrap();
}

/// ALICE: an isolated long of `QTY` entered at $100 with `margin` in its silo and `leverage`.
fn long(ctx: &mut TestCtx, margin: i64, leverage: u64) {
    seed_position_account(ctx, ALICE, QTY, -ENTRY_VALUE, margin, leverage, USER_WALLET as i64);
}

/// One row of the parity grid: an arrangement, the call, and what the DIRECT call answers.
struct Case {
    name: &'static str,
    arrange: fn(&mut TestCtx),
    add: bool,
    market_id: u64,
    amount: u64,
    /// `None`: accepted. `Some(text)`: refused with exactly that text.
    want: Option<&'static str>,
}

fn cases() -> Vec<Case> {
    let case = |name, arrange, add, market_id, amount, want| Case {
        name,
        arrange,
        add,
        market_id,
        amount,
        want,
    };
    vec![
        // ── add ──
        case("add accepted", |c| long(c, MARGIN, 5), true, MARKET_ID, 10_000_000, None),
        case(
            "add with funding pending (a charge settles first)",
            |c| {
                long(c, MARGIN, 5);
                set_funding_index(c, 300_000_000);
            },
            true,
            MARKET_ID,
            10_000_000,
            None,
        ),
        case(
            "add -4050",
            |c| long(c, MARGIN, 5),
            true,
            MARKET_ID,
            100_000_000,
            Some(super::ADD_MARGIN_CAP_REJECT),
        ),
        case(
            "add -4049 (CROSSED)",
            crossed_flat,
            true,
            MARKET_ID,
            1_000_000,
            Some(super::ADD_MARGIN_CROSSED_REJECT),
        ),
        case(
            "add, no position",
            |_| {},
            true,
            MARKET_ID,
            1_000_000,
            Some("addPositionMargin: no open position"),
        ),
        case(
            "add 0",
            |c| long(c, MARGIN, 5),
            true,
            MARKET_ID,
            0,
            Some("addPositionMargin: amount must be > 0"),
        ),
        case(
            "add, unknown market",
            |c| long(c, MARGIN, 5),
            true,
            99,
            1_000_000,
            Some("addPositionMargin: unknown market"),
        ),
        case(
            "add on a halted market (never refused)",
            |c| {
                long(c, MARGIN, 5);
                halt_market(c);
            },
            true,
            MARKET_ID,
            1_000_000,
            None,
        ),
        // ── remove ──
        case("remove accepted", |c| long(c, 2 * MARGIN, 5), false, MARKET_ID, 10_000_000, None),
        case(
            "remove with funding pending (a credit settles first)",
            |c| {
                long(c, 2 * MARGIN, 5);
                set_funding_index(c, -100_000_000);
            },
            false,
            MARKET_ID,
            10_000_000,
            None,
        ),
        case(
            "remove G1",
            |c| long(c, 2 * MARGIN, 5),
            false,
            MARKET_ID,
            500_000_000,
            Some(super::REMOVE_MARGIN_G1_REJECT),
        ),
        case(
            "remove G2 (in profit: the balance alone must cover maintenance)",
            |c| {
                long(c, 2 * MARGIN, 5);
                storage::save_mark_price(c, MARKET_ID, 13_000).unwrap();
            },
            false,
            MARKET_ID,
            200_000_000,
            Some(super::REMOVE_MARGIN_G2_REJECT),
        ),
        case(
            "remove G3",
            |c| long(c, MARGIN, 5),
            false,
            MARKET_ID,
            1_000_000,
            Some(super::REMOVE_MARGIN_G3_REJECT),
        ),
        case(
            "remove G4 (maintenance above the position's initial margin)",
            |c| {
                long(c, 2 * MARGIN, 10);
                storage::save_mark_price(c, MARKET_ID, 9_500).unwrap();
            },
            false,
            MARKET_ID,
            220_000_000,
            Some(super::REMOVE_MARGIN_G4_REJECT),
        ),
        case(
            "remove -4049 (CROSSED)",
            crossed_flat,
            false,
            MARKET_ID,
            1_000_000,
            Some(super::REMOVE_MARGIN_CROSSED_REJECT),
        ),
        case(
            "remove, no position",
            |_| {},
            false,
            MARKET_ID,
            1_000_000,
            Some("removePositionMargin: no open position"),
        ),
        case(
            "remove 0",
            |c| long(c, 2 * MARGIN, 5),
            false,
            MARKET_ID,
            0,
            Some("removePositionMargin: amount must be > 0"),
        ),
        case(
            "remove, unknown market",
            |c| long(c, 2 * MARGIN, 5),
            false,
            99,
            1_000_000,
            Some("removePositionMargin: unknown market"),
        ),
        case(
            "remove on a halted market",
            |c| {
                long(c, 2 * MARGIN, 5);
                halt_market(c);
            },
            false,
            MARKET_ID,
            1_000_000,
            Some("removePositionMargin: market halted"),
        ),
    ]
}

/// **§7.2 A1 tests 1 and 5: parity.** Two hosts, one arrangement, one call each: the direct call
/// by ALICE and the signed call relayed by a stranger write the same net delta (the signed one plus
/// its burn), log the same rows (a pending funding settle included) and answer the same text.
#[test]
fn the_signed_twins_write_log_and_answer_exactly_what_the_direct_calls_do() {
    for c in cases() {
        let mut direct = world();
        let mut signed = world();
        (c.arrange)(&mut direct);
        (c.arrange)(&mut signed);
        assert_eq!(full_delta(&direct), full_delta(&signed), "[{}] arrangement", c.name);

        let (d_res, d_logs) = send(&mut direct, ALICE, &direct_input(c.add, c.market_id, c.amount));
        let input = signed_input(&signed, c.add, c.market_id, c.amount);
        let (s_res, s_logs) = send(&mut signed, RELAYER, &input);

        match c.want {
            None => assert!(d_res.is_ok(), "[{}] direct: {:?}", c.name, d_res),
            Some(text) => assert_eq!(d_res.as_ref().unwrap_err(), text, "[{}] direct", c.name),
        }
        assert_eq!(d_res, s_res, "[{}] the answer", c.name);
        assert_eq!(d_logs, s_logs, "[{}] the logs", c.name);
        let (d_delta, s_delta) = (delta_without_burn(&direct), delta_without_burn(&signed));
        assert_eq!(d_delta, s_delta, "[{}] the delta", c.name);
        // The burn is the only extra, accepted or refused: the signature is spent either way.
        assert!(
            storage::is_signature_seen(&mut signed, &sig_hash(&input)).unwrap(),
            "[{}] the signature was not spent",
            c.name
        );
        let extra: Vec<B256> = full_delta(&signed)
            .into_keys()
            .filter(|k| !full_delta(&direct).contains_key(k))
            .collect();
        assert!(!extra.is_empty(), "[{}] no burn", c.name);
        assert!(extra.iter().all(is_replay_guard_key), "[{}] an extra key: {extra:?}", c.name);
    }
}

/// **§7.2 A1 test 2.** A refusal after the burn spends the signature (a resubmission is a
/// duplicate, even once the refusal would lift); a refusal BEFORE it — no key, outside the window,
/// an expired key, a bad signature — writes nothing at all.
#[test]
fn spent_by_submission_and_nothing_written_before_the_burn() {
    for add in [true, false] {
        let sel = if add { "addPositionMarginSigned" } else { "removePositionMarginSigned" };
        let dup = format!("{sel}: duplicate signature (already submitted)");

        // After the burn: ALICE has no position yet.
        let mut ctx = world();
        let input = signed_input(&ctx, add, MARKET_ID, 1_000_000);
        let (res, _) = send(&mut ctx, RELAYER, &input);
        assert!(res.unwrap_err().ends_with("no open position"), "{sel}");
        assert!(storage::is_signature_seen(&mut ctx, &sig_hash(&input)).unwrap(), "{sel}: burned");
        // The refusal lifts — the same bytes are still spent.
        long(&mut ctx, 2 * MARGIN, 5);
        let (res, logs) = send(&mut ctx, RELAYER, &input);
        assert_eq!(res.unwrap_err(), dup, "{sel}");
        assert!(logs.is_empty());

        // Before the burn: each refused write-clean, the marker untouched.
        let mut ctx = world();
        let chain = ctx.chain_id();
        let p = prefix(add);
        let refused_clean = |ctx: &mut TestCtx, input: Vec<u8>, want: String| {
            let w = writes(ctx);
            let (res, logs) = send(ctx, RELAYER, &input);
            assert_eq!(res.unwrap_err(), want);
            assert_eq!(writes(ctx), w, "{want}: a write");
            assert!(logs.is_empty(), "{want}: a log");
            assert!(!storage::is_signature_seen(ctx, &sig_hash(&input)).unwrap(), "{want}: burned");
        };
        let no_key = signed_input_full(p, add, ALICE, MARKET_ID, 1, T, 7, chain);
        refused_clean(&mut ctx, no_key, format!("{sel}: no api key registered for account"));
        let old = signed_input_full(p, add, ALICE, MARKET_ID, 1, T - RECV - 1, 0, chain);
        refused_clean(&mut ctx, old, format!("{sel}: timestamp expired (outside recvWindow)"));
        let future = signed_input_full(p, add, ALICE, MARKET_ID, 1, T + 6, 0, chain);
        refused_clean(&mut ctx, future, format!("{sel}: timestamp is in the future"));
        let foreign = signed_input_full(p, add, ALICE, MARKET_ID, 1, T, 0, chain + 1);
        refused_clean(&mut ctx, foreign, format!("{sel}: signature verification failed"));
        register(&mut ctx, ALICE, 3, T); // expired at the block (`block_ts >= expiry`)
        let expired = signed_input_full(p, add, ALICE, MARKET_ID, 1, T, 3, chain);
        refused_clean(&mut ctx, expired, format!("{sel}: api key has expired"));
    }
}

/// **§7.2 A1 test 3.** The two prefixes keep the directions apart: an add signature sent as a
/// remove (the same fields) fails verification, and the reverse — nothing written.
#[test]
fn an_add_signature_cannot_be_run_as_a_remove_and_the_reverse() {
    for add in [true, false] {
        let mut ctx = world();
        long(&mut ctx, 2 * MARGIN, 5);
        let chain = ctx.chain_id();
        // Signed under `add`'s prefix, sent to the OTHER selector.
        let swapped =
            signed_input_full(prefix(add), !add, ALICE, MARKET_ID, 1_000_000, T, 0, chain);
        let sel = if add { "removePositionMarginSigned" } else { "addPositionMarginSigned" };
        let w = writes(&mut ctx);
        let (res, logs) = send(&mut ctx, RELAYER, &swapped);
        assert_eq!(res.unwrap_err(), format!("{sel}: signature verification failed"));
        assert_eq!(writes(&mut ctx), w);
        assert!(logs.is_empty());
        assert_eq!(position(&mut ctx, ALICE).margin, 2 * MARGIN);
    }
}

/// **§7.2 A1 test 4.** EOA-direct only: from a contract frame the caller gate refuses before
/// anything runs (not even the burn). Through `asSubAccount` both are refused (every `*Signed`).
/// A sub's own key signs with `account` = the sub, and that works.
#[test]
fn eoa_direct_only_refused_through_as_sub_account_and_a_sub_signs_for_itself() {
    for add in [true, false] {
        let mut ctx = world();
        long(&mut ctx, 2 * MARGIN, 5);
        let input = signed_input(&ctx, add, MARKET_ID, 1_000_000);

        // From a contract frame.
        ctx.journal_mut().inner.depth = 2;
        ctx.journal_mut().set_precompile_call_target(Some(PERP_DEX_ADDRESS));
        let w = writes(&mut ctx);
        let (res, _) = send(&mut ctx, RELAYER, &input);
        assert_eq!(res.unwrap_err(), "perpdex: signed calls must be sent directly by an EOA");
        assert_eq!(writes(&mut ctx), w, "not even the burn");
        ctx.journal_mut().set_precompile_call_target(None);
        ctx.journal_mut().inner.depth = 0;

        // Through `asSubAccount` (ALICE's sub): the wrapper refuses every `*Signed`.
        let create = createSubAccountCall { name: "desk".into() }.abi_encode();
        let (ret, _) = send(&mut ctx, ALICE, &create);
        let sub = createSubAccountCall::abi_decode_returns(&ret.unwrap()).unwrap();
        let wrapped = asSubAccountCall { subAccount: sub, data: input.clone().into() }.abi_encode();
        let w = writes(&mut ctx);
        let (res, _) = send(&mut ctx, ALICE, &wrapped);
        let denied = "asSubAccount: inner selector is not allowed for a sub-account";
        assert_eq!(res.unwrap_err(), denied);
        assert_eq!(writes(&mut ctx), w);

        // The same payload relayed directly by an EOA goes through.
        let (res, _) = send(&mut ctx, RELAYER, &input);
        assert!(res.is_ok(), "{res:?}");

        // The sub's own key, `account` = the sub: its own position and wallet move.
        register(&mut ctx, sub, 0, 0);
        let mut acc = storage::load_account(&mut ctx, sub).unwrap();
        acc.credit_perp(USER_WALLET).unwrap();
        storage::save_account(&mut ctx, sub, acc, AccountUpdateReason::Adjustment).unwrap();
        let p = PerpPosition {
            amount: QTY,
            v_quote_balance: -ENTRY_VALUE,
            margin: 2 * MARGIN,
            leverage: 5,
            ..crate::margin::margin_type::never_set_position()
        };
        storage::save_position(&mut ctx, sub, MARKET_ID, &p, AccountUpdateReason::Adjustment)
            .unwrap();
        let chain = ctx.chain_id();
        let for_sub = signed_input_full(prefix(add), add, sub, MARKET_ID, 1_000_000, T, 0, chain);
        let alice_before = position(&mut ctx, ALICE).margin;
        let (res, _) = send(&mut ctx, RELAYER, &for_sub);
        assert!(res.is_ok(), "{res:?}");
        let moved = storage::load_position(&mut ctx, sub, MARKET_ID).unwrap().margin;
        let want = if add { 2 * MARGIN + 1_000_000 } else { 2 * MARGIN - 1_000_000 };
        assert_eq!(moved, want, "the sub's silo moved");
        assert_eq!(position(&mut ctx, ALICE).margin, alice_before, "ALICE's did not");
        assert_eq!(storage::load_account(&mut ctx, sub).unwrap().master, Some(ALICE));
    }
}
