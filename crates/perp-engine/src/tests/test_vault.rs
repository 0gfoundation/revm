//! The shared TEST custody vault (spec Q21): how engine tests put money into and take it out of
//! the exchange now that the engine's own ERC-20 `deposit` / `withdraw` are gone.
//!
//! On chain, money enters only through the CURRENT vault contract calling `vaultDeposit` (and
//! leaves through `vaultWithdraw`). Tests do exactly that, from one fixed address, [`TEST_VAULT`]:
//!
//! * [`install_test_vault`] makes [`TEST_VAULT`] the current vault by a direct storage write — for
//!   suites that only need a funding path (no admin, no code required). It writes the `valt` key,
//!   like `initVault` would.
//! * Scenarios that pin the whole write set and event stream (the goldens, the fixture exporter)
//!   call the real `initVault(TEST_VAULT)` as the admin instead. The vault must then hold contract
//!   code: [`set_test_vault_code`] (an [`InMemoryHost`]) or [`deploy_test_vault_code`] (a revm
//!   context's journal).
//! * [`vault_deposit_input`] / [`vault_withdraw_input`] build the custody calls' calldata; every
//!   suite sends them through its own call helper with [`TEST_VAULT`] as the caller.
//!
//! The vault never moves tokens here: there are none. A suite that tracks custody keeps its own
//! record of Σ deposits − Σ withdrawals (`risk::tests::usdc_custody`).

use alloy_sol_types::SolCall;
use context::ContextTr;
use context_interface::JournalTr;
use primitives::{address, Address, U256};

use crate::{
    host::{InMemoryHost, PerpHost},
    interface::IPerpDex::{vaultDepositCall, vaultWithdrawCall},
    storage, PerpOutput,
};

/// The fixed test custody vault. Chosen clear of every test address family (`0x11…`, `0xaa…`,
/// `Address::from([i; 20])`, `0x20…0n`, …).
pub(crate) const TEST_VAULT: Address = address!("5afe00000000000000000000000000000000c0de");

/// Contract code for [`TEST_VAULT`] (`PUSH1 0 DUP1 REVERT`): any non-empty code that is not an
/// EIP-7702 designator passes `initVault`'s contract check.
pub(crate) const TEST_VAULT_CODE: [u8; 4] = [0x60, 0x00, 0x80, 0xfd];

/// Makes [`TEST_VAULT`] the current vault by a direct storage write, unless a vault is already
/// set. Test-only shortcut past `initVault` (no admin, no code check).
pub(crate) fn install_test_vault<H: PerpHost>(h: &mut H) {
    if storage::load_vault(h).expect("load vault") == Address::ZERO {
        storage::save_vault(h, TEST_VAULT).expect("save vault");
    }
}

/// Gives [`TEST_VAULT`] contract code on an [`InMemoryHost`] (what `initVault` checks).
pub(crate) fn set_test_vault_code(h: &mut InMemoryHost) {
    h.set_code(TEST_VAULT, TEST_VAULT_CODE.to_vec());
}

/// Gives [`TEST_VAULT`] contract code in a revm context's journal (what `initVault` checks).
pub(crate) fn deploy_test_vault_code<CTX: ContextTr>(ctx: &mut CTX) {
    let j = ctx.journal_mut();
    j.load_account(TEST_VAULT).expect("load the test vault account");
    j.set_code(TEST_VAULT, state::Bytecode::new_raw(TEST_VAULT_CODE.to_vec().into()));
}

/// The contract the CREATEs of [`create_in_this_tx`] come from.
pub(crate) const TEST_FACTORY: Address = address!("fac7000000000000000000000000000000000fac");

/// CREATEs `addr` with runtime `code` INSIDE the current transaction of a revm context's journal,
/// as a factory contract does before calling the engine in the same transaction: the journal
/// marks the account created locally (`CreatedLocal`), so `code_kind` reads it as
/// `CodeKind::CreatedThisTx` until the journal's `commit_tx`. Empty `code` is an account
/// mid-construction.
pub(crate) fn create_in_this_tx<CTX: ContextTr>(ctx: &mut CTX, addr: Address, code: Vec<u8>) {
    let j = ctx.journal_mut();
    j.load_account(TEST_FACTORY).expect("load the factory");
    j.load_account(addr).expect("load the created account");
    let spec = primitives::hardfork::SpecId::CANCUN;
    let created = j.create_account_checkpoint(TEST_FACTORY, addr, U256::ZERO, spec);
    let _ = created.expect("no CREATE collision");
    if !code.is_empty() {
        j.set_code(addr, state::Bytecode::new_raw(code.into()));
    }
    j.checkpoint_commit();
}

/// A custody amount: a plain `u64` or a `uint256` (ruint's `U256` has no `From<u64>`).
pub(crate) trait Amount {
    /// The `uint256` the custody calls take.
    fn amount(self) -> U256;
}

impl Amount for u64 {
    fn amount(self) -> U256 {
        U256::from(self)
    }
}

impl Amount for U256 {
    fn amount(self) -> U256 {
        self
    }
}

/// `vaultDeposit(account, amount)` calldata.
pub(crate) fn vault_deposit_input(account: Address, amount: impl Amount) -> Vec<u8> {
    vaultDepositCall { account, amount: amount.amount() }.abi_encode()
}

/// `vaultWithdraw(account, amount)` calldata.
pub(crate) fn vault_withdraw_input(account: Address, amount: impl Amount) -> Vec<u8> {
    vaultWithdrawCall { account, amount: amount.amount() }.abi_encode()
}

/// The `Error(string)` reason of a reverted output (empty when it carries none).
pub(crate) fn reason(out: &PerpOutput) -> String {
    use alloy_sol_types::SolError as _;
    alloy_sol_types::Revert::abi_decode(&out.bytes).map(|r| r.reason).unwrap_or_default()
}
