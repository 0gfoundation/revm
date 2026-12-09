//! The custody seam (`docs/perpdex-vault-custody-spec.md` §3, §8 "单元"): `vaultDeposit`,
//! `vaultWithdraw`, `initVault` and `getVaultAddress` through the call shell on a real revm
//! journal — every refusal with its exact text in its exact order, write-free; the magic returns;
//! the events; the zero-caller cases; the contract-caller gate; and that no new selector ever
//! writes sticky.

use alloy_sol_types::{SolCall, SolEvent};
use context::{BlockEnv, CfgEnv, Context, ContextTr, Journal, JournalTr, TxEnv};
use database::InMemoryDB;
use primitives::{address, hardfork::SpecId, Address, FixedBytes, Log, U256};

use crate::{
    events::stream_test_support::account_update_reasons,
    interface::IPerpDex::{
        getVaultAddressCall, initVaultCall, internalTransferCall, setFeeRecipientCall,
        setWithdrawalLimitCall, setWithdrawalsPausedCall,
        vaultDepositCall, vaultWithdrawCall, Deposit, VaultChanged, Withdraw,
    },
    run_perp_dex_call, storage,
    tests::test_vault::{
        create_in_this_tx, deploy_test_vault_code, install_test_vault, reason,
        vault_deposit_input, vault_withdraw_input, TEST_VAULT, TEST_VAULT_CODE,
    },
    types::{AccountUpdateReason as R, MAX_PERP_WALLET_BALANCE},
    PerpOutput, PERP_DEX_ADDRESS,
};

type TestCtx = Context<BlockEnv, TxEnv, CfgEnv, InMemoryDB, Journal<InMemoryDB>, ()>;

const ADMIN: Address = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
const ALICE: Address = address!("1111111111111111111111111111111111111111");
const STRANGER: Address = address!("2222222222222222222222222222222222222222");
/// An EOA with no code at all.
const EOA: Address = address!("3333333333333333333333333333333333333333");
/// An EOA carrying an EIP-7702 delegation designator to [`TEST_VAULT`]'s code.
const DELEGATED: Address = address!("4444444444444444444444444444444444444444");
const GAS: u64 = 1_000_000;
const USDC: u64 = 1_000_000;

/// A chain with the admin set and the test vault's code deployed, but NO vault set.
fn ctx_without_vault() -> TestCtx {
    let mut ctx: TestCtx = Context::new(InMemoryDB::default(), SpecId::CANCUN);
    for a in [PERP_DEX_ADDRESS, ADMIN, ALICE, STRANGER, EOA] {
        JournalTr::load_account(ctx.journal_mut(), a).unwrap();
    }
    deploy_test_vault_code(&mut ctx);
    // `0xef0100 ‖ TEST_VAULT`: the 23-byte designator a 7702 authorization leaves behind.
    let mut designator = vec![0xef, 0x01, 0x00];
    designator.extend_from_slice(TEST_VAULT.as_slice());
    let j = ctx.journal_mut();
    j.load_account(DELEGATED).unwrap();
    j.set_code(DELEGATED, state::Bytecode::new_raw(designator.into()));
    storage::save_admin(&mut ctx, ADMIN).unwrap();
    let _ = JournalTr::take_logs(ctx.journal_mut());
    ctx
}

/// [`ctx_without_vault`] with the test vault set (through the real `initVault`).
fn ctx() -> TestCtx {
    let mut ctx = ctx_without_vault();
    let out = call(&mut ctx, ADMIN, &initVaultCall { vault: TEST_VAULT }.abi_encode());
    assert!(!out.reverted, "{}", reason(&out));
    let _ = JournalTr::take_logs(ctx.journal_mut());
    ctx
}

fn call(ctx: &mut TestCtx, caller: Address, input: &[u8]) -> PerpOutput {
    run_perp_dex_call(input, GAS, caller, U256::ZERO, false, ctx).expect("no hard failure")
}

/// A call that must succeed; returns its output and logs. No new selector writes sticky.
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
    let out = call(ctx, caller, input);
    assert!(out.reverted, "expected `{want}`, the call succeeded");
    assert_eq!(reason(&out), want);
    assert_eq!(JournalTr::perp_write_count(ctx.journal_ref()), writes, "[{want}] wrote");
    assert_eq!(JournalTr::perp_sticky_write_count(ctx.journal_ref()), sticky, "[{want}] sticky");
    assert!(JournalTr::take_logs(ctx.journal_mut()).is_empty(), "[{want}] logged");
}

fn spot(ctx: &mut TestCtx, user: Address) -> U256 {
    storage::load_account(ctx, user).unwrap().usdc_balance.clone().into()
}

/// The magic return: the selector, left-aligned in one ABI word.
fn assert_magic(out: &PerpOutput, selector: [u8; 4]) {
    let mut word = [0u8; 32];
    word[..4].copy_from_slice(&selector);
    assert_eq!(out.bytes.as_ref(), &word, "the magic return");
}

fn pause(ctx: &mut TestCtx, paused: bool) {
    ok(ctx, ADMIN, &setWithdrawalsPausedCall { paused }.abi_encode());
}

// ── vaultDeposit ─────────────────────────────────────────────────────────────────────────────

/// A deposit credits the SPOT balance, returns its selector, emits `Deposit(account, amount)` and
/// then the account's `AccountBalanceChanged` with reason `DEPOSIT`.
#[test]
fn a_vault_deposit_credits_spot_returns_its_magic_and_logs_deposit() {
    let mut ctx = ctx();
    let (out, logs) = ok(&mut ctx, TEST_VAULT, &vault_deposit_input(ALICE, 5 * USDC));
    assert_magic(&out, vaultDepositCall::SELECTOR);
    let magic = vaultDepositCall::abi_decode_returns(&out.bytes).unwrap();
    assert_eq!(magic, FixedBytes(vaultDepositCall::SELECTOR));
    assert_eq!(out.gas_used, 40_000);
    assert_eq!(spot(&mut ctx, ALICE), U256::from(5 * USDC));
    assert_eq!(logs[0].address, PERP_DEX_ADDRESS);
    let d = Deposit::decode_raw_log(logs[0].data.topics(), &logs[0].data.data).unwrap();
    assert_eq!((d.user, d.amount), (ALICE, U256::from(5 * USDC)));
    assert_eq!(account_update_reasons(&logs), vec![(ALICE, R::Deposit)]);
    // The vault's own account is untouched.
    assert_eq!(spot(&mut ctx, TEST_VAULT), U256::ZERO);
}

/// Every refusal, in the spec's order (§3): calldata → caller → amount → account → cap. Each later
/// check is reached only by an input that passes every earlier one.
#[test]
fn a_vault_deposit_refuses_in_the_spec_order() {
    let mut ctx = ctx();
    let sel = vaultDepositCall::SELECTOR.to_vec();
    refused(&mut ctx, TEST_VAULT, &sel, "vaultDeposit: invalid calldata");
    // The calldata check comes before the caller check.
    refused(&mut ctx, STRANGER, &sel, "vaultDeposit: invalid calldata");
    let not_vault = "vaultDeposit: caller is not the current vault";
    for caller in [STRANGER, ALICE, ADMIN, Address::ZERO, PERP_DEX_ADDRESS] {
        refused(&mut ctx, caller, &vault_deposit_input(ALICE, USDC), not_vault);
    }
    // A wrong caller with a zero amount and a bad account: the caller check answers first.
    refused(&mut ctx, STRANGER, &vault_deposit_input(Address::ZERO, 0u64), not_vault);
    // Zero amount before the account check.
    refused(
        &mut ctx,
        TEST_VAULT,
        &vault_deposit_input(Address::ZERO, 0u64),
        "vaultDeposit: amount must be > 0",
    );
    // Q20: the zero address, this precompile, the current vault itself.
    for bad in [Address::ZERO, PERP_DEX_ADDRESS, TEST_VAULT] {
        let input = vault_deposit_input(bad, USDC);
        refused(&mut ctx, TEST_VAULT, &input, "vaultDeposit: invalid account");
    }
    // The spot cap: up to `i64::MAX` exactly, not one past.
    let cap = U256::from(MAX_PERP_WALLET_BALANCE);
    ok(&mut ctx, TEST_VAULT, &vault_deposit_input(ALICE, cap - U256::from(1)));
    refused(
        &mut ctx,
        TEST_VAULT,
        &vault_deposit_input(ALICE, 2u64),
        "vaultDeposit: total balance would exceed i64::MAX",
    );
    ok(&mut ctx, TEST_VAULT, &vault_deposit_input(ALICE, 1u64));
    assert_eq!(spot(&mut ctx, ALICE), cap);
    // A `uint256` past the cap is the cap refusal too (no wrap, no truncation).
    refused(
        &mut ctx,
        TEST_VAULT,
        &vault_deposit_input(STRANGER, U256::from(u64::MAX)),
        "vaultDeposit: total balance would exceed i64::MAX",
    );
}

/// Q17: the vault's `depositFor(sub, x)` is accepted — the engine does not check `master`. And a
/// deposit is not refused by the withdrawal pause.
#[test]
fn a_vault_deposit_credits_a_sub_account_and_runs_while_paused() {
    use crate::interface::IPerpDex::createSubAccountCall;
    let mut ctx = ctx();
    let (out, _) = ok(&mut ctx, ALICE, &createSubAccountCall { name: "s".into() }.abi_encode());
    let sub = createSubAccountCall::abi_decode_returns(&out.bytes).unwrap();
    ok(&mut ctx, TEST_VAULT, &vault_deposit_input(sub, 3 * USDC));
    assert_eq!(spot(&mut ctx, sub), U256::from(3 * USDC));
    pause(&mut ctx, true);
    ok(&mut ctx, TEST_VAULT, &vault_deposit_input(ALICE, USDC));
    assert_eq!(spot(&mut ctx, ALICE), U256::from(USDC));
}

// ── vaultWithdraw ────────────────────────────────────────────────────────────────────────────

#[test]
fn a_vault_withdraw_debits_spot_returns_its_magic_and_logs_withdraw() {
    let mut ctx = ctx();
    ok(&mut ctx, TEST_VAULT, &vault_deposit_input(ALICE, 5 * USDC));
    let (out, logs) = ok(&mut ctx, TEST_VAULT, &vault_withdraw_input(ALICE, 2 * USDC));
    assert_magic(&out, vaultWithdrawCall::SELECTOR);
    assert_eq!(out.gas_used, 40_000);
    assert_eq!(spot(&mut ctx, ALICE), U256::from(3 * USDC));
    let w = Withdraw::decode_raw_log(logs[0].data.topics(), &logs[0].data.data).unwrap();
    assert_eq!((w.user, w.amount), (ALICE, U256::from(2 * USDC)));
    assert_eq!(account_update_reasons(&logs), vec![(ALICE, R::Withdraw)]);
    // The whole balance, exactly.
    ok(&mut ctx, TEST_VAULT, &vault_withdraw_input(ALICE, 3 * USDC));
    assert_eq!(spot(&mut ctx, ALICE), U256::ZERO);
}

/// calldata → caller → the withdrawal pause → amount → balance → the global withdrawal limit
/// (spec §3; freeze-round spec Q16: the limit LAST, after every permanent refusal).
#[test]
fn a_vault_withdraw_refuses_in_the_spec_order() {
    let mut ctx = ctx();
    ok(&mut ctx, TEST_VAULT, &vault_deposit_input(ALICE, 5 * USDC));
    let sel = vaultWithdrawCall::SELECTOR.to_vec();
    refused(&mut ctx, TEST_VAULT, &sel, "vaultWithdraw: invalid calldata");
    let not_vault = "vaultWithdraw: caller is not the current vault";
    for caller in [STRANGER, ALICE, Address::ZERO] {
        refused(&mut ctx, caller, &vault_withdraw_input(ALICE, USDC), not_vault);
    }
    // The pause: after the caller check, before the amount and the balance.
    pause(&mut ctx, true);
    let paused = "vaultWithdraw: withdrawals are paused";
    refused(&mut ctx, ALICE, &vault_withdraw_input(ALICE, USDC), not_vault);
    refused(&mut ctx, TEST_VAULT, &vault_withdraw_input(ALICE, USDC), paused);
    refused(&mut ctx, TEST_VAULT, &vault_withdraw_input(ALICE, 0u64), paused);
    refused(&mut ctx, TEST_VAULT, &vault_withdraw_input(ALICE, U256::MAX), paused);
    pause(&mut ctx, false);
    let zero = vault_withdraw_input(ALICE, 0u64);
    refused(&mut ctx, TEST_VAULT, &zero, "vaultWithdraw: amount must be > 0");
    let short = "vaultWithdraw: insufficient internal balance";
    refused(&mut ctx, TEST_VAULT, &vault_withdraw_input(ALICE, 5 * USDC + 1), short);
    refused(&mut ctx, TEST_VAULT, &vault_withdraw_input(STRANGER, 1u64), short);
    // The vault cannot withdraw for itself (it holds no balance; a credit to it is refused).
    refused(&mut ctx, TEST_VAULT, &vault_withdraw_input(TEST_VAULT, 1u64), short);
    ok(&mut ctx, TEST_VAULT, &vault_withdraw_input(ALICE, USDC));
    // The limit (freeze-round spec Q16): LAST. Under a limit of 0 every earlier refusal still
    // answers first, and only a withdrawal that passes them all is refused by the limit.
    ok(&mut ctx, ADMIN, &setWithdrawalLimitCall { limit: 0 }.abi_encode());
    let limit = "vaultWithdraw: exceeds the global 24h withdrawal limit, try again later";
    pause(&mut ctx, true);
    refused(&mut ctx, ALICE, &vault_withdraw_input(ALICE, USDC), not_vault);
    refused(&mut ctx, TEST_VAULT, &vault_withdraw_input(ALICE, USDC), paused);
    pause(&mut ctx, false);
    refused(&mut ctx, TEST_VAULT, &zero, "vaultWithdraw: amount must be > 0");
    refused(&mut ctx, TEST_VAULT, &vault_withdraw_input(ALICE, 4 * USDC + 1), short);
    refused(&mut ctx, TEST_VAULT, &vault_withdraw_input(ALICE, 4 * USDC), limit);
    // The 5 deposited and the 1 withdrawn above are both recorded (no limit set): a net outflow of
    // 0 (spec §10 H1), so a limit of 2 admits 2 — never one withdrawal of 4.
    ok(&mut ctx, ADMIN, &setWithdrawalLimitCall { limit: u128::from(2 * USDC) }.abi_encode());
    refused(&mut ctx, TEST_VAULT, &vault_withdraw_input(ALICE, 4 * USDC), limit);
    ok(&mut ctx, TEST_VAULT, &vault_withdraw_input(ALICE, USDC));
}

/// Before `initVault` no caller passes — the zero caller of an `eth_call` without `from` in
/// particular (the vault reads as zero while unset, and a zero caller must not match it).
#[test]
fn with_no_vault_set_no_caller_reaches_the_custody_calls() {
    let mut ctx = ctx_without_vault();
    assert_eq!(storage::load_vault(&mut ctx).unwrap(), Address::ZERO);
    for caller in [Address::ZERO, TEST_VAULT, ADMIN, ALICE] {
        refused(
            &mut ctx,
            caller,
            &vault_deposit_input(ALICE, USDC),
            "vaultDeposit: caller is not the current vault",
        );
        refused(
            &mut ctx,
            caller,
            &vault_withdraw_input(ALICE, USDC),
            "vaultWithdraw: caller is not the current vault",
        );
    }
}

// ── initVault / getVaultAddress ──────────────────────────────────────────────────────────────

fn vault_of(ctx: &mut TestCtx) -> Address {
    let input = getVaultAddressCall {}.abi_encode();
    let out = run_perp_dex_call(&input, GAS, Address::ZERO, U256::ZERO, true, ctx).unwrap();
    assert!(!out.reverted);
    assert_eq!(out.gas_used, 5_000);
    getVaultAddressCall::abi_decode_returns(&out.bytes).unwrap()
}

/// `initVault` sets the first vault, once, immediately: `VaultChanged(0, vault)`, the getter reads
/// it, and the key is an ordinary (non-sticky) write.
#[test]
fn init_vault_sets_the_first_vault_once() {
    let mut ctx = ctx_without_vault();
    assert_eq!(vault_of(&mut ctx), Address::ZERO, "zero while unset");
    let (out, logs) = ok(&mut ctx, ADMIN, &initVaultCall { vault: TEST_VAULT }.abi_encode());
    assert!(out.bytes.is_empty());
    assert_eq!(out.gas_used, 30_000);
    assert_eq!(logs.len(), 1);
    let e = VaultChanged::decode_raw_log(logs[0].data.topics(), &logs[0].data.data).unwrap();
    assert_eq!((e.previousVault, e.newVault), (Address::ZERO, TEST_VAULT));
    assert_eq!(vault_of(&mut ctx), TEST_VAULT);
    assert!(!perp_core::keys::is_replay_guard_key(&perp_core::keys::vault_key()));
    // Once: the vault never returns to unset, and a second init is refused whatever it names.
    for vault in [TEST_VAULT, Address::ZERO, EOA] {
        let input = initVaultCall { vault }.abi_encode();
        refused(&mut ctx, ADMIN, &input, "initVault: vault already set");
    }
}

/// calldata → admin gate → already set → the address → not the fee recipient (freeze-round spec
/// Q28) → the code (spec §3, Q3; created in this transaction, then not a contract:
/// [`init_vault_refuses_a_vault_created_in_this_transaction`]).
#[test]
fn init_vault_refuses_in_the_spec_order() {
    let mut ctx = ctx_without_vault();
    let input = |vault| initVaultCall { vault }.abi_encode();
    refused(&mut ctx, ADMIN, &initVaultCall::SELECTOR, "initVault: invalid calldata");
    refused(&mut ctx, STRANGER, &input(TEST_VAULT), "not authorised: caller is not admin");
    refused(&mut ctx, Address::ZERO, &input(TEST_VAULT), "not authorised: caller is not admin");
    for bad in [Address::ZERO, PERP_DEX_ADDRESS] {
        refused(&mut ctx, ADMIN, &input(bad), "initVault: invalid vault address");
    }
    // Q28: the separately set fee recipient — before the code read, so an EOA recipient is refused
    // as the recipient, not as "not a contract". Cleared, the same address is judged on its code.
    for recipient in [TEST_VAULT, EOA] {
        let set = setFeeRecipientCall { recipient }.abi_encode();
        ok(&mut ctx, ADMIN, &set);
        refused(&mut ctx, ADMIN, &input(recipient), "initVault: vault is the fee recipient");
        refused(&mut ctx, STRANGER, &input(recipient), "not authorised: caller is not admin");
    }
    ok(&mut ctx, ADMIN, &setFeeRecipientCall { recipient: Address::ZERO }.abi_encode());
    // Q3: no code, and an EIP-7702 delegation (even to a real vault's code), are not contracts.
    for not_contract in [EOA, STRANGER, DELEGATED] {
        refused(&mut ctx, ADMIN, &input(not_contract), "initVault: vault is not a contract");
    }
    assert_eq!(vault_of(&mut ctx), Address::ZERO);
    // With no admin at all.
    let mut bare: TestCtx = Context::new(InMemoryDB::default(), SpecId::CANCUN);
    JournalTr::load_account(bare.journal_mut(), PERP_DEX_ADDRESS).unwrap();
    deploy_test_vault_code(&mut bare);
    refused(&mut bare, ADMIN, &input(TEST_VAULT), "not authorised: admin not initialised");
    refused(&mut bare, Address::ZERO, &input(TEST_VAULT), "not authorised: admin not initialised");
}

/// Q3 (EIP-6780): `initVault` refuses a vault CREATED in the same transaction — its code is not
/// final: a SELFDESTRUCT later in that transaction would delete it, and CREATE2 could then put any
/// other code there. A code-read refusal: the admin gate and the address answer first, and it wins
/// over "not a contract" (mid-construction, no code yet). In the NEXT transaction the same
/// contract is accepted, and once a vault is set "already set" answers first.
#[test]
fn init_vault_refuses_a_vault_created_in_this_transaction() {
    let fresh = address!("5afe0000000000000000000000000000000f4e54");
    let mid_construction = address!("5afe0000000000000000000000000000000c7022");
    let input = |vault| initVaultCall { vault }.abi_encode();
    let created = "initVault: vault created in this transaction";
    let mut ctx = ctx_without_vault();
    create_in_this_tx(&mut ctx, fresh, TEST_VAULT_CODE.to_vec());
    create_in_this_tx(&mut ctx, mid_construction, Vec::new());
    for vault in [fresh, mid_construction] {
        refused(&mut ctx, ADMIN, &input(vault), created);
        refused(&mut ctx, STRANGER, &input(vault), "not authorised: caller is not admin");
    }
    assert_eq!(vault_of(&mut ctx), Address::ZERO);

    // The next transaction: `CreatedLocal` is cleared on the account's first load.
    JournalTr::commit_tx(ctx.journal_mut());
    let not_contract = "initVault: vault is not a contract";
    refused(&mut ctx, ADMIN, &input(mid_construction), not_contract);
    let (_, logs) = ok(&mut ctx, ADMIN, &input(fresh));
    let e = VaultChanged::decode_raw_log(logs[0].data.topics(), &logs[0].data.data).unwrap();
    assert_eq!((e.previousVault, e.newVault), (Address::ZERO, fresh));
    assert_eq!(vault_of(&mut ctx), fresh);
    // Once set, "already set" answers before any code read.
    let later = address!("5afe0000000000000000000000000000000c7023");
    create_in_this_tx(&mut ctx, later, TEST_VAULT_CODE.to_vec());
    refused(&mut ctx, ADMIN, &input(later), "initVault: vault already set");
}

/// `initVault` accepts contract code at an address other than the test vault, which then becomes
/// the only vault `vaultDeposit` accepts. (Code that merely starts `0xef` with another prefix —
/// unreachable on chain since EIP-3541 — is classified as a contract too; that case is pinned by
/// `host`'s `code_kind_classifies_empty_designator_and_contract`.)
#[test]
fn init_vault_accepts_contract_code() {
    let mut ctx = ctx_without_vault();
    let other = address!("5afe00000000000000000000000000000000f00d");
    let j = ctx.journal_mut();
    j.load_account(other).unwrap();
    j.set_code(other, state::Bytecode::new_raw(TEST_VAULT_CODE.to_vec().into()));
    ok(&mut ctx, ADMIN, &initVaultCall { vault: other }.abi_encode());
    assert_eq!(storage::load_vault(&mut ctx).unwrap(), other);
    // The test vault is now NOT the vault: it is refused like any stranger.
    refused(
        &mut ctx,
        TEST_VAULT,
        &vault_deposit_input(ALICE, USDC),
        "vaultDeposit: caller is not the current vault",
    );
    ok(&mut ctx, other, &vault_deposit_input(ALICE, USDC));
}

// ── internalTransfer (Q18) ───────────────────────────────────────────────────────────────────

#[test]
fn an_internal_transfer_to_the_current_vault_is_refused() {
    let mut ctx = ctx();
    ok(&mut ctx, TEST_VAULT, &vault_deposit_input(ALICE, 5 * USDC));
    let to =
        |to| internalTransferCall { to, fromWallet: 0, toWallet: 0, amount: USDC }.abi_encode();
    refused(
        &mut ctx,
        ALICE,
        &to(TEST_VAULT),
        "internalTransfer: recipient is the vault contract, which can never use its balance",
    );
    // Any other address is an ordinary external recipient.
    ok(&mut ctx, ALICE, &to(STRANGER));
    assert_eq!(spot(&mut ctx, STRANGER), U256::from(USDC));
}

// ── The caller gate: the vault is a contract ─────────────────────────────────────────────────

/// The vault calls from a contract frame (depth 2) with CALL — the call target recorded as this
/// precompile — and passes the gate; a DELEGATECALL / CALLCODE into the engine (another target
/// recorded) is refused before any write, as is a contract call on a host that cannot tell.
#[test]
fn the_vault_calls_from_a_contract_and_delegatecall_is_refused() {
    let mut ctx = ctx();
    ctx.journal_mut().inner.depth = 2;
    ctx.journal_mut().set_precompile_call_target(None);
    let input = vault_deposit_input(ALICE, USDC);
    refused(&mut ctx, TEST_VAULT, &input, "perpdex: EOA direct calls only");
    for target in [TEST_VAULT, ALICE] {
        ctx.journal_mut().set_precompile_call_target(Some(target));
        for input in [vault_deposit_input(ALICE, USDC), vault_withdraw_input(ALICE, 1u64)] {
            let refusal = "perpdex: DELEGATECALL and CALLCODE are not allowed";
            refused(&mut ctx, TEST_VAULT, &input, refusal);
        }
    }
    ctx.journal_mut().set_precompile_call_target(Some(PERP_DEX_ADDRESS));
    ok(&mut ctx, TEST_VAULT, &vault_deposit_input(ALICE, 2 * USDC));
    ok(&mut ctx, TEST_VAULT, &vault_withdraw_input(ALICE, USDC));
    assert_eq!(spot(&mut ctx, ALICE), U256::from(USDC));
    ctx.journal_mut().set_precompile_call_target(None);
    ctx.journal_mut().inner.depth = 0;
}

/// The test-vault helper the suites use writes the same `valt` blob `initVault` does.
#[test]
fn the_installed_test_vault_is_the_initialised_one() {
    let mut a = ctx();
    let mut b = ctx_without_vault();
    install_test_vault(&mut b);
    assert_eq!(storage::load_vault(&mut a).unwrap(), storage::load_vault(&mut b).unwrap());
    let key = perp_core::keys::vault_key();
    assert_eq!(storage::load_blob(&mut a, key).unwrap(), storage::load_blob(&mut b, key).unwrap());
}
