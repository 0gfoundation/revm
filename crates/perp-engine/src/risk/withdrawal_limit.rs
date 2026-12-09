//! The GLOBAL rolling withdrawal limit (`docs/perpdex-freeze-round-spec.md` D2, owner decision
//! F5): `setWithdrawalLimit` / `getWithdrawalLimit`, and the vault-change exemption that
//! `vaultDeposit` / `vaultWithdraw` (`account::custody`) share with the getter.
//!
//! The limit bounds the NET OUTFLOW — withdrawals minus deposits — of a rolling window (spec §10
//! H1, decided by the owner on 2026-12-09: 「改成净流出吧」; it replaces the gross reading of F5,
//! under which anyone with capital could fill the limit with deposit → withdraw loops and block
//! every withdrawal). The window is one hour × 26 buckets in one `wdlm` blob
//! ([`crate::types::WithdrawalWindow`]), each bucket holding what `vaultWithdraw` and `vaultDeposit`
//! recorded in that hour and the hour's peak net outflow. The 25 newest hours count in full; the
//! oldest, the BASE hour, counts only what came after its low — so a withdrawal counts for 24 to
//! 25 hours, a deposit that came after its hour's low for up to 26, and a deposit → withdraw loop
//! or an hour-edge straddle (deposit at `hh:59:59`, withdraw at `(hh+1):00:00`) holds nothing
//! against anybody. A withdrawal of `x` is admitted iff `max(0, W − D − P) + x ≤ limit`; so no
//! admitted withdrawal leaves the vaults more than the limit below their LOWEST point during the
//! base hour, more than 24 and at most 26 hours earlier (the type's docs carry the bound and why
//! "every 24 hours" cannot hold for any net reading). Both kinds are recorded whether or not a
//! limit is set (Q12), so setting or lowering the limit judges the last day's real net outflow at
//! once (F5: "调高、调低都立即生效"). A withdrawal past it is refused write-free with
//! [`WITHDRAWAL_LIMIT_REJECT`]; the user retries later.
//!
//! # The vault-change exemption (spec Q18)
//!
//! While a vault change is pending and not expired (`pvlt` present and `now ≤ expires_at`), the
//! limit refuses NO withdrawal. A change's safety rests on its 72 hours of open withdrawals
//! (custody spec O10 / Q10): a user who distrusts the new vault takes their balance out of the old
//! one. A limit — lowered by a stolen admin key before or after the proposal, or just an ordinary
//! one — would close that exit; the withdrawal pause is already excluded from a pending change for
//! the same reason. The cost: no rate limit during a change window (rare, planned, at most
//! 72 h + 7 d = 10 days from the proposal).
//!
//! During the exemption the window only ever TIGHTENS: a deposit is not recorded, and a withdrawal
//! is recorded only as far as the window's surplus (`D + P − W`, the credited inflow not yet
//! offset) covers it ([`crate::types::WithdrawalWindow::record_exempt_withdrawal`]). So:
//! * the exemption adds nothing to `used` — it neither raises nor lowers it — and withdrawals
//!   resume at once when it ends, by execution, cancel or expiry alike (an expired `pvlt` is never
//!   cleared on its own), instead of being frozen for up to 25 hours by what left during it;
//! * nothing done during it loosens the limit afterwards. Recording the deposits (the first
//!   net-outflow version) let a deposit → withdraw loop with capital above the limit pile up
//!   credit without bound — each deposit recorded, each withdrawal let through unrecorded — and
//!   `limit` plus all of it could leave in the 25 hours after the exemption; recording a
//!   withdrawal only up to the surplus but still the deposits would let a loop erase the window's
//!   existing net outflow, which returns as credit once those withdrawals roll out. A credit taken
//!   before the exemption is used up by the money that really left during it, so it cannot be
//!   spent twice;
//! * the guarantee holds for the custody plus the exemption's own net outflow: only what actually
//!   left during the exemption is outside it.
//!
//! The price: a deposit made during the exemption offsets nothing afterwards (stricter, for at
//! most 26 hours after the exemption ends).

use super::*;
use crate::{
    interface::IPerpDex::{
        getWithdrawalLimitCall, getWithdrawalLimitReturn, setWithdrawalLimitCall,
    },
    types::{WithdrawalWindow, WITHDRAWAL_UNLIMITED},
};

/// The refusal of a withdrawal the limit does not admit (spec Q15), verbatim. Fixed text with no
/// number, so the backend can match it (F6); the headroom is `getWithdrawalLimit`'s `remaining`.
pub(crate) const WITHDRAWAL_LIMIT_REJECT: &str =
    "vaultWithdraw: exceeds the global 24h withdrawal limit, try again later";

/// **Whether the vault-change exemption is in force at `now`** (spec Q18): a pending change that
/// has not expired — from its proposal through its `expires_at` inclusive, so also BEFORE it
/// matures. One `pvlt` read: `vaultDeposit` and `vaultWithdraw` make it every time (it decides
/// what they record), the getter only when a limit is set.
pub(crate) fn withdrawal_limit_exempt<H: PerpHost>(
    context: &mut H,
    now: u64,
) -> Result<bool, PerpError> {
    Ok(storage::load_pending_vault_change(context)?.is_some_and(|p| now <= p.expires_at()))
}

/// `setWithdrawalLimit(uint128 limit)` — admin only (spec Q13). Any value: `0` = no withdrawal at
/// all (the exemption aside; deposits do not change that — the net outflow is clamped at 0),
/// `type(uint128).max` = no limit (the default). Takes effect from the next withdrawal, judged
/// against the window's existing record — the window is NOT cleared, so a limit below the
/// window's net outflow refuses every withdrawal until old buckets roll out or deposits offset
/// it.
///
/// Always writes (the window pruned to the block time; the empty value when that leaves the
/// default state — no limit, no bucket) and always emits `WithdrawalLimitUpdated(previous, limit)`,
/// the value unchanged included. The guardian cannot call it: it has the stronger withdrawal
/// pause.
pub fn run_set_withdrawal_limit<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = setWithdrawalLimitCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("setWithdrawalLimit: invalid calldata"))?;

    require_admin(caller, context)?;

    let mut window = storage::load_withdrawal_window(context)?;
    let previous = window.limit;
    window.limit = args.limit;
    window.prune(context.timestamp());

    // ── APPLY ──
    storage::save_withdrawal_window(context, &window)?;
    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::WithdrawalLimitUpdated { previousLimit: previous, newLimit: args.limit }
            .to_log_data(),
    });
    Ok(Bytes::new())
}

/// `getWithdrawalLimit() returns (uint128 limit, uint128 usedInWindow, uint128 remaining)` (spec
/// Q14, §10 H1). `limit` is `type(uint128).max` while none is set; `usedInWindow` is the window's
/// NET OUTFLOW at the block time, `max(0, withdrawn − deposited − base-hour peak)` — the amount
/// the limit counts (pruned in memory, nothing written; a bucket newer than the block time — an
/// `eth_call` at an older one — counts its withdrawals, not its deposits). It CAN exceed `limit`:
/// once deposits leave the window before the withdrawals they offset, or after the limit is
/// lowered. `remaining` is `type(uint128).max` while there is no limit or the vault-change
/// exemption is in force (it reads `pvlt` for that, only when a limit is set), else
/// `max(limit − usedInWindow, 0)` — the largest withdrawal the limit admits now, never above the
/// limit, 0 while `usedInWindow ≥ limit`.
pub fn run_get_withdrawal_limit<H: PerpHost>(
    input_bytes: &[u8],
    context: &mut H,
) -> Result<Bytes, PerpError> {
    getWithdrawalLimitCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("getWithdrawalLimit: invalid calldata"))?;
    let now = context.timestamp();
    let window: WithdrawalWindow = storage::load_withdrawal_window(context)?;
    let remaining = if window.limit != WITHDRAWAL_UNLIMITED && withdrawal_limit_exempt(context, now)?
    {
        WITHDRAWAL_UNLIMITED
    } else {
        window.remaining(now)
    };
    Ok(Bytes::from(getWithdrawalLimitCall::abi_encode_returns(&getWithdrawalLimitReturn {
        limit: window.limit,
        usedInWindow: window.used(now),
        remaining,
    })))
}

#[cfg(test)]
mod tests;
