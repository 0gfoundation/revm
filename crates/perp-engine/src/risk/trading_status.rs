//! The emergency switches (`docs/perpdex-emergency-stop-spec.md` §6): a market's own trading
//! status, the global status, the withdrawal pause, and the one read of all of them.
//!
//! Every setter is IDEMPOTENT: the value already stored is a success that writes nothing and logs
//! nothing, so pressing a switch twice in an emergency never reverts. Every refusal (calldata,
//! role, an unknown market, a status code above 2) is decided before the single write.

use super::*;
use crate::types::TradingStatus;

/// `setMarketStatus(uint64 marketId, uint8 status)` — admin, guardian or market manager.
pub fn run_set_market_status<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = setMarketStatusCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("setMarketStatus: invalid calldata"))?;

    require_admin_or_guardian_or_market_manager(caller, context)?;

    if TradingStatus::from_code(args.status).is_none() {
        return Err(perp_err("setMarketStatus: invalid status"));
    }
    let mut market = storage::load_market(context, args.marketId)?
        .ok_or_else(|| perp_err("setMarketStatus: unknown market"))?;
    let previous = market.status;
    if previous == args.status {
        return Ok(Bytes::new());
    }

    // ── APPLY (all rejects passed) ──
    market.status = args.status;
    storage::save_market(context, &market)?;

    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::MarketStatusChanged {
            marketId: args.marketId,
            previousStatus: previous,
            newStatus: args.status,
            by: caller,
        }
        .to_log_data(),
    });
    Ok(Bytes::new())
}

/// `setGlobalStatus(uint8 status)` — admin or guardian.
pub fn run_set_global_status<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = setGlobalStatusCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("setGlobalStatus: invalid calldata"))?;

    require_admin_or_guardian(caller, context)?;

    if TradingStatus::from_code(args.status).is_none() {
        return Err(perp_err("setGlobalStatus: invalid status"));
    }
    let mut state = storage::load_global_trading_state(context)?;
    let previous = state.global_status;
    if previous == args.status {
        return Ok(Bytes::new());
    }

    // ── APPLY (all rejects passed) ──
    state.global_status = args.status;
    storage::save_global_trading_state(context, &state)?;

    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::GlobalStatusChanged {
            previousStatus: previous,
            newStatus: args.status,
            by: caller,
        }
        .to_log_data(),
    });
    Ok(Bytes::new())
}

/// `setWithdrawalsPaused(bool paused)` — admin or guardian.
///
/// PAUSING (a change from open to paused) also cancels a pending vault change in the same call
/// (`docs/perpdex-vault-custody-spec.md` Q10): `WithdrawalsPausedChanged`, then
/// `VaultChangeCancelled(newVault, caller)`. Otherwise a stolen admin key could propose, pause and
/// keep withdrawals shut for the whole 72 hours — the delay exists so users can leave. Refusing
/// only the EXECUTION while paused would not do: pausing until a second before the deadline would
/// leave users one second. Resuming touches no vault change; an insurance-fund withdrawal is never
/// touched (Q32).
pub fn run_set_withdrawals_paused<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = setWithdrawalsPausedCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("setWithdrawalsPaused: invalid calldata"))?;

    require_admin_or_guardian(caller, context)?;

    let mut state = storage::load_global_trading_state(context)?;
    if state.withdrawals_paused == args.paused {
        return Ok(Bytes::new());
    }
    // Q10: the change this pause cancels — read before the first write (validate-then-apply).
    let cancelled = if args.paused { storage::load_pending_vault_change(context)? } else { None };

    // ── APPLY (all rejects passed) ──
    state.withdrawals_paused = args.paused;
    storage::save_global_trading_state(context, &state)?;
    if cancelled.is_some() {
        storage::save_pending_vault_change(context, None)?;
    }

    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::WithdrawalsPausedChanged {
            paused: args.paused,
            by: caller,
        }
        .to_log_data(),
    });
    if let Some(change) = cancelled {
        context.log(Log {
            address: PERP_DEX_ADDRESS,
            data: IPerpDex::VaultChangeCancelled { newVault: change.new_vault, by: caller }
                .to_log_data(),
        });
    }
    Ok(Bytes::new())
}

/// `getTradingStatus(uint64 marketId) returns (uint8 marketStatus, uint8 globalStatus,
/// uint8 effectiveStatus, bool withdrawalsPaused)`
///
/// The market's own byte and the global byte are reported as stored; `effectiveStatus` is
/// `TradingStatus::effective` of the two — the status every gate reads.
pub fn run_get_trading_status<H: PerpHost>(
    input_bytes: &[u8],
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = getTradingStatusCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("getTradingStatus: invalid calldata"))?;

    let market = storage::load_market_ref(context, args.marketId)?
        .ok_or_else(|| perp_err("getTradingStatus: unknown market"))?;
    let global = storage::load_global_trading_state(context)?;

    Ok(Bytes::from(getTradingStatusCall::abi_encode_returns(
        &getTradingStatusReturn {
            marketStatus: market.status,
            globalStatus: global.global_status,
            effectiveStatus: TradingStatus::effective(market.status, global.global_status).code(),
            withdrawalsPaused: global.withdrawals_paused,
        },
    )))
}
