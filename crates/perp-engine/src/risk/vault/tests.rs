//! The vault CHANGE (`docs/perpdex-vault-custody-spec.md` §3, §5, §8 "单元"): `proposeVaultChange`,
//! `cancelVaultChange`, `executeVaultChange`, `getPendingVaultChange` and the withdrawal pause's
//! auto-cancel, through the call shell on a real revm journal — every refusal with its exact text
//! in its exact order, write-free; the 72-hour edge to the second (eta − 1 refused, eta accepted)
//! and the 7-day expiry (eta + 7 d accepted, one second later refused); Q2's replace-and-restart;
//! Q10 (a paused proposal / execution is refused, pausing cancels, the global halt does not); Q16's
//! silent empty cancel; Q19 (an admin handover keeps a pending change); Q3's code re-read at
//! execution (defence in depth); the zero caller; the contract-caller gate; and that no call ever
//! writes sticky.

use alloy_sol_types::{SolCall, SolEvent};
use context::{BlockEnv, CfgEnv, Context, ContextTr, Journal, JournalTr, TxEnv};
use database::InMemoryDB;
use primitives::{address, hardfork::SpecId, Address, FixedBytes, Log, U256};

use crate::{
    interface::IPerpDex::{
        acceptAdminCall, cancelVaultChangeCall, executeVaultChangeCall,
        getPendingVaultChangeCall, initVaultCall, proposeVaultChangeCall, setFeeRecipientCall,
        setGlobalStatusCall,
        setGuardianAddressCall, setWithdrawalsPausedCall, transferAdminCall, VaultChangeCancelled,
        VaultChangeProposed, VaultChanged, WithdrawalsPausedChanged,
    },
    run_perp_dex_call, storage,
    tests::test_vault::{
        create_in_this_tx, deploy_test_vault_code, reason, vault_deposit_input,
        vault_withdraw_input, TEST_VAULT, TEST_VAULT_CODE,
    },
    types::{GlobalTradingState, PendingVaultChange, ADMIN_DELAY_EXPIRY_SECS, ADMIN_DELAY_SECS},
    PerpOutput, PERP_DEX_ADDRESS,
};

type TestCtx = Context<BlockEnv, TxEnv, CfgEnv, InMemoryDB, Journal<InMemoryDB>, ()>;

const ADMIN: Address = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
const GUARDIAN: Address = address!("9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a");
const ALICE: Address = address!("1111111111111111111111111111111111111111");
const STRANGER: Address = address!("2222222222222222222222222222222222222222");
/// An EOA with no code at all.
const EOA: Address = address!("3333333333333333333333333333333333333333");
/// An EOA carrying an EIP-7702 delegation designator to [`NEW_VAULT`]'s code.
const DELEGATED: Address = address!("4444444444444444444444444444444444444444");
/// A second admin, for the handover case (Q19).
const NEXT_ADMIN: Address = address!("6666666666666666666666666666666666666666");
/// The vault the tests propose and switch to.
const NEW_VAULT: Address = address!("5afe00000000000000000000000000000000beef");
/// Another deployed vault, for the replacing proposal.
const OTHER_VAULT: Address = address!("5afe00000000000000000000000000000000f00d");
const GAS: u64 = 1_000_000;
const USDC: u64 = 1_000_000;
/// The block clock at the start of every test.
const T0: u64 = 1_700_000_000;
/// The first second a change proposed at [`T0`] may execute.
const ETA: u64 = T0 + ADMIN_DELAY_SECS;
/// The last second it may execute.
const EXPIRY: u64 = ETA + ADMIN_DELAY_EXPIRY_SECS;

const E_NOT_ADMIN: &str = "not authorised: caller is not admin";
const E_NOT_ADMIN_OR_GUARDIAN: &str = "not authorised: caller is not admin or guardian";
const E_NO_ADMIN: &str = "not authorised: admin not initialised";
const E_NOT_VAULT: &str = "executeVaultChange: caller is not the current vault";
const E_EXEC_PAUSED: &str = "executeVaultChange: withdrawals are paused";
const E_NONE_PENDING: &str = "executeVaultChange: no vault change pending";
const E_TOO_EARLY: &str = "executeVaultChange: the 72-hour delay has not passed";
const E_EXPIRED: &str = "executeVaultChange: the vault change has expired";

fn deploy(ctx: &mut TestCtx, addr: Address, code: Vec<u8>) {
    let j = ctx.journal_mut();
    j.load_account(addr).unwrap();
    j.set_code(addr, state::Bytecode::new_raw(code.into()));
}

/// A chain with the admin and the guardian set, three contracts deployed (the test vault, the new
/// one, another), a 7702-delegated EOA, the clock at [`T0`] — and NO vault set.
fn ctx_without_vault() -> TestCtx {
    let mut ctx: TestCtx = Context::new(InMemoryDB::default(), SpecId::CANCUN);
    ctx.block.timestamp = U256::from(T0);
    for a in [PERP_DEX_ADDRESS, ADMIN, GUARDIAN, ALICE, STRANGER, EOA, NEXT_ADMIN] {
        JournalTr::load_account(ctx.journal_mut(), a).unwrap();
    }
    deploy_test_vault_code(&mut ctx);
    deploy(&mut ctx, NEW_VAULT, TEST_VAULT_CODE.to_vec());
    deploy(&mut ctx, OTHER_VAULT, TEST_VAULT_CODE.to_vec());
    // `0xef0100 ‖ NEW_VAULT`: the 23-byte designator a 7702 authorization leaves behind.
    let mut designator = vec![0xef, 0x01, 0x00];
    designator.extend_from_slice(NEW_VAULT.as_slice());
    deploy(&mut ctx, DELEGATED, designator);
    storage::save_admin(&mut ctx, ADMIN).unwrap();
    storage::save_guardian(&mut ctx, GUARDIAN).unwrap();
    let _ = JournalTr::take_logs(ctx.journal_mut());
    ctx
}

/// [`ctx_without_vault`] with the test vault set through the real `initVault`.
fn ctx() -> TestCtx {
    let mut ctx = ctx_without_vault();
    ok(&mut ctx, ADMIN, &initVaultCall { vault: TEST_VAULT }.abi_encode());
    ctx
}

/// [`ctx`] with a change to [`NEW_VAULT`] proposed at [`T0`].
fn ctx_proposed() -> TestCtx {
    let mut ctx = ctx();
    ok(&mut ctx, ADMIN, &propose(NEW_VAULT));
    ctx
}

fn at(ctx: &mut TestCtx, t: u64) {
    ctx.block.timestamp = U256::from(t);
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
    assert_eq!(JournalTr::perp_sticky_write_count(ctx.journal_ref()), sticky, "a sticky write");
    (out, JournalTr::take_logs(ctx.journal_mut()))
}

/// A call refused with exactly `want`, writing and logging nothing.
fn refused(ctx: &mut TestCtx, caller: Address, input: &[u8], want: &str) {
    let _ = JournalTr::take_logs(ctx.journal_mut());
    let writes = JournalTr::perp_write_count(ctx.journal_ref());
    let sticky = JournalTr::perp_sticky_write_count(ctx.journal_ref());
    let pending = storage::load_pending_vault_change(ctx).unwrap();
    let vault = storage::load_vault(ctx).unwrap();
    let out = call(ctx, caller, input);
    assert!(out.reverted, "expected `{want}`, the call succeeded");
    assert_eq!(reason(&out), want);
    assert_eq!(JournalTr::perp_write_count(ctx.journal_ref()), writes, "[{want}] wrote");
    assert_eq!(JournalTr::perp_sticky_write_count(ctx.journal_ref()), sticky, "[{want}] sticky");
    assert!(JournalTr::take_logs(ctx.journal_mut()).is_empty(), "[{want}] logged");
    assert_eq!(storage::load_pending_vault_change(ctx).unwrap(), pending, "[{want}] pending");
    assert_eq!(storage::load_vault(ctx).unwrap(), vault, "[{want}] vault");
}

fn propose(new_vault: Address) -> Vec<u8> {
    proposeVaultChangeCall { newVault: new_vault }.abi_encode()
}

fn cancel() -> Vec<u8> {
    cancelVaultChangeCall {}.abi_encode()
}

fn execute() -> Vec<u8> {
    executeVaultChangeCall {}.abi_encode()
}

fn pause(ctx: &mut TestCtx, by: Address, paused: bool) -> Vec<Log> {
    ok(ctx, by, &setWithdrawalsPausedCall { paused }.abi_encode()).1
}

/// `getPendingVaultChange`, statically, from the zero address (an `eth_call` without `from`).
fn pending_view(ctx: &mut TestCtx) -> (Address, u64, u64) {
    let input = getPendingVaultChangeCall {}.abi_encode();
    let out = run_perp_dex_call(&input, GAS, Address::ZERO, U256::ZERO, true, ctx).unwrap();
    assert!(!out.reverted, "{}", reason(&out));
    assert_eq!(out.gas_used, 5_000);
    let r = getPendingVaultChangeCall::abi_decode_returns(&out.bytes).unwrap();
    (r.newVault, r.executableAt, r.expiresAt)
}

fn pending(ctx: &mut TestCtx) -> Option<PendingVaultChange> {
    storage::load_pending_vault_change(ctx).unwrap()
}

fn vault(ctx: &mut TestCtx) -> Address {
    storage::load_vault(ctx).unwrap()
}

/// The events this file cares about, decoded, in order (every log is the precompile's).
#[derive(Debug, PartialEq)]
enum Ev {
    /// `(currentVault, newVault, executableAt, expiresAt)`
    Proposed(Address, Address, u64, u64),
    /// `(newVault, by)`
    Cancelled(Address, Address),
    /// `(previousVault, newVault)`
    Changed(Address, Address),
    /// `(paused, by)`
    Paused(bool, Address),
}

fn evs(logs: &[Log]) -> Vec<Ev> {
    logs.iter()
        .map(|l| {
            assert_eq!(l.address, PERP_DEX_ADDRESS);
            let (t, d) = (l.data.topics(), &l.data.data);
            if t[0] == VaultChangeProposed::SIGNATURE_HASH {
                let e = VaultChangeProposed::decode_raw_log(t, d).unwrap();
                Ev::Proposed(e.currentVault, e.newVault, e.executableAt, e.expiresAt)
            } else if t[0] == VaultChangeCancelled::SIGNATURE_HASH {
                let e = VaultChangeCancelled::decode_raw_log(t, d).unwrap();
                Ev::Cancelled(e.newVault, e.by)
            } else if t[0] == VaultChanged::SIGNATURE_HASH {
                let e = VaultChanged::decode_raw_log(t, d).unwrap();
                Ev::Changed(e.previousVault, e.newVault)
            } else if t[0] == WithdrawalsPausedChanged::SIGNATURE_HASH {
                let e = WithdrawalsPausedChanged::decode_raw_log(t, d).unwrap();
                Ev::Paused(e.paused, e.by)
            } else {
                panic!("unexpected event {}", t[0])
            }
        })
        .collect()
}

// ── proposeVaultChange ───────────────────────────────────────────────────────────────────────

/// A proposal records `{newVault, now + 72 h}` and announces the whole window; nothing switches
/// yet, and the getter reports it. Both keys are ordinary (non-sticky).
#[test]
fn a_proposal_records_the_change_and_announces_its_window() {
    let mut ctx = ctx();
    assert_eq!(pending_view(&mut ctx), (Address::ZERO, 0, 0), "nothing pending");
    let (out, logs) = ok(&mut ctx, ADMIN, &propose(NEW_VAULT));
    assert!(out.bytes.is_empty());
    assert_eq!(out.gas_used, 30_000);
    assert_eq!(evs(&logs), vec![Ev::Proposed(TEST_VAULT, NEW_VAULT, ETA, EXPIRY)]);
    let want = PendingVaultChange { new_vault: NEW_VAULT, executable_at: ETA };
    assert_eq!(pending(&mut ctx), Some(want));
    assert_eq!(pending_view(&mut ctx), (NEW_VAULT, ETA, EXPIRY));
    // O8: the current vault keeps working; the proposed one is still refused.
    assert_eq!(vault(&mut ctx), TEST_VAULT);
    ok(&mut ctx, TEST_VAULT, &vault_deposit_input(ALICE, USDC));
    let refusal = "vaultDeposit: caller is not the current vault";
    refused(&mut ctx, NEW_VAULT, &vault_deposit_input(ALICE, USDC), refusal);
    assert!(!perp_core::keys::is_replay_guard_key(&perp_core::keys::pending_vault_key()));
}

/// calldata → admin gate → a vault set → the address → not the current one → not the fee
/// recipient (freeze-round spec Q28) → the withdrawal pause → the code (spec §3, Q3, Q10; created
/// in this transaction, then not a contract: pinned by
/// [`a_target_created_in_the_proposing_transaction_is_refused`]). Each later check is reached only
/// by an input that passes every earlier one.
#[test]
fn a_proposal_refuses_in_the_spec_order() {
    // No vault yet: answered after the admin gate, before the address.
    let mut unset = ctx_without_vault();
    let no_vault = "proposeVaultChange: no vault is set; use initVault";
    for target in [NEW_VAULT, Address::ZERO, EOA] {
        refused(&mut unset, ADMIN, &propose(target), no_vault);
    }
    refused(&mut unset, STRANGER, &propose(NEW_VAULT), E_NOT_ADMIN);

    let mut ctx = ctx();
    let sel = proposeVaultChangeCall::SELECTOR.to_vec();
    refused(&mut ctx, ADMIN, &sel, "proposeVaultChange: invalid calldata");
    refused(&mut ctx, STRANGER, &sel, "proposeVaultChange: invalid calldata");
    // Neither the guardian, the vault, nor the zero caller of an `eth_call` is the admin.
    for caller in [STRANGER, GUARDIAN, TEST_VAULT, Address::ZERO] {
        refused(&mut ctx, caller, &propose(NEW_VAULT), E_NOT_ADMIN);
    }
    for bad in [Address::ZERO, PERP_DEX_ADDRESS] {
        refused(&mut ctx, ADMIN, &propose(bad), "proposeVaultChange: invalid vault address");
    }
    let current = "proposeVaultChange: new vault is the current vault";
    refused(&mut ctx, ADMIN, &propose(TEST_VAULT), current);
    // Q28: the separately set fee recipient — after the current-vault check, before the pause and
    // the code read (an EOA recipient is refused as the recipient, not as "not a contract").
    for recipient in [OTHER_VAULT, EOA] {
        ok(&mut ctx, ADMIN, &setFeeRecipientCall { recipient }.abi_encode());
        let is_recipient = "proposeVaultChange: new vault is the fee recipient";
        refused(&mut ctx, ADMIN, &propose(recipient), is_recipient);
        refused(&mut ctx, ADMIN, &propose(TEST_VAULT), current);
        pause(&mut ctx, GUARDIAN, true);
        refused(&mut ctx, ADMIN, &propose(recipient), is_recipient);
        pause(&mut ctx, GUARDIAN, false);
    }
    // Cleared, the fees follow the admin again and the address is a vault candidate like any.
    ok(&mut ctx, ADMIN, &setFeeRecipientCall { recipient: Address::ZERO }.abi_encode());
    // The pause: after the current-vault check, before the code read.
    pause(&mut ctx, GUARDIAN, true);
    refused(&mut ctx, ADMIN, &propose(TEST_VAULT), current);
    let paused = "proposeVaultChange: withdrawals are paused";
    for target in [NEW_VAULT, EOA, DELEGATED] {
        refused(&mut ctx, ADMIN, &propose(target), paused);
    }
    pause(&mut ctx, GUARDIAN, false);
    // Q3: no code (an EOA, a stranger) and a 7702 delegation — even to a real vault's code.
    for not_contract in [EOA, STRANGER, DELEGATED] {
        let refusal = "proposeVaultChange: new vault is not a contract";
        refused(&mut ctx, ADMIN, &propose(not_contract), refusal);
    }
    assert_eq!(pending(&mut ctx), None);
    ok(&mut ctx, ADMIN, &propose(NEW_VAULT));

    // With no admin at all.
    let mut bare: TestCtx = Context::new(InMemoryDB::default(), SpecId::CANCUN);
    JournalTr::load_account(bare.journal_mut(), PERP_DEX_ADDRESS).unwrap();
    for caller in [ADMIN, Address::ZERO] {
        refused(&mut bare, caller, &propose(NEW_VAULT), E_NO_ADMIN);
    }
}

/// Q2: a proposal while one is pending REPLACES it and restarts the clock — the old one's
/// `VaultChangeCancelled` first. Re-proposing the same vault restarts it too, so replacing can
/// never shorten the wait.
#[test]
fn a_new_proposal_replaces_the_pending_one_and_restarts_the_clock() {
    let mut ctx = ctx_proposed();
    at(&mut ctx, T0 + 100);
    let (_, logs) = ok(&mut ctx, ADMIN, &propose(OTHER_VAULT));
    let eta2 = ETA + 100;
    assert_eq!(
        evs(&logs),
        vec![
            Ev::Cancelled(NEW_VAULT, ADMIN),
            Ev::Proposed(TEST_VAULT, OTHER_VAULT, eta2, eta2 + ADMIN_DELAY_EXPIRY_SECS),
        ]
    );
    let want = PendingVaultChange { new_vault: OTHER_VAULT, executable_at: eta2 };
    assert_eq!(pending(&mut ctx), Some(want));
    // The first proposal's deadline no longer counts.
    at(&mut ctx, ETA);
    refused(&mut ctx, TEST_VAULT, &execute(), E_TOO_EARLY);
    // The same vault again: the clock restarts once more.
    let (_, logs) = ok(&mut ctx, ADMIN, &propose(OTHER_VAULT));
    let eta3 = ETA + ADMIN_DELAY_SECS;
    assert_eq!(
        evs(&logs),
        vec![
            Ev::Cancelled(OTHER_VAULT, ADMIN),
            Ev::Proposed(TEST_VAULT, OTHER_VAULT, eta3, eta3 + ADMIN_DELAY_EXPIRY_SECS),
        ]
    );
    at(&mut ctx, eta2);
    refused(&mut ctx, TEST_VAULT, &execute(), E_TOO_EARLY);
    at(&mut ctx, eta3);
    let (_, logs) = ok(&mut ctx, TEST_VAULT, &execute());
    assert_eq!(evs(&logs), vec![Ev::Changed(TEST_VAULT, OTHER_VAULT)]);
}

/// Q3 (EIP-6780): a target CREATED in the proposing transaction is refused — a contract created
/// and self-destructed in one transaction is still deleted, so one deployed, proposed and destroyed
/// in one batch would be empty for the whole window and could be re-created with any code before
/// `migrate()`. It is a code-read refusal: every cheaper check (the admin gate, the address, the
/// current vault, the pause) answers first, and it wins over "not a contract" (an account still
/// mid-construction holds no code yet). The same account in the NEXT transaction is judged by its
/// code alone: the contract is accepted — its code is final now — and the empty one is not a
/// contract. A refused proposal leaves a pending one alone.
#[test]
fn a_target_created_in_the_proposing_transaction_is_refused() {
    const FRESH: Address = address!("5afe0000000000000000000000000000000f4e54");
    const MID_CONSTRUCTION: Address = address!("5afe0000000000000000000000000000000c7022");
    let created = "proposeVaultChange: new vault created in this transaction";
    let mut ctx = ctx_proposed();
    create_in_this_tx(&mut ctx, FRESH, TEST_VAULT_CODE.to_vec());
    create_in_this_tx(&mut ctx, MID_CONSTRUCTION, Vec::new());

    for target in [FRESH, MID_CONSTRUCTION] {
        refused(&mut ctx, ADMIN, &propose(target), created);
        refused(&mut ctx, STRANGER, &propose(target), E_NOT_ADMIN);
    }
    // The pause answers before the code read.
    pause(&mut ctx, GUARDIAN, true);
    refused(&mut ctx, ADMIN, &propose(FRESH), "proposeVaultChange: withdrawals are paused");
    pause(&mut ctx, GUARDIAN, false);
    // (Pausing cancelled the pending change; propose one again to watch it survive the refusal.)
    ok(&mut ctx, ADMIN, &propose(NEW_VAULT));
    let before = pending_view(&mut ctx);
    refused(&mut ctx, ADMIN, &propose(FRESH), created);
    assert_eq!(pending_view(&mut ctx), before);
    // Contracts deployed in earlier transactions are still accepted in this one.
    ok(&mut ctx, ADMIN, &propose(OTHER_VAULT));

    // The next transaction: `CreatedLocal` is cleared on the account's first load.
    JournalTr::commit_tx(ctx.journal_mut());
    let not_contract = "proposeVaultChange: new vault is not a contract";
    refused(&mut ctx, ADMIN, &propose(MID_CONSTRUCTION), not_contract);
    let (_, logs) = ok(&mut ctx, ADMIN, &propose(FRESH));
    assert_eq!(
        evs(&logs),
        vec![
            Ev::Cancelled(OTHER_VAULT, ADMIN),
            Ev::Proposed(TEST_VAULT, FRESH, ETA, EXPIRY),
        ]
    );
    assert_eq!(pending_view(&mut ctx), (FRESH, ETA, EXPIRY));
}

/// A refused re-proposal (here: an EOA target, and while paused) leaves the pending change exactly
/// as it was and logs nothing — validate-then-apply ([`refused`] checks the pending blob).
#[test]
fn a_refused_proposal_leaves_the_pending_change_alone() {
    let mut ctx = ctx_proposed();
    refused(&mut ctx, ADMIN, &propose(EOA), "proposeVaultChange: new vault is not a contract");
    refused(&mut ctx, STRANGER, &propose(OTHER_VAULT), E_NOT_ADMIN);
    assert_eq!(pending_view(&mut ctx), (NEW_VAULT, ETA, EXPIRY));
}

/// Block times near the end of `u64` saturate (T2): the change then matures — and expires — at
/// `u64::MAX`, never wrapping into "executable now".
#[test]
fn the_proposal_clock_saturates() {
    let mut ctx = ctx();
    at(&mut ctx, u64::MAX - 10);
    let (_, logs) = ok(&mut ctx, ADMIN, &propose(NEW_VAULT));
    assert_eq!(evs(&logs), vec![Ev::Proposed(TEST_VAULT, NEW_VAULT, u64::MAX, u64::MAX)]);
    refused(&mut ctx, TEST_VAULT, &execute(), E_TOO_EARLY);
    at(&mut ctx, u64::MAX);
    ok(&mut ctx, TEST_VAULT, &execute());
    assert_eq!(vault(&mut ctx), NEW_VAULT);
}

// ── cancelVaultChange ────────────────────────────────────────────────────────────────────────

/// The guardian and the admin may each cancel: the change is cleared and its cancel logged with
/// the canceller. The key is gone (an absent key is "none pending").
#[test]
fn the_guardian_or_the_admin_cancels_a_pending_change() {
    for by in [GUARDIAN, ADMIN] {
        let mut ctx = ctx_proposed();
        let (out, logs) = ok(&mut ctx, by, &cancel());
        assert!(out.bytes.is_empty());
        assert_eq!(out.gas_used, 30_000);
        assert_eq!(evs(&logs), vec![Ev::Cancelled(NEW_VAULT, by)]);
        assert_eq!(pending(&mut ctx), None);
        assert_eq!(pending_view(&mut ctx), (Address::ZERO, 0, 0));
        let key = perp_core::keys::pending_vault_key();
        assert!(storage::load_blob(&mut ctx, key).unwrap().is_empty(), "the key is absent");
        // The cancelled change can never run.
        at(&mut ctx, ETA);
        refused(&mut ctx, TEST_VAULT, &execute(), E_NONE_PENDING);
        assert_eq!(vault(&mut ctx), TEST_VAULT);
    }
}

/// Anyone else is refused, the pending change untouched — the zero caller included, with the
/// guardian set and with it revoked (an unset guardian lets no zero address through).
#[test]
fn a_stranger_cannot_cancel() {
    let mut ctx = ctx_proposed();
    for caller in [STRANGER, TEST_VAULT, NEW_VAULT, Address::ZERO] {
        refused(&mut ctx, caller, &cancel(), E_NOT_ADMIN_OR_GUARDIAN);
    }
    ok(&mut ctx, ADMIN, &setGuardianAddressCall { guardian: Address::ZERO }.abi_encode());
    for caller in [GUARDIAN, Address::ZERO] {
        refused(&mut ctx, caller, &cancel(), E_NOT_ADMIN_OR_GUARDIAN);
    }
    assert_eq!(pending_view(&mut ctx), (NEW_VAULT, ETA, EXPIRY));
    let mut bare: TestCtx = Context::new(InMemoryDB::default(), SpecId::CANCUN);
    JournalTr::load_account(bare.journal_mut(), PERP_DEX_ADDRESS).unwrap();
    refused(&mut bare, Address::ZERO, &cancel(), E_NO_ADMIN);
}

/// Q16: with nothing pending a cancel SUCCEEDS and writes and logs nothing — the admin and the
/// guardian may both press it, in either order.
#[test]
fn an_empty_cancel_is_a_silent_success() {
    let mut ctx = ctx_proposed();
    ok(&mut ctx, GUARDIAN, &cancel());
    for by in [ADMIN, GUARDIAN, ADMIN] {
        let writes = JournalTr::perp_write_count(ctx.journal_ref());
        let (out, logs) = ok(&mut ctx, by, &cancel());
        assert!(!out.reverted && out.bytes.is_empty());
        assert!(logs.is_empty(), "an empty cancel logged");
        assert_eq!(JournalTr::perp_write_count(ctx.journal_ref()), writes, "an empty cancel wrote");
    }
}

// ── executeVaultChange ───────────────────────────────────────────────────────────────────────

/// The 72-hour edge to the second: one second early is refused, `eta` exactly switches the vault,
/// clears the change, logs `VaultChanged(old, new)` and returns `(magic, newVault)`. Afterwards the
/// old vault is refused everywhere and the new one works.
#[test]
fn the_change_executes_at_exactly_72_hours() {
    let mut ctx = ctx_proposed();
    ok(&mut ctx, TEST_VAULT, &vault_deposit_input(ALICE, 5 * USDC));
    at(&mut ctx, ETA - 1);
    refused(&mut ctx, TEST_VAULT, &execute(), E_TOO_EARLY);
    at(&mut ctx, ETA);
    let (out, logs) = ok(&mut ctx, TEST_VAULT, &execute());
    assert_eq!(out.gas_used, 30_000);
    let r = executeVaultChangeCall::abi_decode_returns(&out.bytes).unwrap();
    assert_eq!((r.magic, r.newVault), (FixedBytes(executeVaultChangeCall::SELECTOR), NEW_VAULT));
    // The ABI words: the selector left-aligned, then the address.
    assert_eq!(out.bytes.len(), 64);
    assert_eq!(&out.bytes[..4], &executeVaultChangeCall::SELECTOR);
    assert_eq!(&out.bytes[44..64], NEW_VAULT.as_slice());
    assert_eq!(evs(&logs), vec![Ev::Changed(TEST_VAULT, NEW_VAULT)]);
    assert_eq!(vault(&mut ctx), NEW_VAULT);
    assert_eq!(pending(&mut ctx), None);
    assert_eq!(pending_view(&mut ctx), (Address::ZERO, 0, 0));

    // The old vault is retired engine-side: every custody call and a second execution refused.
    let refusal = "vaultDeposit: caller is not the current vault";
    refused(&mut ctx, TEST_VAULT, &vault_deposit_input(ALICE, USDC), refusal);
    let refusal = "vaultWithdraw: caller is not the current vault";
    refused(&mut ctx, TEST_VAULT, &vault_withdraw_input(ALICE, USDC), refusal);
    refused(&mut ctx, TEST_VAULT, &execute(), E_NOT_VAULT);
    // The new one carries the books: what went in through the old vault comes out through it.
    ok(&mut ctx, NEW_VAULT, &vault_withdraw_input(ALICE, 5 * USDC));
    ok(&mut ctx, NEW_VAULT, &vault_deposit_input(ALICE, USDC));
    refused(&mut ctx, NEW_VAULT, &execute(), E_NONE_PENDING);
    // And the next change starts from it.
    let (_, logs) = ok(&mut ctx, ADMIN, &propose(TEST_VAULT));
    let eta2 = ETA + ADMIN_DELAY_SECS;
    let want = Ev::Proposed(NEW_VAULT, TEST_VAULT, eta2, eta2 + ADMIN_DELAY_EXPIRY_SECS);
    assert_eq!(evs(&logs), vec![want]);
}

/// Q11: the window is inclusive — `eta + 7 d` still executes, one second later the change has
/// expired. An expired change is NOT cleared by the refusal: the getter still returns it (callers
/// compare `expiresAt`), and a cancel or a new proposal still ends it with `VaultChangeCancelled`.
#[test]
fn the_change_expires_seven_days_after_maturing() {
    let mut ctx = ctx_proposed();
    at(&mut ctx, EXPIRY);
    ok(&mut ctx, TEST_VAULT, &execute());
    assert_eq!(vault(&mut ctx), NEW_VAULT);

    let mut ctx = ctx_proposed();
    at(&mut ctx, EXPIRY + 1);
    refused(&mut ctx, TEST_VAULT, &execute(), E_EXPIRED);
    at(&mut ctx, u64::MAX);
    refused(&mut ctx, TEST_VAULT, &execute(), E_EXPIRED);
    assert_eq!(pending_view(&mut ctx), (NEW_VAULT, ETA, EXPIRY), "an expired change still reads");
    // Replaced: the expired one's cancel first.
    at(&mut ctx, EXPIRY + 1);
    let (_, logs) = ok(&mut ctx, ADMIN, &propose(NEW_VAULT));
    let eta2 = EXPIRY + 1 + ADMIN_DELAY_SECS;
    assert_eq!(
        evs(&logs),
        vec![
            Ev::Cancelled(NEW_VAULT, ADMIN),
            Ev::Proposed(TEST_VAULT, NEW_VAULT, eta2, eta2 + ADMIN_DELAY_EXPIRY_SECS),
        ]
    );
    // Cancelled while expired.
    let mut ctx = ctx_proposed();
    at(&mut ctx, EXPIRY + 1);
    let (_, logs) = ok(&mut ctx, GUARDIAN, &cancel());
    assert_eq!(evs(&logs), vec![Ev::Cancelled(NEW_VAULT, GUARDIAN)]);
}

/// calldata-free; then the caller (only the CURRENT vault — not the admin, the guardian, the
/// proposed vault or the zero caller) → the pause → a change pending → the delay → the expiry →
/// the code (pinned by [`an_execution_refuses_a_new_vault_that_is_not_a_contract`]).
#[test]
fn an_execution_refuses_in_the_spec_order() {
    let mut ctx = ctx();
    // Nothing pending: the caller check still answers first.
    for caller in [ADMIN, GUARDIAN, NEW_VAULT, STRANGER, Address::ZERO] {
        refused(&mut ctx, caller, &execute(), E_NOT_VAULT);
    }
    refused(&mut ctx, TEST_VAULT, &execute(), E_NONE_PENDING);
    ok(&mut ctx, ADMIN, &propose(NEW_VAULT));
    at(&mut ctx, ETA);
    for caller in [ADMIN, GUARDIAN, NEW_VAULT, STRANGER, Address::ZERO] {
        refused(&mut ctx, caller, &execute(), E_NOT_VAULT);
    }
    // Q10 ③: the pause is checked before "pending" — a paused exchange answers the vault the same
    // way whether or not a change is pending. (Pausing cancelled the change; the crafted state
    // "pending AND paused", which no call sequence reaches, is the next test's.)
    pause(&mut ctx, GUARDIAN, true);
    refused(&mut ctx, TEST_VAULT, &execute(), E_EXEC_PAUSED);
    refused(&mut ctx, STRANGER, &execute(), E_NOT_VAULT);
    pause(&mut ctx, GUARDIAN, false);
    refused(&mut ctx, TEST_VAULT, &execute(), E_NONE_PENDING);
}

/// Q10 ③, the backstop: a pending change with withdrawals paused — a state the calls cannot
/// reach (pausing cancels), written directly here — is refused at execution, and stays pending.
#[test]
fn an_execution_is_refused_while_withdrawals_are_paused() {
    let mut ctx = ctx_proposed();
    let paused = GlobalTradingState { withdrawals_paused: true, ..Default::default() };
    storage::save_global_trading_state(&mut ctx, &paused).unwrap();
    at(&mut ctx, ETA);
    refused(&mut ctx, TEST_VAULT, &execute(), E_EXEC_PAUSED);
    // A second pause press is the idempotent no-op: it neither writes nor cancels.
    let (_, logs) = ok(&mut ctx, GUARDIAN, &setWithdrawalsPausedCall { paused: true }.abi_encode());
    assert!(logs.is_empty());
    assert_eq!(pending_view(&mut ctx), (NEW_VAULT, ETA, EXPIRY));
    // Resuming does not cancel either; the change then executes.
    let logs = pause(&mut ctx, ADMIN, false);
    assert_eq!(evs(&logs), vec![Ev::Paused(false, ADMIN)]);
    ok(&mut ctx, TEST_VAULT, &execute());
    assert_eq!(vault(&mut ctx), NEW_VAULT);
}

/// Q3, defence in depth: the execution reads the new vault's code again, LAST, and refuses
/// anything but a contract write-free — the change stays pending. No call sequence reaches it (the
/// proposal required a contract from an earlier transaction, and Cancun keeps that code), so the
/// states are crafted: the proposed vault's code stripped before execution, then changes written
/// straight into the store naming an address that never had code, a 7702 delegation and an account
/// created in this transaction. Every cheaper check answers first. The created account, in the
/// NEXT transaction, is a contract and the change executes.
#[test]
fn an_execution_refuses_a_new_vault_that_is_not_a_contract() {
    const E_NOT_CONTRACT: &str = "executeVaultChange: new vault is not a contract";
    const FRESH: Address = address!("5afe0000000000000000000000000000000f4e54");
    let mut ctx = ctx_proposed();
    // The proposed vault's code removed by execution time.
    deploy(&mut ctx, NEW_VAULT, Vec::new());
    JournalTr::commit_tx(ctx.journal_mut());
    // The caller, the pause, the delay and the expiry all answer before the code read.
    at(&mut ctx, ETA);
    refused(&mut ctx, STRANGER, &execute(), E_NOT_VAULT);
    let paused = GlobalTradingState { withdrawals_paused: true, ..Default::default() };
    storage::save_global_trading_state(&mut ctx, &paused).unwrap();
    refused(&mut ctx, TEST_VAULT, &execute(), E_EXEC_PAUSED);
    storage::save_global_trading_state(&mut ctx, &GlobalTradingState::default()).unwrap();
    at(&mut ctx, ETA - 1);
    refused(&mut ctx, TEST_VAULT, &execute(), E_TOO_EARLY);
    at(&mut ctx, EXPIRY + 1);
    refused(&mut ctx, TEST_VAULT, &execute(), E_EXPIRED);
    for t in [ETA, EXPIRY] {
        at(&mut ctx, t);
        refused(&mut ctx, TEST_VAULT, &execute(), E_NOT_CONTRACT);
    }
    assert_eq!(pending_view(&mut ctx), (NEW_VAULT, ETA, EXPIRY), "still pending");

    // Never a contract: no code at all, a 7702 designator, created in this transaction (with
    // its code already in place).
    create_in_this_tx(&mut ctx, FRESH, TEST_VAULT_CODE.to_vec());
    for target in [EOA, DELEGATED, FRESH] {
        let change = PendingVaultChange { new_vault: target, executable_at: ETA };
        storage::save_pending_vault_change(&mut ctx, Some(&change)).unwrap();
        at(&mut ctx, ETA);
        refused(&mut ctx, TEST_VAULT, &execute(), E_NOT_CONTRACT);
        assert_eq!(vault(&mut ctx), TEST_VAULT);
    }

    // The next transaction: the created account's code is final, and the change executes.
    JournalTr::commit_tx(ctx.journal_mut());
    let (_, logs) = ok(&mut ctx, TEST_VAULT, &execute());
    assert_eq!(evs(&logs), vec![Ev::Changed(TEST_VAULT, FRESH)]);
    assert_eq!(vault(&mut ctx), FRESH);
    assert_eq!(pending(&mut ctx), None);
}

/// Before `initVault` the vault reads as zero, and no caller — the zero caller of an `eth_call`
/// above all — passes the current-vault check, even with a change written directly.
#[test]
fn with_no_vault_set_nothing_executes() {
    let mut ctx = ctx_without_vault();
    let p = PendingVaultChange { new_vault: NEW_VAULT, executable_at: T0 };
    storage::save_pending_vault_change(&mut ctx, Some(&p)).unwrap();
    for caller in [Address::ZERO, TEST_VAULT, NEW_VAULT, ADMIN] {
        refused(&mut ctx, caller, &execute(), E_NOT_VAULT);
    }
    assert_eq!(vault(&mut ctx), Address::ZERO);
}

/// The vault's `migrate()` calls from a contract frame (depth 2) with CALL and passes the gate; a
/// DELEGATECALL / CALLCODE into the engine (another call target) is refused before any write.
#[test]
fn the_vault_executes_from_a_contract_and_delegatecall_is_refused() {
    let mut ctx = ctx_proposed();
    at(&mut ctx, ETA);
    ctx.journal_mut().inner.depth = 2;
    for target in [TEST_VAULT, NEW_VAULT, ALICE] {
        ctx.journal_mut().set_precompile_call_target(Some(target));
        let refusal = "perpdex: DELEGATECALL and CALLCODE are not allowed";
        refused(&mut ctx, TEST_VAULT, &execute(), refusal);
    }
    ctx.journal_mut().set_precompile_call_target(Some(PERP_DEX_ADDRESS));
    ok(&mut ctx, TEST_VAULT, &execute());
    assert_eq!(vault(&mut ctx), NEW_VAULT);
    ctx.journal_mut().set_precompile_call_target(None);
    ctx.journal_mut().inner.depth = 0;
}

// ── Q10: the withdrawal pause ────────────────────────────────────────────────────────────────

/// Pausing withdrawals cancels a pending change in the same call: `WithdrawalsPausedChanged`, then
/// `VaultChangeCancelled(newVault, by = the pauser)` — by the guardian and by the admin.
#[test]
fn pausing_withdrawals_cancels_a_pending_change() {
    for by in [GUARDIAN, ADMIN] {
        let mut ctx = ctx_proposed();
        let logs = pause(&mut ctx, by, true);
        assert_eq!(evs(&logs), vec![Ev::Paused(true, by), Ev::Cancelled(NEW_VAULT, by)]);
        assert_eq!(pending(&mut ctx), None);
        // Resuming brings nothing back: the change must be proposed — and waited for — again.
        let logs = pause(&mut ctx, by, false);
        assert_eq!(evs(&logs), vec![Ev::Paused(false, by)]);
        at(&mut ctx, ETA);
        refused(&mut ctx, TEST_VAULT, &execute(), E_NONE_PENDING);
        assert_eq!(vault(&mut ctx), TEST_VAULT);
    }
}

/// With nothing pending a pause is the plain switch: one event, no vault-change write.
#[test]
fn pausing_with_nothing_pending_cancels_nothing() {
    let mut ctx = ctx();
    let logs = pause(&mut ctx, GUARDIAN, true);
    assert_eq!(evs(&logs), vec![Ev::Paused(true, GUARDIAN)]);
    let key = perp_core::keys::pending_vault_key();
    assert!(storage::load_blob(&mut ctx, key).unwrap().is_empty());
}

/// The global status takes no part (v0.2): halting everything neither cancels a pending change nor
/// blocks its execution — only the withdrawal pause does.
#[test]
fn the_global_halt_neither_cancels_nor_blocks_a_change() {
    let mut ctx = ctx_proposed();
    for status in [1u8, 2] {
        ok(&mut ctx, GUARDIAN, &setGlobalStatusCall { status }.abi_encode());
        assert_eq!(pending_view(&mut ctx), (NEW_VAULT, ETA, EXPIRY), "status {status}");
    }
    at(&mut ctx, ETA);
    let (_, logs) = ok(&mut ctx, TEST_VAULT, &execute());
    assert_eq!(evs(&logs), vec![Ev::Changed(TEST_VAULT, NEW_VAULT)]);
}

// ── Q19: the admin handover ──────────────────────────────────────────────────────────────────

/// An admin handover does NOT cancel a pending change: it still executes on time. The new admin
/// may cancel it; the former one no longer can.
#[test]
fn an_admin_handover_keeps_the_pending_change() {
    let mut ctx = ctx_proposed();
    ok(&mut ctx, ADMIN, &transferAdminCall { newAdmin: NEXT_ADMIN }.abi_encode());
    ok(&mut ctx, NEXT_ADMIN, &acceptAdminCall {}.abi_encode());
    assert_eq!(pending_view(&mut ctx), (NEW_VAULT, ETA, EXPIRY));
    refused(&mut ctx, ADMIN, &cancel(), E_NOT_ADMIN_OR_GUARDIAN);
    refused(&mut ctx, ADMIN, &propose(OTHER_VAULT), E_NOT_ADMIN);
    at(&mut ctx, ETA);
    ok(&mut ctx, TEST_VAULT, &execute());
    assert_eq!(vault(&mut ctx), NEW_VAULT);

    let mut ctx = ctx_proposed();
    ok(&mut ctx, ADMIN, &transferAdminCall { newAdmin: NEXT_ADMIN }.abi_encode());
    ok(&mut ctx, NEXT_ADMIN, &acceptAdminCall {}.abi_encode());
    let (_, logs) = ok(&mut ctx, NEXT_ADMIN, &cancel());
    assert_eq!(evs(&logs), vec![Ev::Cancelled(NEW_VAULT, NEXT_ADMIN)]);
}
