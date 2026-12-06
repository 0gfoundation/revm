//! The two-step admin transfer (`docs/perpdex-vault-custody-spec.md` O12, Q7, §3, §5, §8 "单元"):
//! `transferAdmin` nominates, `acceptAdmin` takes over, `getPendingAdmin` reads — through the call
//! shell on a real revm journal: every refusal with its exact text in its exact order, write-free;
//! re-nomination, the zero nomination as the cancel, self-nomination; the LOAD-BEARING order of
//! `acceptAdmin`'s checks (a zero caller with nothing nominated never becomes the admin); the
//! powers staying with the current admin until the accept; a contract (multisig) nominee; and that
//! no call ever writes sticky.

use alloy_sol_types::{SolCall, SolEvent};
use context::{BlockEnv, CfgEnv, Context, ContextTr, Journal, JournalTr, TxEnv};
use database::InMemoryDB;
use primitives::{address, hardfork::SpecId, Address, Log, U256};

use crate::{
    interface::IPerpDex::{
        acceptAdminCall, getAdminCall, getPendingAdminCall, initAdminCall,
        setGuardianAddressCall, transferAdminCall, AdminInitialized, AdminTransferStarted,
        AdminTransferred,
    },
    run_perp_dex_call, storage,
    tests::test_vault::reason,
    PerpOutput, PERP_DEX_ADDRESS,
};

type TestCtx = Context<BlockEnv, TxEnv, CfgEnv, InMemoryDB, Journal<InMemoryDB>, ()>;

const ADMIN: Address = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
const NOMINEE: Address = address!("6666666666666666666666666666666666666666");
const OTHER: Address = address!("7777777777777777777777777777777777777777");
const STRANGER: Address = address!("2222222222222222222222222222222222222222");
const GAS: u64 = 1_000_000;

const E_NO_PENDING: &str = "acceptAdmin: no admin transfer pending";
const E_NOT_PENDING: &str = "acceptAdmin: caller is not the pending admin";
const E_NOT_ADMIN: &str = "transferAdmin: caller is not admin";

/// A chain with no admin.
fn bare() -> TestCtx {
    let mut ctx: TestCtx = Context::new(InMemoryDB::default(), SpecId::CANCUN);
    for a in [PERP_DEX_ADDRESS, ADMIN, NOMINEE, OTHER, STRANGER] {
        JournalTr::load_account(ctx.journal_mut(), a).unwrap();
    }
    ctx
}

/// [`bare`] with [`ADMIN`] initialised (through the real `initAdmin`).
fn ctx() -> TestCtx {
    let mut ctx = bare();
    ok(&mut ctx, STRANGER, &initAdminCall { admin: ADMIN }.abi_encode());
    ctx
}

fn call(ctx: &mut TestCtx, caller: Address, input: &[u8]) -> PerpOutput {
    run_perp_dex_call(input, GAS, caller, U256::ZERO, false, ctx).expect("no hard failure")
}

/// A call that must succeed; returns its output and logs. None of these calls writes sticky.
fn ok(ctx: &mut TestCtx, caller: Address, input: &[u8]) -> (PerpOutput, Vec<Log>) {
    let _ = JournalTr::take_logs(ctx.journal_mut());
    let sticky = JournalTr::perp_sticky_write_count(ctx.journal_ref());
    let out = call(ctx, caller, input);
    assert!(!out.reverted, "unexpected revert: {}", reason(&out));
    assert!(out.bytes.is_empty());
    assert_eq!(JournalTr::perp_sticky_write_count(ctx.journal_ref()), sticky, "a sticky write");
    (out, JournalTr::take_logs(ctx.journal_mut()))
}

/// A call refused with exactly `want`, writing and logging nothing, the admin and the nomination
/// unchanged.
fn refused(ctx: &mut TestCtx, caller: Address, input: &[u8], want: &str) {
    let _ = JournalTr::take_logs(ctx.journal_mut());
    let writes = JournalTr::perp_write_count(ctx.journal_ref());
    let before = (admin(ctx), pending(ctx));
    let out = call(ctx, caller, input);
    assert!(out.reverted, "expected `{want}`, the call succeeded");
    assert_eq!(reason(&out), want);
    assert_eq!(JournalTr::perp_write_count(ctx.journal_ref()), writes, "[{want}] wrote");
    assert!(JournalTr::take_logs(ctx.journal_mut()).is_empty(), "[{want}] logged");
    assert_eq!((admin(ctx), pending(ctx)), before, "[{want}] moved the roles");
}

fn nominate(who: Address) -> Vec<u8> {
    transferAdminCall { newAdmin: who }.abi_encode()
}

fn accept() -> Vec<u8> {
    acceptAdminCall {}.abi_encode()
}

/// `getAdmin`, statically, from the zero address.
fn admin(ctx: &mut TestCtx) -> Address {
    let input = getAdminCall {}.abi_encode();
    let out = run_perp_dex_call(&input, GAS, Address::ZERO, U256::ZERO, true, ctx).unwrap();
    assert!(!out.reverted);
    getAdminCall::abi_decode_returns(&out.bytes).unwrap()
}

/// `getPendingAdmin`, statically, from the zero address — cross-checked against the store.
fn pending(ctx: &mut TestCtx) -> Address {
    let input = getPendingAdminCall {}.abi_encode();
    let out = run_perp_dex_call(&input, GAS, Address::ZERO, U256::ZERO, true, ctx).unwrap();
    assert!(!out.reverted, "{}", reason(&out));
    assert_eq!(out.gas_used, 5_000);
    let got = getPendingAdminCall::abi_decode_returns(&out.bytes).unwrap();
    assert_eq!(got, storage::load_pending_admin(ctx).unwrap());
    got
}

/// `(currentAdmin, pendingAdmin)` of one `AdminTransferStarted`.
fn started(log: &Log) -> (Address, Address) {
    assert_eq!(log.address, PERP_DEX_ADDRESS);
    let e = AdminTransferStarted::decode_raw_log(log.data.topics(), &log.data.data).unwrap();
    (e.currentAdmin, e.pendingAdmin)
}

/// `(previousAdmin, newAdmin)` of one `AdminTransferred`.
fn transferred(log: &Log) -> (Address, Address) {
    assert_eq!(log.address, PERP_DEX_ADDRESS);
    let e = AdminTransferred::decode_raw_log(log.data.topics(), &log.data.data).unwrap();
    (e.previousAdmin, e.newAdmin)
}

/// An admin-only call that succeeds for the admin and is refused for anyone else.
fn set_guardian(who: Address) -> Vec<u8> {
    setGuardianAddressCall { guardian: who }.abi_encode()
}

// ── transferAdmin: the nomination ────────────────────────────────────────────────────────────

/// The admin nominates; nothing else moves. The admin keeps every power, the nominee has none, the
/// nomination is stored under its own key (`admn` untouched), and `AdminTransferStarted` says so.
/// The nominee then accepts: `AdminTransferred`, the role moves, the nomination clears.
#[test]
fn the_admin_nominates_and_the_nominee_accepts() {
    let mut ctx = ctx();
    assert_eq!(pending(&mut ctx), Address::ZERO, "nothing nominated");
    let admn = storage::load_blob(&mut ctx, perp_core::keys::admin_key()).unwrap();
    let (out, logs) = ok(&mut ctx, ADMIN, &nominate(NOMINEE));
    assert_eq!(out.gas_used, 30_000);
    assert_eq!(logs.len(), 1);
    assert_eq!(started(&logs[0]), (ADMIN, NOMINEE));
    assert_eq!((admin(&mut ctx), pending(&mut ctx)), (ADMIN, NOMINEE));
    assert_eq!(storage::load_blob(&mut ctx, perp_core::keys::admin_key()).unwrap(), admn);
    assert!(!perp_core::keys::is_replay_guard_key(&perp_core::keys::pending_admin_key()));

    // Until the accept: the admin acts, the nominee cannot.
    ok(&mut ctx, ADMIN, &set_guardian(OTHER));
    refused(&mut ctx, NOMINEE, &set_guardian(NOMINEE), "not authorised: caller is not admin");
    refused(&mut ctx, NOMINEE, &nominate(NOMINEE), E_NOT_ADMIN);

    let (out, logs) = ok(&mut ctx, NOMINEE, &accept());
    assert_eq!(out.gas_used, 30_000);
    assert_eq!(logs.len(), 1);
    assert_eq!(transferred(&logs[0]), (ADMIN, NOMINEE));
    assert_eq!((admin(&mut ctx), pending(&mut ctx)), (NOMINEE, Address::ZERO));
    let padm = storage::load_blob(&mut ctx, perp_core::keys::pending_admin_key()).unwrap();
    assert!(padm.is_empty(), "the nomination key is absent again");

    // After: the roles swapped.
    refused(&mut ctx, ADMIN, &set_guardian(ADMIN), "not authorised: caller is not admin");
    refused(&mut ctx, ADMIN, &nominate(ADMIN), E_NOT_ADMIN);
    ok(&mut ctx, NOMINEE, &set_guardian(STRANGER));
    // A second accept finds nothing.
    refused(&mut ctx, NOMINEE, &accept(), E_NO_PENDING);
}

/// Q7: a new nomination replaces the old one; nominating zero cancels it (`AdminTransferStarted(
/// admin, 0)`, the key deleted). The replaced and the cancelled nominee can no longer accept.
#[test]
fn a_renomination_replaces_and_a_zero_nomination_cancels() {
    let mut ctx = ctx();
    ok(&mut ctx, ADMIN, &nominate(NOMINEE));
    let (_, logs) = ok(&mut ctx, ADMIN, &nominate(OTHER));
    assert_eq!(started(&logs[0]), (ADMIN, OTHER));
    assert_eq!(pending(&mut ctx), OTHER);
    refused(&mut ctx, NOMINEE, &accept(), E_NOT_PENDING);

    let (_, logs) = ok(&mut ctx, ADMIN, &nominate(Address::ZERO));
    assert_eq!(logs.len(), 1);
    assert_eq!(started(&logs[0]), (ADMIN, Address::ZERO));
    assert_eq!(pending(&mut ctx), Address::ZERO);
    let padm = storage::load_blob(&mut ctx, perp_core::keys::pending_admin_key()).unwrap();
    assert!(padm.is_empty(), "a zero nomination deletes the key");
    for caller in [OTHER, NOMINEE, Address::ZERO] {
        refused(&mut ctx, caller, &accept(), E_NO_PENDING);
    }
    // A zero nomination with nothing nominated is accepted too (and still announced).
    let (_, logs) = ok(&mut ctx, ADMIN, &nominate(Address::ZERO));
    assert_eq!(started(&logs[0]), (ADMIN, Address::ZERO));
    assert_eq!(admin(&mut ctx), ADMIN);
}

/// calldata → an admin exists → the caller is the admin (the texts kept from the one-step
/// transfer; `new admin cannot be zero address` is gone).
#[test]
fn a_nomination_refuses_in_the_spec_order() {
    let mut no_admin = bare();
    let sel = transferAdminCall::SELECTOR.to_vec();
    refused(&mut no_admin, ADMIN, &sel, "transferAdmin: invalid calldata");
    let uninit = "transferAdmin: admin not yet initialised";
    for caller in [ADMIN, Address::ZERO, STRANGER] {
        refused(&mut no_admin, caller, &nominate(NOMINEE), uninit);
    }
    let mut ctx = ctx();
    refused(&mut ctx, STRANGER, &sel, "transferAdmin: invalid calldata");
    for caller in [STRANGER, NOMINEE, Address::ZERO, PERP_DEX_ADDRESS] {
        refused(&mut ctx, caller, &nominate(caller), E_NOT_ADMIN);
    }
    assert_eq!(pending(&mut ctx), Address::ZERO);
}

/// Q7: nominating oneself is allowed and harmless — accepting it announces `AdminTransferred(A, A)`
/// and changes nothing. A nominee that can never call (this precompile) is not refused either: the
/// admin simply stays in place.
#[test]
fn a_self_nomination_and_an_unreachable_nominee_are_harmless() {
    let mut ctx = ctx();
    let (_, logs) = ok(&mut ctx, ADMIN, &nominate(ADMIN));
    assert_eq!(started(&logs[0]), (ADMIN, ADMIN));
    let (_, logs) = ok(&mut ctx, ADMIN, &accept());
    assert_eq!(transferred(&logs[0]), (ADMIN, ADMIN));
    assert_eq!((admin(&mut ctx), pending(&mut ctx)), (ADMIN, Address::ZERO));

    ok(&mut ctx, ADMIN, &nominate(PERP_DEX_ADDRESS));
    assert_eq!(pending(&mut ctx), PERP_DEX_ADDRESS);
    refused(&mut ctx, ADMIN, &accept(), E_NOT_PENDING);
    ok(&mut ctx, ADMIN, &set_guardian(OTHER));
    ok(&mut ctx, ADMIN, &nominate(NOMINEE));
    ok(&mut ctx, NOMINEE, &accept());
    assert_eq!(admin(&mut ctx), NOMINEE);
}

// ── acceptAdmin: the load-bearing order ──────────────────────────────────────────────────────

/// Q7: "is anyone nominated" is checked BEFORE "is it the caller". With nothing nominated, a zero
/// caller (an `eth_call` without `from`) gets `no admin transfer pending` and the admin stays —
/// the other order would match zero == zero and hand the role to the zero address, reopening
/// `initAdmin` to whoever calls first. With a nomination, every other caller is the second text.
#[test]
fn accept_admin_checks_the_nomination_before_the_caller() {
    let mut ctx = ctx();
    for caller in [Address::ZERO, STRANGER, ADMIN, NOMINEE] {
        refused(&mut ctx, caller, &accept(), E_NO_PENDING);
    }
    assert_eq!(admin(&mut ctx), ADMIN);
    ok(&mut ctx, ADMIN, &nominate(NOMINEE));
    for caller in [Address::ZERO, STRANGER, ADMIN, OTHER] {
        refused(&mut ctx, caller, &accept(), E_NOT_PENDING);
    }
    assert_eq!((admin(&mut ctx), pending(&mut ctx)), (ADMIN, NOMINEE));
}

/// Before `initAdmin` there is no admin and no nomination: a zero-caller `acceptAdmin` is refused
/// (`no admin transfer pending`), the admin stays zero, and `initAdmin` still works afterwards.
#[test]
fn a_zero_caller_accept_before_init_admin_changes_nothing() {
    let mut ctx = bare();
    for caller in [Address::ZERO, ADMIN, STRANGER] {
        refused(&mut ctx, caller, &accept(), E_NO_PENDING);
    }
    assert_eq!(admin(&mut ctx), Address::ZERO);
    assert_eq!(storage::load_admin(&mut ctx).unwrap(), Address::ZERO);
    let (_, logs) = ok(&mut ctx, STRANGER, &initAdminCall { admin: ADMIN }.abi_encode());
    let e = AdminInitialized::decode_raw_log(logs[0].data.topics(), &logs[0].data.data).unwrap();
    assert_eq!(e.admin, ADMIN);
    assert_eq!(admin(&mut ctx), ADMIN);
}

/// A contract nominee (the multisig policy, O6) accepts with a plain CALL from its own frame; a
/// DELEGATECALL / CALLCODE into the engine is refused before any write.
#[test]
fn a_contract_nominee_accepts_with_call() {
    let mut ctx = ctx();
    ok(&mut ctx, ADMIN, &nominate(NOMINEE));
    // (The views `refused` reads with are themselves gated at this depth: check by hand.)
    ctx.journal_mut().inner.depth = 2;
    ctx.journal_mut().set_precompile_call_target(Some(NOMINEE));
    let writes = JournalTr::perp_write_count(ctx.journal_ref());
    let out = call(&mut ctx, NOMINEE, &accept());
    assert!(out.reverted);
    assert_eq!(reason(&out), "perpdex: DELEGATECALL and CALLCODE are not allowed");
    assert_eq!(JournalTr::perp_write_count(ctx.journal_ref()), writes, "a refusal wrote");
    ctx.journal_mut().set_precompile_call_target(Some(PERP_DEX_ADDRESS));
    ok(&mut ctx, NOMINEE, &accept());
    ctx.journal_mut().set_precompile_call_target(None);
    ctx.journal_mut().inner.depth = 0;
    assert_eq!((admin(&mut ctx), pending(&mut ctx)), (NOMINEE, Address::ZERO));
}
