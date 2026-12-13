//! Admin roles: the admin's ownership, the market-manager role, the oracle address, the
//! guardian address and the trading-fee recipient.

use super::*;

// ── Admin: ownership ──────────────────────────────────────────────────────────

/// `initAdmin(address admin)` — one-time initialisation; fails if already set.
pub fn run_init_admin<H: PerpHost>(
    input_bytes: &[u8],
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = initAdminCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("initAdmin: invalid calldata"))?;

    if args.admin == Address::ZERO {
        return Err(perp_err("initAdmin: admin cannot be zero address"));
    }
    let current = storage::load_admin(context)?;
    if current != Address::ZERO {
        return Err(perp_err("initAdmin: admin already initialised"));
    }
    storage::save_admin(context, args.admin)?;

    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::AdminInitialized { admin: args.admin }.to_log_data(),
    });
    Ok(Bytes::new())
}

/// `transferAdmin(address newAdmin)` — step one of the two-step transfer (spec O12, Q7): the
/// current admin NOMINATES `newAdmin`, who takes over with [`run_accept_admin`].
///
/// The admin keeps every power until then and may re-nominate (replacing the nomination) or cancel
/// it with `transferAdmin(0)` — the zero address can never call `acceptAdmin`, so "nominated zero"
/// IS "no nomination", stored as an absent `padm` (an expired nomination is cleared the same way).
/// No address is refused: a self-nomination is harmless (accepting it changes nothing), and one
/// that can never accept (this precompile, the vault, a derived sub-account) only leaves the
/// current admin in place until it nominates again. Always records and always emits
/// `AdminTransferStarted(admin, newAdmin)` (an alert source).
///
/// v44 V2c (spec Q13 / Q14): a non-zero nomination is recorded WITH its block time,
/// `PendingAdmin { newAdmin, now }`, and expires `ADMIN_NOMINATION_TTL_SECS` (7 days) later —
/// `expiresAt = block time of AdminTransferStarted + 604_800` (Q17: the event is unchanged). Every
/// nomination, the same address again included, restarts the clock.
pub fn run_transfer_admin<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = transferAdminCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("transferAdmin: invalid calldata"))?;

    let current = storage::load_admin(context)?;
    if current == Address::ZERO {
        return Err(perp_err("transferAdmin: admin not yet initialised"));
    }
    if caller != current {
        return Err(perp_err("transferAdmin: caller is not admin"));
    }

    // ── APPLY ──
    let nomination = (args.newAdmin != Address::ZERO).then(|| crate::types::PendingAdmin {
        pending: args.newAdmin,
        nominated_at: context.timestamp(),
    });
    storage::save_pending_admin(context, nomination.as_ref())?;
    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::AdminTransferStarted { currentAdmin: current, pendingAdmin: args.newAdmin }
            .to_log_data(),
    });
    Ok(Bytes::new())
}

/// `acceptAdmin()` — step two: the nominee takes the admin role from its own address, the
/// nomination is cleared, and `AdminTransferred(previous, caller)` is emitted. A pending vault
/// change survives the handover (Q19). The FEE RECIPIENT moves here only while none is set
/// separately (freeze-round spec Q31: an unset `frcp` follows whoever is admin, so the next fee
/// goes to the new admin); a recipient set by [`run_set_fee_recipient`] stays, and nothing is
/// emitted for it — an indexer derives the effective recipient from `FeeRecipientUpdated` and
/// `AdminTransferred`.
///
/// THE ORDER OF THE TWO CHECKS IS LOAD-BEARING (Q7): "is anyone nominated" comes BEFORE "is it the
/// caller". The other way round, an `eth_call` without `from` (caller = 0) while nobody is
/// nominated (pending = 0) would match and set the admin to ZERO — and `initAdmin` only asks
/// whether the admin is zero, so the role would be open to whoever calls it first.
///
/// v44 V2c (spec Q15): a THIRD check, last — the nomination must not have expired, `now ≤
/// nominated_at + ADMIN_NOMINATION_TTL_SECS` (inclusive, the vault's convention), else
/// `acceptAdmin: the admin nomination has expired`. Last, so a stranger still hears "not the
/// pending admin". Nothing is written on any refusal: an expired nomination stays stored (and
/// visible through `getPendingAdmin` / `getPendingAdminTransfer`) until the admin re-nominates or
/// cancels; it blocks nothing, the admin keeping every power. The handover moves no other role —
/// the oracle, the guardian and the market manager stay where they are (the runbook rotates them,
/// the oracle first: since V2b it is the only key that moves prices).
pub fn run_accept_admin<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    acceptAdminCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("acceptAdmin: invalid calldata"))?;

    let nomination = storage::load_pending_admin(context)?
        .ok_or_else(|| perp_err("acceptAdmin: no admin transfer pending"))?;
    if caller != nomination.pending {
        return Err(perp_err("acceptAdmin: caller is not the pending admin"));
    }
    if nomination.is_expired(context.timestamp()) {
        return Err(perp_err("acceptAdmin: the admin nomination has expired"));
    }
    let previous = storage::load_admin(context)?;

    // ── APPLY ──
    storage::save_admin(context, caller)?;
    storage::save_pending_admin(context, None)?;
    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::AdminTransferred { previousAdmin: previous, newAdmin: caller }
            .to_log_data(),
    });
    Ok(Bytes::new())
}

/// `getPendingAdmin() returns (address pendingAdmin)` — the STORED nominee; zero while none.
/// UNCHANGED by v44 V2c (spec Q16): an expired nomination is still returned, as the vault and
/// insurance-fund views report expired records; `getPendingAdminTransfer` carries its expiry.
pub fn run_get_pending_admin<H: PerpHost>(
    input_bytes: &[u8],
    context: &mut H,
) -> Result<Bytes, PerpError> {
    getPendingAdminCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("getPendingAdmin: invalid calldata"))?;
    let pending = storage::load_pending_admin(context)?.map_or(Address::ZERO, |p| p.pending);
    Ok(Bytes::from(getPendingAdminCall::abi_encode_returns(&pending)))
}

/// `getPendingAdminTransfer() returns (address pendingAdmin, uint64 nominatedAt, uint64
/// expiresAt)` (v44 V2c, spec Q16): the stored nomination — its nominee, the block time of its
/// `transferAdmin`, and the last second `acceptAdmin` takes it (`nominatedAt + 604_800`,
/// inclusive) — or `(0, 0, 0)` when none is stored. An expired one is reported as it is (compare
/// `expiresAt` with the block time), like `getPendingVaultChange`, whose shape this mirrors.
pub fn run_get_pending_admin_transfer<H: PerpHost>(
    input_bytes: &[u8],
    context: &mut H,
) -> Result<Bytes, PerpError> {
    getPendingAdminTransferCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("getPendingAdminTransfer: invalid calldata"))?;
    let ret = match storage::load_pending_admin(context)? {
        None => getPendingAdminTransferReturn {
            pendingAdmin: Address::ZERO,
            nominatedAt: 0,
            expiresAt: 0,
        },
        Some(p) => getPendingAdminTransferReturn {
            pendingAdmin: p.pending,
            nominatedAt: p.nominated_at,
            expiresAt: p.expires_at(),
        },
    };
    Ok(Bytes::from(getPendingAdminTransferCall::abi_encode_returns(&ret)))
}

/// `getAdmin() returns (address admin)`
pub fn run_get_admin<H: PerpHost>(
    input_bytes: &[u8],
    context: &mut H,
) -> Result<Bytes, PerpError> {
    getAdminCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("getAdmin: invalid calldata"))?;
    let admin = storage::load_admin(context)?;
    Ok(Bytes::from(getAdminCall::abi_encode_returns(&admin)))
}

// ── Market manager role ───────────────────────────────────────────────────────

/// `setMarketManagerAddress(address manager)` — admin only. Zero revokes.
pub fn run_set_market_manager<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = setMarketManagerAddressCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("setMarketManagerAddress: invalid calldata"))?;

    require_admin(caller, context)?;

    let previous = storage::load_market_manager(context)?;
    storage::save_market_manager(context, args.manager)?;

    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::MarketManagerUpdated {
            previousManager: previous,
            newManager: args.manager,
        }
        .to_log_data(),
    });
    Ok(Bytes::new())
}

/// `getMarketManagerAddress() returns (address manager)`
pub fn run_get_market_manager<H: PerpHost>(
    input_bytes: &[u8],
    context: &mut H,
) -> Result<Bytes, PerpError> {
    getMarketManagerAddressCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("getMarketManagerAddress: invalid calldata"))?;
    let manager = storage::load_market_manager(context)?;
    Ok(Bytes::from(
        getMarketManagerAddressCall::abi_encode_returns(&manager),
    ))
}

// ── Oracle address ────────────────────────────────────────────────────────────

/// `setOracleAddress(address oracle)` — admin only.
pub fn run_set_oracle_address<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = setOracleAddressCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("setOracleAddress: invalid calldata"))?;

    require_admin(caller, context)?;

    let previous = storage::load_oracle(context)?;
    storage::save_oracle(context, args.oracle)?;

    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::OracleAddressUpdated {
            previousOracle: previous,
            newOracle: args.oracle,
        }
        .to_log_data(),
    });
    Ok(Bytes::new())
}

/// `getOracleAddress() returns (address oracle)`
pub fn run_get_oracle_address<H: PerpHost>(
    input_bytes: &[u8],
    context: &mut H,
) -> Result<Bytes, PerpError> {
    getOracleAddressCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("getOracleAddress: invalid calldata"))?;
    let oracle = storage::load_oracle(context)?;
    Ok(Bytes::from(getOracleAddressCall::abi_encode_returns(
        &oracle,
    )))
}

// ── Guardian address ──────────────────────────────────────────────────────────

/// `setGuardianAddress(address guardian)` — admin only. Zero revokes. Mirrors
/// [`run_set_oracle_address`]: always written, always logged.
pub fn run_set_guardian_address<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = setGuardianAddressCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("setGuardianAddress: invalid calldata"))?;

    require_admin(caller, context)?;

    let previous = storage::load_guardian(context)?;
    storage::save_guardian(context, args.guardian)?;

    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::GuardianUpdated {
            previousGuardian: previous,
            newGuardian: args.guardian,
        }
        .to_log_data(),
    });
    Ok(Bytes::new())
}

/// `getGuardianAddress() returns (address guardian)`
pub fn run_get_guardian_address<H: PerpHost>(
    input_bytes: &[u8],
    context: &mut H,
) -> Result<Bytes, PerpError> {
    getGuardianAddressCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("getGuardianAddress: invalid calldata"))?;
    let guardian = storage::load_guardian(context)?;
    Ok(Bytes::from(getGuardianAddressCall::abi_encode_returns(
        &guardian,
    )))
}

// ── Trading-fee recipient (freeze-round spec D5) ──────────────────────────────

/// `setFeeRecipient(address recipient)` — admin only (Q28). Sets the account every trading fee is
/// credited to from the next fee on (Q32); `recipient = 0` clears it, and the fees follow the admin
/// again. Fees already credited stay where they are.
///
/// Refused, every reject before the one write: the calldata, the admin gate, then
/// `setFeeRecipient: invalid recipient address` for THIS precompile, the CURRENT vault, or the
/// vault of a PENDING vault change (`pvlt`, an expired one included). A vault's own balance can
/// never move — `vaultDeposit` and `internalTransfer` both refuse it as an account, and a vault
/// never withdraws for itself — so fees credited to one would be stuck, and a pending vault becomes
/// the current one at `executeVaultChange`. The reverse direction is `initVault` /
/// `proposeVaultChange` refusing the recipient. Anything else is accepted: a sub-account (its
/// master moves its balance with `asSubAccount(internalTransfer)`), a retired vault, any EOA or
/// contract — whether a contract can move its balance is beyond the engine (runbook: a small
/// withdrawal rehearsal first).
///
/// Always writes and always emits `FeeRecipientUpdated(previous, recipient)`, both STORED values
/// (Q30), like `setGuardianAddress`.
pub fn run_set_fee_recipient<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = setFeeRecipientCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("setFeeRecipient: invalid calldata"))?;

    require_admin(caller, context)?;

    let recipient = args.recipient;
    // Zero is "none set", never refused. The two vault reads are skipped for it.
    if recipient != Address::ZERO {
        let current_vault = storage::load_vault(context)?;
        let pending_vault = storage::load_pending_vault_change(context)?.map(|p| p.new_vault);
        if recipient == PERP_DEX_ADDRESS
            || recipient == current_vault
            || Some(recipient) == pending_vault
        {
            return Err(perp_err("setFeeRecipient: invalid recipient address"));
        }
    }
    let previous = storage::load_fee_recipient_raw(context)?;

    // ── APPLY ──
    storage::save_fee_recipient_raw(context, recipient)?;
    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::FeeRecipientUpdated {
            previousRecipient: previous,
            newRecipient: recipient,
        }
        .to_log_data(),
    });
    Ok(Bytes::new())
}

/// `getFeeRecipient() returns (address stored, address effective)` (Q29): `stored` is what
/// [`run_set_fee_recipient`] stored (zero = none set), `effective` the recipient every fee credit
/// resolves — `stored`, else the admin; zero only while neither is set. Both, because the
/// effective one alone cannot tell "unset" (follows the admin across `acceptAdmin`, Q31) from
/// "explicitly set to the current admin" (stays with that address).
pub fn run_get_fee_recipient<H: PerpHost>(
    input_bytes: &[u8],
    context: &mut H,
) -> Result<Bytes, PerpError> {
    getFeeRecipientCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("getFeeRecipient: invalid calldata"))?;
    let (stored, effective) = storage::load_fee_recipient_stored_and_effective(context)?;
    Ok(Bytes::from(getFeeRecipientCall::abi_encode_returns(&getFeeRecipientReturn {
        stored,
        effective,
    })))
}

#[cfg(test)]
mod tests;
