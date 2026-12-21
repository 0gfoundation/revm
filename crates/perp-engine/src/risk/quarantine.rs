//! The liquidation quarantine's view and the admin's re-arm (v46 E,
//! `docs/perpdex-v46-spec.md` §2.6, §5.8, §6.7).
//!
//! A liquidation candidate whose attempt faulted after its checkpoint opened is QUARANTINED by the
//! sweep (T4, `crate::sweep_skip`): an ISOLATED position's `PerpPosition::liq_quarantined`, or the
//! account's `LIQ_FLAG_QUARANTINED` for its CROSS positions. The flag is meant to outlive the bug
//! only until a release fixes it; `rearmLiquidation` is the standard procedure after such a
//! release. It clears the flag the operator NAMES, and nothing else: there is no force-close, and
//! nothing is judged in the call. The next sweep that reaches the candidate (that market's next
//! push, or a drain) probes it as un-quarantined and applies the normal rules — liquidated if below
//! maintenance, left alone if healthy, re-quarantined if the fault recurs.

use super::*;
use crate::interface::IPerpDex::{
    getLiquidationQuarantineCall, getLiquidationQuarantineReturn, rearmLiquidationCall,
};
use crate::sweep_skip::SkipKind;
use crate::types::{MarginType, LIQ_FLAG_IN_LIQUIDATION, LIQ_FLAG_QUARANTINED};

/// `rearmLiquidation(address user, uint64 marketId, uint8 kind)` — admin only (spec Q64–Q68).
///
/// `kind` is `SweepItemSkipped.kind` ([`SkipKind`]), so the operator copies the `(user, marketId,
/// kind)` of a `quarantined = true` row:
///
/// * **0, ISOLATED** — clears `PerpPosition::liq_quarantined` of `(user, marketId)`
///   ([`storage::rearm_position`]); refused `rearmLiquidation: position not quarantined` unless the
///   position is non-zero, ISOLATED in force and flagged;
/// * **1, CROSS** — clears the account's `LIQ_FLAG_QUARANTINED` (bit 1) with the silent
///   `mutate_account` writer `end_flag_without_cross_position` uses; refused `rearmLiquidation:
///   account not quarantined` unless the bit is set. `marketId` must name a market and is echoed in
///   the event. Bit 0 (in liquidation) is not touched: an open episode resumes at the next sweep.
///
/// There is no fallthrough between the kinds (D4): a wrong guess is refused, never redirected to
/// the other flag. Refusals, all write-free, in order: calldata, the admin check, `unknown market`,
/// `invalid kind` (> 1), then the kind's own. Emits `LiquidationRearmed(user, marketId, kind, by)`.
///
/// Allowed under every trading status (`Unaffected`): on a halted market the sweep does not run,
/// so the re-judging waits for the resume. What it lifts at once is the cleared flag's own
/// restriction — a kind-0 re-arm lifts the position's reduce-only rule — while `-2023` and the
/// flagged-maker rule (both read through `has_liq_flags`) stay while ANY account flag remains set.
pub fn run_rearm_liquidation<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = rearmLiquidationCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("rearmLiquidation: invalid calldata"))?;
    require_admin(caller, context)?;
    if storage::load_market_ref(context, args.marketId)?.is_none() {
        return Err(perp_err("rearmLiquidation: unknown market"));
    }
    match args.kind {
        k if k == SkipKind::IsolatedLiquidation as u8 => {
            let pos = storage::load_position_ref(context, args.user, args.marketId)?;
            let isolated = crate::margin::margin_type::effective_margin_type(&pos)
                != MarginType::Crossed;
            if pos.amount == 0 || !isolated || !pos.liq_quarantined {
                return Err(perp_err("rearmLiquidation: position not quarantined"));
            }
            storage::rearm_position(context, args.user, args.marketId)?;
        }
        k if k == SkipKind::CrossLiquidation as u8 => {
            if !storage::load_account_ref(context, args.user)?.liq_quarantined() {
                return Err(perp_err("rearmLiquidation: account not quarantined"));
            }
            // Silent (`mutate_account` marks nothing): no snapshot; the event below is the record.
            storage::mutate_account(context, args.user, |a| a.liq_flags &= !LIQ_FLAG_QUARANTINED)?;
        }
        _ => return Err(perp_err("rearmLiquidation: invalid kind")),
    }

    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::LiquidationRearmed {
            user: args.user,
            marketId: args.marketId,
            kind: args.kind,
            by: caller,
        }
        .to_log_data(),
    });
    Ok(Bytes::new())
}

/// `getLiquidationQuarantine(address user) returns (bool inLiquidation, bool crossQuarantined,
/// uint64[] isolatedMarketIds)` (spec Q69) — the account's two `liq_flags` bits, and the markets of
/// its index (`umkt`, at most `MAX_USER_MARKETS`) whose position carries `lq`, ascending.
///
/// There is no global quarantine index: discovery is the `SweepItemSkipped(quarantined = true)`
/// rows, confirmed here, because a quarantine also ends SILENTLY (with its position's life, or the
/// account's last cross position). A quarantined position is non-zero, so it is in the index.
pub fn run_get_liquidation_quarantine<H: PerpHost>(
    input_bytes: &[u8],
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = getLiquidationQuarantineCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("getLiquidationQuarantine: invalid calldata"))?;
    let flags = storage::load_account_ref(context, args.user)?.liq_flags;
    let markets = storage::load_user_markets_ref(context, args.user)?;
    let mut isolated = Vec::new();
    for &market_id in markets.iter() {
        if storage::load_position_ref(context, args.user, market_id)?.liq_quarantined {
            isolated.push(market_id);
        }
    }
    isolated.sort_unstable();
    Ok(Bytes::from(getLiquidationQuarantineCall::abi_encode_returns(
        &getLiquidationQuarantineReturn {
            inLiquidation: flags & LIQ_FLAG_IN_LIQUIDATION != 0,
            crossQuarantined: flags & LIQ_FLAG_QUARANTINED != 0,
            isolatedMarketIds: isolated,
        },
    )))
}
