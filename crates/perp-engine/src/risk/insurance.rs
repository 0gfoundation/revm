//! The insurance fund: the admin deposit, the 72-hour withdrawal, the balance read, and the
//! absorption of bad debt.
//!
//! The fund is SIGNED (owner decision O15, `docs/perpdex-vault-custody-spec.md` §11): an
//! absorption takes the WHOLE deficit, and what the fund could not cover leaves it below zero — the
//! on-chain record of the uncovered shortfall, which every later inflow (a deposit, a clearance
//! fee) fills first. Nothing but the withdrawal reads its sign (A-4), so a negative fund stops
//! nothing. Every write is `i128` SATURATING with a `debug_assert!` on the bound (Q23): the
//! writers stay TOTAL, and the bound needs some `2^64` operations to reach.
//!
//! A withdrawal waits [`crate::types::ADMIN_DELAY_SECS`] (72 h, owner decision O16): the admin
//! PROPOSES an amount, the admin or the guardian may cancel it, and the admin AT EXECUTION — the
//! caller, who receives it — executes it from `executable_at` through `expires_at` (7 days later,
//! Q27). One is pending at a time (`pifw`); a new proposal replaces it and restarts the clock
//! (Q29). Unaffected by the withdrawal pause and every trading status (Q32), and not cancelled by
//! an admin handover (Q31). All writes are ordinary (non-sticky) journaled writes.

use super::*;
use crate::{
    interface::IPerpDex::{
        cancelInsuranceFundWithdrawalCall, executeInsuranceFundWithdrawalCall,
        getPendingInsuranceFundWithdrawalCall, getPendingInsuranceFundWithdrawalReturn,
        proposeInsuranceFundWithdrawalCall,
    },
    types::{admin_delay_executable_at, PendingIfWithdrawal},
};

// ── Insurance Fund ────────────────────────────────────────────────────────────

/// The fund after crediting `amount` to `fund`: `i128` saturating (Q23). Every credit is at most
/// `i64::MAX` (the admin deposit's and the clearance fee's per-operation bound), so `i128::MAX`
/// takes some `2^64` of them — the `debug_assert!` marks the bound as unreachable.
pub(crate) fn fund_plus(fund: i128, amount: u64) -> i128 {
    let next = fund.saturating_add(i128::from(amount));
    debug_assert!(
        fund.checked_add(i128::from(amount)) == Some(next),
        "insurance fund saturated crediting {amount}"
    );
    next
}

/// `depositInsuranceFund(uint64 amount)` — admin only.
/// Debits `amount` from the admin's perp wallet and credits it to the insurance fund. A NEGATIVE
/// fund is filled first (O15) — nothing to do for that: the credit is a plain addition.
pub fn run_deposit_insurance_fund<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = depositInsuranceFundCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("depositInsuranceFund: invalid calldata"))?;

    require_admin(caller, context)?;

    if args.amount == 0 {
        return Err(perp_err("depositInsuranceFund: amount must be > 0"));
    }

    let mut account = storage::load_account(context, caller)?;
    // Derived money-out gate — a pure cash-out, see `addPositionMargin` / `transferFromPerp`.
    let available = crate::margin::view::derived_withdrawable_balance(context, caller)?;
    if !crate::margin::view::derived_can_afford(available, args.amount as i128) {
        return Err(perp_err(
            "depositInsuranceFund: insufficient perp wallet balance",
        ));
    }
    account.debit_perp(args.amount)?;
    // `InsuranceClear` — the admin wallet's counterparty is the insurance fund, same as the
    // liquidation clearance fee. Only the direction differs.
    storage::save_account(context, caller, account, AccountUpdateReason::InsuranceClear)?;

    // Cannot fail: `debit_perp` above already refused an `amount` past `i64::MAX`.
    let delta = checked_u64_to_i64(args.amount, "depositInsuranceFund: delta")?;
    // TOTAL (Q23): `i128` saturating, which cannot bind — so the addition may follow the wallet
    // write without a write-then-refuse.
    let new_balance = fund_plus(storage::load_insurance_fund(context)?, args.amount);
    storage::save_insurance_fund(context, new_balance)?;

    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::InsuranceFundChanged {
            delta,
            newBalance: new_balance,
        }
        .to_log_data(),
    });

    Ok(Bytes::new())
}

/// `proposeInsuranceFundWithdrawal(uint64 amount)` — admin only; starts (or restarts) the 72-hour
/// timelock of moving `amount` from the fund to the admin's perp wallet (O16).
///
/// Checked in the spec's order (§12.2, Q28), every reject before the first write — so a refused
/// re-proposal leaves the pending withdrawal and the log untouched (Q29): the calldata, the admin
/// gate, `amount > 0`, `amount ≤ i64::MAX` (`credit_perp` would refuse more at execution), a
/// POSITIVE fund (a negative one is the uncovered shortfall, O15), and `amount ≤` the fund. A
/// pending withdrawal — expired or not — is replaced: its `InsuranceFundWithdrawalCancelled` comes
/// first (Q29), so every proposal ends in at most one cancel or one execution.
pub fn run_propose_insurance_fund_withdrawal<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = proposeInsuranceFundWithdrawalCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("proposeInsuranceFundWithdrawal: invalid calldata"))?;

    require_admin(caller, context)?;

    let amount = args.amount;
    if amount == 0 {
        return Err(perp_err("proposeInsuranceFundWithdrawal: amount must be > 0"));
    }
    if i64::try_from(amount).is_err() {
        return Err(perp_err("proposeInsuranceFundWithdrawal: amount must be <= i64::MAX"));
    }
    let fund = storage::load_insurance_fund(context)?;
    if fund <= 0 {
        return Err(perp_err("proposeInsuranceFundWithdrawal: fund balance is not positive"));
    }
    if i128::from(amount) > fund {
        return Err(perp_err("proposeInsuranceFundWithdrawal: amount exceeds fund balance"));
    }
    let replaced = storage::load_pending_if_withdrawal(context)?;
    let executable_at = admin_delay_executable_at(context.timestamp());
    let pending = PendingIfWithdrawal { amount, executable_at };

    // ── APPLY ──
    storage::save_pending_if_withdrawal(context, Some(&pending))?;
    if let Some(old) = replaced {
        context.log(Log {
            address: PERP_DEX_ADDRESS,
            data: IPerpDex::InsuranceFundWithdrawalCancelled { amount: old.amount, by: caller }
                .to_log_data(),
        });
    }
    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::InsuranceFundWithdrawalProposed {
            amount,
            executableAt: pending.executable_at,
            expiresAt: pending.expires_at(),
        }
        .to_log_data(),
    });
    Ok(Bytes::new())
}

/// `cancelInsuranceFundWithdrawal()` — admin or guardian. Clears the pending withdrawal and emits
/// `InsuranceFundWithdrawalCancelled(amount, caller)`; with none pending it is a success that
/// writes and logs nothing (Q29: the admin and the guardian may both press it).
pub fn run_cancel_insurance_fund_withdrawal<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    cancelInsuranceFundWithdrawalCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("cancelInsuranceFundWithdrawal: invalid calldata"))?;

    require_admin_or_guardian(caller, context)?;

    let Some(pending) = storage::load_pending_if_withdrawal(context)? else {
        return Ok(Bytes::new());
    };

    // ── APPLY ──
    storage::save_pending_if_withdrawal(context, None)?;
    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::InsuranceFundWithdrawalCancelled { amount: pending.amount, by: caller }
            .to_log_data(),
    });
    Ok(Bytes::new())
}

/// `executeInsuranceFundWithdrawal()` — admin only (Q26), from `executable_at` through
/// `expires_at` inclusive (Q27). Moves the pending amount from the fund to the CALLER's perp
/// wallet — the admin at execution, not the proposer (O16) — and clears the pending withdrawal.
///
/// Validate-then-apply (§12.3), every reject before the first write so the pending withdrawal is
/// KEPT (B-6): the admin, the pending withdrawal, the clock, the fund (`amount ≤` it — a fund at or
/// below zero, or one an absorption shrank since the proposal, refuses), and the admin wallet's
/// credit on a COPY (`credit_perp` refuses one past `MAX_PERP_WALLET_BALANCE`: the fee sink credits
/// the admin uncapped). Events in the fixed order of Q30: `InsuranceFundChanged(−amount, …)` FIRST
/// (an off-chain shadow ledger recognises the admin's fund operations by it), then
/// `InsuranceFundWithdrawalExecuted`, then — at the end of the call — the admin's
/// `AccountBalanceChanged` (`INSURANCE_CLEAR`).
pub fn run_execute_insurance_fund_withdrawal<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    executeInsuranceFundWithdrawalCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("executeInsuranceFundWithdrawal: invalid calldata"))?;

    require_admin(caller, context)?;

    let pending = storage::load_pending_if_withdrawal(context)?
        .ok_or_else(|| perp_err("executeInsuranceFundWithdrawal: no withdrawal pending"))?;
    let now = context.timestamp();
    if now < pending.executable_at {
        return Err(perp_err("executeInsuranceFundWithdrawal: the 72-hour delay has not passed"));
    }
    // Q27: the window is inclusive of `expires_at`.
    if now > pending.expires_at() {
        return Err(perp_err("executeInsuranceFundWithdrawal: the withdrawal has expired"));
    }
    let amount = pending.amount;
    let fund = storage::load_insurance_fund(context)?;
    if i128::from(amount) > fund {
        return Err(perp_err("executeInsuranceFundWithdrawal: amount exceeds fund balance"));
    }
    // The admin wallet's credit, validated on the copy BEFORE any write (it refuses an amount past
    // `i64::MAX` too, which the proposal already did).
    let mut account = storage::load_account(context, caller)?;
    account.credit_perp(amount)?;
    // `0 < amount ≤ i64::MAX` here (`credit_perp` passed), so the negation is exact.
    let delta = i64::try_from(amount).map(|a| -a).unwrap_or(i64::MIN);
    // `0 ≤ fund − amount`: exact.
    let new_balance = fund - i128::from(amount);

    // ── APPLY ──
    storage::save_insurance_fund(context, new_balance)?;
    storage::save_pending_if_withdrawal(context, None)?;
    // `InsuranceClear` — see `depositInsuranceFund`.
    storage::save_account(context, caller, account, AccountUpdateReason::InsuranceClear)?;
    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::InsuranceFundChanged { delta, newBalance: new_balance }.to_log_data(),
    });
    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::InsuranceFundWithdrawalExecuted { admin: caller, amount }.to_log_data(),
    });
    Ok(Bytes::new())
}

/// `getPendingInsuranceFundWithdrawal() returns (uint64 amount, uint64 executableAt, uint64
/// expiresAt)` — `(0, 0, 0)` while none is pending. One that expired untouched is still returned;
/// the caller compares `expiresAt` with the block time.
pub fn run_get_pending_insurance_fund_withdrawal<H: PerpHost>(
    input_bytes: &[u8],
    context: &mut H,
) -> Result<Bytes, PerpError> {
    getPendingInsuranceFundWithdrawalCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("getPendingInsuranceFundWithdrawal: invalid calldata"))?;
    let ret = match storage::load_pending_if_withdrawal(context)? {
        None => {
            getPendingInsuranceFundWithdrawalReturn { amount: 0, executableAt: 0, expiresAt: 0 }
        }
        Some(p) => getPendingInsuranceFundWithdrawalReturn {
            amount: p.amount,
            executableAt: p.executable_at,
            expiresAt: p.expires_at(),
        },
    };
    Ok(Bytes::from(getPendingInsuranceFundWithdrawalCall::abi_encode_returns(&ret)))
}

/// `getInsuranceFund()` — returns the current insurance fund balance (`int128`; negative = the
/// uncovered shortfall, O15).
pub fn run_get_insurance_fund<H: PerpHost>(
    input_bytes: &[u8],
    context: &mut H,
) -> Result<Bytes, PerpError> {
    getInsuranceFundCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("getInsuranceFund: invalid calldata"))?;
    let balance = storage::load_insurance_fund(context)?;
    Ok(Bytes::from(getInsuranceFundCall::abi_encode_returns(
        &balance,
    )))
}

/// Routes position **bad debt** — a realized loss beyond the position's own margin — directly to
/// the Insurance Fund, WITHOUT touching any wallet (isolated margin).
///
/// The fund absorbs ALL of `bad_debt` (O15): whatever its balance did not cover leaves it below
/// zero, the on-chain record of the shortfall — nothing is socialised. Every absorption is
/// published in full as `InsuranceFundChanged` rows (a fund already at or below zero included);
/// `InsuranceFundDepleted(market, d − min(d, max(0, before)))` follows when the absorption took
/// the fund below zero or deeper (Q22). Unlike the old `resolve_maker_wallet_deficit`, this does
/// NOT credit a wallet — the loss was already contained to the position's margin in
/// `apply_position_fill`, so the wallet is never involved. Shared by every close path (maker fill,
/// taker fill, liquidation), ADL's shortfalls and the silo floor's excess.
///
/// TOTAL beyond the storage layer: it runs after the caller's writes (the match flush, the end of
/// an ADL), inside the liquidation sweep among them, so nothing past the fund write may fail. The
/// absorbed amount is a `u64` and the row's `delta` an `int64`, so it is published in pieces of at
/// most `2^63` (a negative `delta` reaches `i64::MIN`), each row with the (`int128`) balance after
/// it: one row whenever `bad_debt ≤ 2^63`, as always; two past it. Bad debt gets past `2^63` on an
/// ISOLATED insolvent close whose credit is past `i64` (`apply_position_fill`). The amount used to
/// be narrowed to `i64` AFTER the fund write: the sweep's `panic!` (under T4 it would be the
/// candidate's skip and quarantine), a write-then-revert (then a commit-only leak, now a
/// validate-then-apply violation the undo backstop rolls back) on a user's own close or a taker's
/// fill (review 2026-11-21, round 3).
pub(crate) fn absorb_bad_debt_into_insurance_fund<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    bad_debt: u64,
) -> Result<(), PerpError> {
    if bad_debt == 0 {
        return Ok(());
    }
    let (absorbed, uncovered) = storage::absorb_from_insurance_fund(context, bad_debt)?;
    let new_if_balance = storage::load_insurance_fund(context)?;
    // `new_if_balance + left ≤` the balance before the absorption: exact in `i128` (short of the
    // unreachable saturation `absorb_from_insurance_fund` asserts against).
    let mut left = absorbed;
    while left > 0 {
        let piece = left.min(1 << 63);
        left -= piece;
        context.log(Log {
            address: PERP_DEX_ADDRESS,
            data: IPerpDex::InsuranceFundChanged {
                // `piece ≤ 2^63`; only `2^63` itself has no positive `i64`, and its negation
                // is exactly `i64::MIN`.
                delta: i64::try_from(piece).map(|p| -p).unwrap_or(i64::MIN),
                newBalance: new_if_balance.saturating_add(i128::from(left)),
            }
            .to_log_data(),
        });
    }
    if uncovered > 0 {
        context.log(Log {
            address: PERP_DEX_ADDRESS,
            data: IPerpDex::InsuranceFundDepleted {
                marketId: market_id,
                badDebt: uncovered,
            }
            .to_log_data(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod absorption_tests {
    use crate::interface::IPerpDex::{InsuranceFundChanged, InsuranceFundDepleted};
    use crate::{storage, InMemoryHost};
    use alloy_sol_types::SolEvent;

    /// `(fund after, [(delta, newBalance)], [badDebt])` of absorbing `bad_debt` from `fund`.
    fn absorb(fund: i128, bad_debt: u64) -> (i128, Vec<(i64, i128)>, Vec<u64>) {
        let mut h = InMemoryHost::new(1);
        storage::save_insurance_fund(&mut h, fund).unwrap();
        h.logs.clear();
        super::absorb_bad_debt_into_insurance_fund(&mut h, 7, bad_debt).unwrap();
        let rows = |sig| h.logs.iter().filter(move |l| l.data.topics().first() == Some(sig));
        let changed = rows(&InsuranceFundChanged::SIGNATURE_HASH)
            .map(|l| InsuranceFundChanged::decode_raw_log(l.data.topics(), &l.data.data).unwrap())
            .map(|e| (e.delta, e.newBalance))
            .collect();
        let depleted = rows(&InsuranceFundDepleted::SIGNATURE_HASH)
            .map(|l| InsuranceFundDepleted::decode_raw_log(l.data.topics(), &l.data.data).unwrap())
            .map(|e| (e.marketId, e.badDebt))
            .inspect(|&(m, _)| assert_eq!(m, 7))
            .map(|(_, b)| b)
            .collect();
        // Depleted always follows the Changed rows.
        let order: Vec<_> = h.logs.iter().map(|l| l.data.topics()[0]).collect();
        if let Some(d) = order.iter().position(|t| *t == InsuranceFundDepleted::SIGNATURE_HASH) {
            assert!(order[..d].iter().all(|t| *t == InsuranceFundChanged::SIGNATURE_HASH));
        }
        (storage::load_insurance_fund(&mut h).unwrap(), changed, depleted)
    }

    /// **The spec's four rows (§11.2, `d = 30`):** the fund takes the WHOLE deficit whatever it
    /// held, publishes it in full, and `InsuranceFundDepleted` reports the part the positive
    /// balance before it did not cover — `d − min(d, max(0, b))` (Q22). The third row used to be
    /// `(0, [], [30])`: no `InsuranceFundChanged` at all on an empty fund.
    #[test]
    fn the_fund_absorbs_every_deficit_in_full_and_goes_negative() {
        assert_eq!(absorb(50, 30), (20, vec![(-30, 20)], vec![]));
        assert_eq!(absorb(10, 30), (-20, vec![(-30, -20)], vec![20]));
        assert_eq!(absorb(0, 30), (-30, vec![(-30, -30)], vec![30]));
        assert_eq!(absorb(-20, 30), (-50, vec![(-30, -50)], vec![30]));
        // Exactly covered: no Depleted. Nothing to absorb: nothing written or published.
        assert_eq!(absorb(30, 30), (0, vec![(-30, 0)], vec![]));
        assert_eq!(absorb(-5, 0), (-5, vec![], vec![]));
    }

    /// **An absorption past `2^63` is published in two rows** (review 2026-11-21, round 3). The
    /// `int64` delta holds a negative `2^63` (`i64::MIN`) and no more; each piece's row carries
    /// the balance after it — negative where the fund went below zero.
    #[test]
    fn an_absorption_past_2_63_is_published_in_two_rows() {
        const H: u64 = 1 << 63;
        // `i64::MAX`, as a `u64`.
        let max = u64::MAX >> 1;
        let w = |v: u64| i128::from(v);
        assert_eq!(absorb(100, 30), (70, vec![(-30, 70)], vec![]));
        assert_eq!(absorb(w(u64::MAX), max), (w(H), vec![(-i64::MAX, w(H))], vec![]));
        assert_eq!(absorb(w(u64::MAX), 0), (w(u64::MAX), vec![], vec![]));
        // `2^63`: one row at `i64::MIN`.
        assert_eq!(absorb(w(u64::MAX), H), (w(max), vec![(i64::MIN, w(max))], vec![]));
        // A fund of `2^63` absorbing `u64::MAX`: two rows, the second below zero, and the
        // `2^63 − 1` the fund did not cover is Depleted.
        let two = vec![(i64::MIN, 0), (-i64::MAX, -w(max))];
        assert_eq!(absorb(w(H), u64::MAX), (-w(max), two, vec![max]));
        // Past `2^63`: `2^63` first, then the rest.
        let two = vec![(i64::MIN, w(max)), (-1, w(max - 1))];
        assert_eq!(absorb(w(u64::MAX), H + 1), (w(max - 1), two, vec![]));
        // A fund of `2^63 + 5` absorbing `u64::MAX`: it ends at `5 − (2^63 − 1)`, and the
        // `2^63 − 1 − 5` its balance did not cover is Depleted.
        let two = vec![(i64::MIN, 5), (-i64::MAX, 5 - w(max))];
        assert_eq!(absorb(w(H + 5), u64::MAX), (5 - w(max), two, vec![max - 5]));
        let two = vec![(i64::MIN, w(max)), (-i64::MAX, 0)];
        assert_eq!(absorb(w(u64::MAX), u64::MAX), (0, two, vec![]));
        // An empty fund absorbing `u64::MAX`: all of it Depleted, in ONE `uint64` row.
        let two = vec![(i64::MIN, -w(H)), (-i64::MAX, -w(u64::MAX))];
        assert_eq!(absorb(0, u64::MAX), (-w(u64::MAX), two, vec![u64::MAX]));
        // A negative fund: the whole amount Depleted.
        let two = vec![(i64::MIN, -1 - w(H)), (-1, -2 - w(H))];
        assert_eq!(absorb(-1, H + 1), (-2 - w(H), two, vec![H + 1]));
    }

    /// **A fund past `u64::MAX` absorbs exactly**, and each row's `int128 newBalance` carries the
    /// exact balance after it.
    #[test]
    fn a_fund_past_u64_absorbs_exactly_and_publishes_the_exact_balance() {
        const H: u64 = 1 << 63;
        let big = i128::from(u64::MAX) + 10;
        assert_eq!(absorb(big, 30), (big - 30, vec![(-30, big - 30)], vec![]));
        // `u64::MAX` of bad debt: all of it covered, in the two `2^63` pieces, nothing depleted.
        let two = vec![(i64::MIN, i128::from(H) + 9), (-i64::MAX, 10)];
        assert_eq!(absorb(big, u64::MAX), (10, two, vec![]));
    }

    /// Filling the hole (§11.5): a fund at −50 takes a deposit of 30 to −20 and a clearance-fee
    /// credit of 25 to 5 — plain additions, no special case.
    #[test]
    fn inflows_fill_a_negative_fund_first() {
        let f = super::fund_plus(-50, 30);
        assert_eq!(f, -20);
        assert_eq!(super::fund_plus(f, 25), 5);
        assert_eq!(super::fund_plus(-50, 60), 10);
    }
}

#[cfg(test)]
#[path = "insurance/withdrawal_tests.rs"]
mod withdrawal_tests;
