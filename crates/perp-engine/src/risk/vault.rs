//! The custody vault's address: `initVault` (the admin sets the FIRST vault, once, immediately),
//! the 72-hour vault CHANGE (`proposeVaultChange` → `executeVaultChange`, with
//! `cancelVaultChange`), and the two reads. The vault itself — the one caller of `vaultDeposit` /
//! `vaultWithdraw` — is `account::custody`'s business; this file owns who the vault IS.
//!
//! Spec `docs/perpdex-vault-custody-spec.md`: Q1 (the first vault is immediate — the books are
//! empty, and a 72-hour wait on every chain wipe would block funding), Q3 (the target must be a
//! contract, not an EIP-7702-delegated EOA, and not created in the current transaction, read
//! through [`PerpHost::code_kind`]; the execution reads it again, defence in depth), O7 / O9 (a
//! change waits [`crate::types::ADMIN_DELAY_SECS`] (72 h) and is executed by the CURRENT vault's
//! `migrate()`, which moves every token to the new vault in the same transaction), Q2 (a new
//! proposal replaces the pending one and restarts the clock), Q10 (a change and the withdrawal
//! pause exclude each other), Q11 (a matured change expires
//! [`crate::types::ADMIN_DELAY_EXPIRY_SECS`] (7 d) later), Q16 (an empty cancel is a no-op).
//!
//! # Every change runs through 72 hours of open withdrawals (Q10)
//!
//! A proposal is refused while withdrawals are paused, PAUSING cancels a pending change
//! (`run_set_withdrawals_paused`), and the execution re-checks the pause. So a change that executes
//! was preceded by its full delay with `vaultWithdraw` open: a user who distrusts the new vault
//! could take their spot balance out of the old one. The re-check at execution is the backstop — it
//! keeps "pending ⇒ not paused" from depending on every future writer of `gsts`.
//!
//! All writes are ordinary (non-sticky) journaled writes: the vault's `migrate()` reverting after
//! the engine call (its token transfer failed, say) undoes the switch with it.

use super::*;
use crate::{
    host::CodeKind,
    interface::IPerpDex::{
        cancelVaultChangeCall, executeVaultChangeCall, executeVaultChangeReturn,
        getPendingVaultChangeCall, getPendingVaultChangeReturn, getVaultAddressCall,
        initVaultCall, proposeVaultChangeCall,
    },
    types::{admin_delay_executable_at, PendingVaultChange},
};

/// `initVault(address vault)` — admin only; sets the first custody vault while none is set.
///
/// Checked in this order, every reject before the one write (validate-then-apply): the calldata,
/// the admin gate, "already set", the address itself (zero, or this precompile), the separately set
/// fee recipient (freeze-round spec Q28: a vault's own balance never moves, so every fee after it
/// would be stuck), and LAST the code read (the one cold account read, so a call refused for
/// anything cheaper never pays it), which refuses an account created in this transaction, then one
/// that is not a contract.
///
/// The fee-recipient refusal is only reachable BEFORE the first vault — on a fresh chain whose
/// admin called `setFeeRecipient(x)` and then `initVault(x)` — and that is the one case it is for.
/// It deliberately stays after "already set": once a vault is set every `initVault` is refused
/// anyway, so a different reason there would change no outcome, only a message; and no state with
/// a vault set needs it, because `setFeeRecipient` refuses the current and the pending vault and
/// `proposeVaultChange` refuses the recipient (its twin, reachable on a provisioned chain). So a
/// SET recipient can never become the current vault, whatever the order of the calls.
pub fn run_init_vault<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = initVaultCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("initVault: invalid calldata"))?;

    require_admin(caller, context)?;

    if storage::load_vault(context)? != Address::ZERO {
        return Err(perp_err("initVault: vault already set"));
    }
    let vault = args.vault;
    if vault == Address::ZERO || vault == PERP_DEX_ADDRESS {
        return Err(perp_err("initVault: invalid vault address"));
    }
    // Q28: the STORED recipient (`frcp`; zero = none, and `vault` is non-zero here). The admin as
    // the implicit recipient is not compared — the admin is not a vault. Reached only while no
    // vault is set (above): the fresh-chain order `setFeeRecipient(x)` → `initVault(x)`.
    if vault == storage::load_fee_recipient_raw(context)? {
        return Err(perp_err("initVault: vault is the fee recipient"));
    }
    // Q3: a contract whose code is final. No code is an EOA (or nothing at all); a 7702
    // designator is an EOA whose key can re-point the delegation at any time; and an account
    // created in this transaction can still be self-destructed in it (EIP-6780) and re-created
    // with other code — in each case the code reviewed today is not the code that would run
    // tomorrow.
    match context.code_kind(vault)? {
        CodeKind::Contract => {}
        CodeKind::CreatedThisTx => {
            return Err(perp_err("initVault: vault created in this transaction"));
        }
        CodeKind::Empty | CodeKind::Eip7702Delegation => {
            return Err(perp_err("initVault: vault is not a contract"));
        }
    }

    // ── APPLY ──
    storage::save_vault(context, vault)?;
    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::VaultChanged { previousVault: Address::ZERO, newVault: vault }
            .to_log_data(),
    });
    Ok(Bytes::new())
}

/// `getVaultAddress() returns (address vault)` — the current custody vault (zero while unset).
pub fn run_get_vault_address<H: PerpHost>(
    input_bytes: &[u8],
    context: &mut H,
) -> Result<Bytes, PerpError> {
    getVaultAddressCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("getVaultAddress: invalid calldata"))?;
    let vault = storage::load_vault(context)?;
    Ok(Bytes::from(getVaultAddressCall::abi_encode_returns(&vault)))
}

/// `proposeVaultChange(address newVault)` — admin only; starts (or restarts) the 72-hour timelock
/// of a switch to `newVault`.
///
/// Checked in the spec's order (§3), every reject before the first write: the calldata, the admin
/// gate, a vault must already be set (the first one is `initVault`'s), the address (zero, this
/// precompile), not the current vault, not the separately set fee recipient (freeze-round spec
/// Q28), the withdrawal pause (Q10), and LAST the code read (the one
/// cold account read: created in this transaction, then not a contract). A pending change —
/// expired or not — is replaced: its `VaultChangeCancelled` comes first (Q2), so every proposal
/// ends in at most one cancel or one `VaultChanged`.
pub fn run_propose_vault_change<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = proposeVaultChangeCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("proposeVaultChange: invalid calldata"))?;

    require_admin(caller, context)?;

    let current = storage::load_vault(context)?;
    if current == Address::ZERO {
        return Err(perp_err("proposeVaultChange: no vault is set; use initVault"));
    }
    let new_vault = args.newVault;
    if new_vault == Address::ZERO || new_vault == PERP_DEX_ADDRESS {
        return Err(perp_err("proposeVaultChange: invalid vault address"));
    }
    if new_vault == current {
        return Err(perp_err("proposeVaultChange: new vault is the current vault"));
    }
    // Q28: once executed, the recipient's balance could never move again (see `setFeeRecipient`).
    // The STORED recipient (`frcp`); `new_vault` is non-zero here, so an unset one never matches.
    if new_vault == storage::load_fee_recipient_raw(context)? {
        return Err(perp_err("proposeVaultChange: new vault is the fee recipient"));
    }
    if storage::load_global_trading_state(context)?.withdrawals_paused {
        return Err(perp_err("proposeVaultChange: withdrawals are paused"));
    }
    // Q3: a contract whose code is final — the code reviewed during the window is the code that
    // receives the tokens. A 7702 delegation is refused (its key could re-point it), and so is a
    // target created in THIS transaction: under EIP-6780 a contract created AND destroyed in one
    // transaction is still deleted, so a target deployed, proposed and self-destructed in one
    // batch would be empty for the whole window and could be re-created with any code (CREATE2)
    // right before `migrate()`. Code present between transactions is permanent (Cancun), so
    // refusing same-transaction targets pins it. The runbook still cancels on empty code at any
    // check (spec §10) — defence in depth.
    match context.code_kind(new_vault)? {
        CodeKind::Contract => {}
        CodeKind::CreatedThisTx => {
            return Err(perp_err("proposeVaultChange: new vault created in this transaction"));
        }
        CodeKind::Empty | CodeKind::Eip7702Delegation => {
            return Err(perp_err("proposeVaultChange: new vault is not a contract"));
        }
    }
    let replaced = storage::load_pending_vault_change(context)?;
    let executable_at = admin_delay_executable_at(context.timestamp());
    let pending = PendingVaultChange { new_vault, executable_at };

    // ── APPLY ──
    storage::save_pending_vault_change(context, Some(&pending))?;
    if let Some(old) = replaced {
        context.log(Log {
            address: PERP_DEX_ADDRESS,
            data: IPerpDex::VaultChangeCancelled { newVault: old.new_vault, by: caller }
                .to_log_data(),
        });
    }
    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::VaultChangeProposed {
            currentVault: current,
            newVault: new_vault,
            executableAt: pending.executable_at,
            expiresAt: pending.expires_at(),
        }
        .to_log_data(),
    });
    Ok(Bytes::new())
}

/// `cancelVaultChange()` — admin or guardian. Clears the pending change and emits
/// `VaultChangeCancelled(newVault, caller)`; with none pending it is a success that writes and logs
/// nothing (Q16: the admin and the guardian may both press it).
pub fn run_cancel_vault_change<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    cancelVaultChangeCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("cancelVaultChange: invalid calldata"))?;

    require_admin_or_guardian(caller, context)?;

    let Some(pending) = storage::load_pending_vault_change(context)? else {
        return Ok(Bytes::new());
    };

    // ── APPLY ──
    storage::save_pending_vault_change(context, None)?;
    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::VaultChangeCancelled { newVault: pending.new_vault, by: caller }
            .to_log_data(),
    });
    Ok(Bytes::new())
}

/// `executeVaultChange() returns (bytes4 magic, address newVault)` — the CURRENT vault only (its
/// `migrate()`), from `executable_at` through `expires_at` inclusive. Switches the vault, clears
/// the pending change, emits `VaultChanged(old, new)`, and returns its own selector as the magic
/// value with the vault switched to — the old vault pays its tokens to exactly that address, so no
/// caller can choose where they go.
///
/// Checked in the spec's order (§3, O9, Q10 ③, Q11, and LAST the Q3 code read, defence in depth:
/// the new vault must still be a contract), every reject before the first write.
pub fn run_execute_vault_change<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    executeVaultChangeCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("executeVaultChange: invalid calldata"))?;

    // O9: only the current vault — set (a zero caller never matches an unset vault) and calling.
    let current = storage::load_vault(context)?;
    if current == Address::ZERO || caller != current {
        return Err(perp_err("executeVaultChange: caller is not the current vault"));
    }
    // Q10 ③: the backstop of "pending ⇒ withdrawals open" (see the module docs).
    if storage::load_global_trading_state(context)?.withdrawals_paused {
        return Err(perp_err("executeVaultChange: withdrawals are paused"));
    }
    let pending = storage::load_pending_vault_change(context)?
        .ok_or_else(|| perp_err("executeVaultChange: no vault change pending"))?;
    let now = context.timestamp();
    if now < pending.executable_at {
        return Err(perp_err("executeVaultChange: the 72-hour delay has not passed"));
    }
    // Q11: the window is inclusive of `expires_at`.
    if now > pending.expires_at() {
        return Err(perp_err("executeVaultChange: the vault change has expired"));
    }
    let new_vault = pending.new_vault;
    // Q3, defence in depth: the proposal already required a contract created in an earlier
    // transaction, and since Cancun (EIP-6780) such code can no longer change, so no call sequence
    // reaches this refusal. Read again anyway — LAST, the one cold account read — so the switch
    // never rests on that invariant alone: anything but a contract (no code, a 7702 designator, an
    // account created in this transaction) is refused.
    if context.code_kind(new_vault)? != CodeKind::Contract {
        return Err(perp_err("executeVaultChange: new vault is not a contract"));
    }

    // ── APPLY ──
    storage::save_vault(context, new_vault)?;
    storage::save_pending_vault_change(context, None)?;
    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::VaultChanged { previousVault: current, newVault: new_vault }.to_log_data(),
    });
    Ok(Bytes::from(executeVaultChangeCall::abi_encode_returns(&executeVaultChangeReturn {
        magic: FixedBytes(executeVaultChangeCall::SELECTOR),
        newVault: new_vault,
    })))
}

/// `getPendingVaultChange() returns (address newVault, uint64 executableAt, uint64 expiresAt)` —
/// `(0, 0, 0)` while none is pending. An expired change nobody cleared is still returned; the
/// caller compares `expiresAt` with the block time.
pub fn run_get_pending_vault_change<H: PerpHost>(
    input_bytes: &[u8],
    context: &mut H,
) -> Result<Bytes, PerpError> {
    getPendingVaultChangeCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("getPendingVaultChange: invalid calldata"))?;
    let ret = match storage::load_pending_vault_change(context)? {
        None => getPendingVaultChangeReturn {
            newVault: Address::ZERO,
            executableAt: 0,
            expiresAt: 0,
        },
        Some(p) => getPendingVaultChangeReturn {
            newVault: p.new_vault,
            executableAt: p.executable_at,
            expiresAt: p.expires_at(),
        },
    };
    Ok(Bytes::from(getPendingVaultChangeCall::abi_encode_returns(&ret)))
}

#[cfg(test)]
mod tests;
