//! Admin roles: the admin's ownership, the market-manager role, the oracle address and the
//! guardian address.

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
/// IS "no nomination", stored as an absent `padm`. No address is refused: a self-nomination is
/// harmless (accepting it changes nothing), and one that can never accept (this precompile, the
/// vault, a derived sub-account) only leaves the current admin in place until it nominates again.
/// Always records and always emits `AdminTransferStarted(admin, newAdmin)` (an alert source).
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
    storage::save_pending_admin(context, args.newAdmin)?;
    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::AdminTransferStarted { currentAdmin: current, pendingAdmin: args.newAdmin }
            .to_log_data(),
    });
    Ok(Bytes::new())
}

/// `acceptAdmin()` — step two: the nominee takes the admin role from its own address, the
/// nomination is cleared, and `AdminTransferred(previous, caller)` is emitted. The fee recipient is
/// the admin, so it moves here too. A pending vault change survives the handover (Q19).
///
/// THE ORDER OF THE TWO CHECKS IS LOAD-BEARING (Q7): "is anyone nominated" comes BEFORE "is it the
/// caller". The other way round, an `eth_call` without `from` (caller = 0) while nobody is
/// nominated (pending = 0) would match and set the admin to ZERO — and `initAdmin` only asks
/// whether the admin is zero, so the role would be open to whoever calls it first.
pub fn run_accept_admin<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    acceptAdminCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("acceptAdmin: invalid calldata"))?;

    let pending = storage::load_pending_admin(context)?;
    if pending == Address::ZERO {
        return Err(perp_err("acceptAdmin: no admin transfer pending"));
    }
    if caller != pending {
        return Err(perp_err("acceptAdmin: caller is not the pending admin"));
    }
    let previous = storage::load_admin(context)?;

    // ── APPLY ──
    storage::save_admin(context, caller)?;
    storage::save_pending_admin(context, Address::ZERO)?;
    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::AdminTransferred { previousAdmin: previous, newAdmin: caller }
            .to_log_data(),
    });
    Ok(Bytes::new())
}

/// `getPendingAdmin() returns (address pendingAdmin)` — the nominee; zero while none.
pub fn run_get_pending_admin<H: PerpHost>(
    input_bytes: &[u8],
    context: &mut H,
) -> Result<Bytes, PerpError> {
    getPendingAdminCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("getPendingAdmin: invalid calldata"))?;
    let pending = storage::load_pending_admin(context)?;
    Ok(Bytes::from(getPendingAdminCall::abi_encode_returns(&pending)))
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

#[cfg(test)]
mod tests;
