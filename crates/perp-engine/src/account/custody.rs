//! The custody seam: `vaultDeposit` / `vaultWithdraw`, the only way money enters or leaves the
//! exchange.
//!
//! User USDC is held by the PerpDexVault contract (`/data/perpdex-vault`), never by the engine. The
//! vault moves the tokens itself (`transferFrom` in, `transfer` out) and calls these two selectors
//! to credit / debit an account's SPOT balance. Only the CURRENT vault (`storage::load_vault`, set
//! by `initVault`) is accepted as the caller, and each call returns its own selector as a magic
//! value so the vault can tell a call that reached this precompile from an empty return.
//!
//! The engine no longer sees the token at all: it cannot check custody against the ledger (the
//! former `[INVARIANT] withdraw: DEX custody below withdrawal amount` is gone with the ERC-20
//! legs), so the custody identity (spec §6.2) is monitored off-chain against the current vault.
//!
//! # Atomicity with the vault
//!
//! Both handlers are validate-then-apply and write only through ordinary (non-sticky) journaled
//! writes (`storage::save_account`): when the vault's transaction reverts after the engine call
//! returned — its token transfer failed, say — the EVM journal rolls the ledger write, its event
//! and its `AccountBalanceChanged` back with it (spec §6.3).

use alloy_primitives::{FixedBytes, IntoLogData};
use alloy_sol_types::SolCall;
use primitives::{Address, Bytes, Log, U256};

use crate::{
    errors::{perp_err, perp_overflow},
    host::PerpHost,
    interface::IPerpDex::{self, vaultDepositCall, vaultWithdrawCall},
    storage,
    types::{AccountUpdateReason, MAX_PERP_WALLET_BALANCE},
    PerpError, PERP_DEX_ADDRESS,
};

/// Whether `caller` is the current vault: a vault must be SET (`vault != 0`) and be the caller.
/// The zero test comes first so an `eth_call` with no `from` (caller = 0) never passes while no
/// vault is set — the guardian check's shape (`risk::require_admin_or_guardian`).
fn is_current_vault(vault: Address, caller: Address) -> bool {
    vault != Address::ZERO && caller == vault
}

/// The magic return of a custody call: its own 4-byte selector, ABI-encoded as `bytes4`.
fn magic<C: SolCall<Return = FixedBytes<4>>>() -> Bytes {
    Bytes::from(C::abi_encode_returns(&FixedBytes(C::SELECTOR)))
}

/// `vaultDeposit(address account, uint256 amount) returns (bytes4 magic)` — credits `account`'s
/// SPOT balance. Called by the current vault after it took the tokens in.
pub fn run_vault_deposit<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = vaultDepositCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("vaultDeposit: invalid calldata"))?;

    // ── VALIDATE + COMPUTE (validate-then-apply: every reject before the first write) ──
    let vault = storage::load_vault(context)?;
    if !is_current_vault(vault, caller) {
        return Err(perp_err("vaultDeposit: caller is not the current vault"));
    }
    let (account_addr, amount) = (args.account, args.amount);
    if amount.is_zero() {
        return Err(perp_err("vaultDeposit: amount must be > 0"));
    }
    // Q20: addresses that can never use a balance. The vault refuses them too; this is the
    // engine's own copy of the rule (a few comparisons, no load). A pending or retired vault is NOT
    // refused — the engine does not list them (spec Q18 / Q20).
    if account_addr == Address::ZERO || account_addr == PERP_DEX_ADDRESS || account_addr == vault
    {
        return Err(perp_err("vaultDeposit: invalid account"));
    }
    let mut account = storage::load_account(context, account_addr)?;
    let prev: U256 = account.usdc_balance.clone().into();
    // CHECKED (T2): ruint's `+` wraps. Unreachable while the spot balance is held to `i64::MAX`
    // and `amount` is a `uint256` — but a wrap would credit a tiny balance without a word.
    let new_balance = prev
        .checked_add(amount)
        .ok_or_else(|| perp_overflow("vaultDeposit: spot balance"))?;
    // The spot cap: the `i64::MAX` bound every spot balance is held to (`transferFromPerp`,
    // `internalTransfer`).
    if new_balance > U256::from(MAX_PERP_WALLET_BALANCE) {
        return Err(perp_err("vaultDeposit: total balance would exceed i64::MAX"));
    }

    // ── APPLY (no logic reject past this point; only a DB-error `?`, which aborts the block) ──
    account.usdc_balance = new_balance.into();
    // `Deposit`: value crossed the venue boundary — the vault took USDC in. The spot ↔ perp-wallet
    // move inside the venue is `AssetTransfer`, not this.
    storage::save_account(context, account_addr, account, AccountUpdateReason::Deposit)?;

    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::Deposit { user: account_addr, amount }.to_log_data(),
    });

    Ok(magic::<vaultDepositCall>())
}

/// `vaultWithdraw(address account, uint256 amount) returns (bytes4 magic)` — debits `account`'s
/// SPOT balance. Called by the current vault before it pays the tokens out (`account` is the
/// vault's `msg.sender`).
pub fn run_vault_withdraw<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = vaultWithdrawCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("vaultWithdraw: invalid calldata"))?;

    // ── VALIDATE + COMPUTE (validate-then-apply: every reject before the first write) ──
    let vault = storage::load_vault(context)?;
    if !is_current_vault(vault, caller) {
        return Err(perp_err("vaultWithdraw: caller is not the current vault"));
    }
    // The emergency stop's withdrawal pause (O13, emergency-stop spec §4): the ONE thing it stops
    // is money leaving the exchange, which is this call. Moves that keep the money inside
    // (`transferFromPerp`, `internalTransfer`) are not paused, and no trading status stops a
    // withdrawal. Right after the caller check: a paused exchange answers every vault withdrawal
    // the same way.
    if storage::load_global_trading_state(context)?.withdrawals_paused {
        return Err(perp_err("vaultWithdraw: withdrawals are paused"));
    }
    let (account_addr, amount) = (args.account, args.amount);
    if amount.is_zero() {
        return Err(perp_err("vaultWithdraw: amount must be > 0"));
    }
    let mut account = storage::load_account(context, account_addr)?;
    let prev: U256 = account.usdc_balance.clone().into();
    if prev < amount {
        return Err(perp_err("vaultWithdraw: insufficient internal balance"));
    }

    // ── APPLY (no logic reject past this point; only a DB-error `?`, which aborts the block) ──
    account.usdc_balance = (prev - amount).into();
    // `Withdraw`: value leaves the venue (the vault pays the USDC out).
    storage::save_account(context, account_addr, account, AccountUpdateReason::Withdraw)?;

    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::Withdraw { user: account_addr, amount }.to_log_data(),
    });

    Ok(magic::<vaultWithdrawCall>())
}

#[cfg(test)]
mod tests;
