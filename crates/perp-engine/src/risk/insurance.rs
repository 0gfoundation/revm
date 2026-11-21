//! The insurance fund: admin deposit / withdraw and the balance read.

use super::*;

// ── Insurance Fund ────────────────────────────────────────────────────────────

/// `depositInsuranceFund(uint64 amount)` — admin only.
/// Debits `amount` from the admin's perp wallet and credits it to the insurance fund.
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

    let delta = checked_u64_to_i64(args.amount, "depositInsuranceFund: delta")?;
    let old_balance = storage::load_insurance_fund(context)?;
    let new_balance = old_balance
        .checked_add(args.amount)
        .ok_or_else(|| perp_err("depositInsuranceFund: balance overflow"))?;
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

/// `withdrawInsuranceFund(uint64 amount)` — admin only.
/// Withdraws `amount` from the insurance fund back to the admin's perp wallet.
pub fn run_withdraw_insurance_fund<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = withdrawInsuranceFundCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("withdrawInsuranceFund: invalid calldata"))?;

    require_admin(caller, context)?;

    if args.amount == 0 {
        return Err(perp_err("withdrawInsuranceFund: amount must be > 0"));
    }

    let delta = checked_u64_to_i64(args.amount, "withdrawInsuranceFund: delta")?;
    let balance = storage::load_insurance_fund(context)?;
    if args.amount > balance {
        return Err(perp_err(
            "withdrawInsuranceFund: amount exceeds fund balance",
        ));
    }
    let new_balance = balance - args.amount;
    storage::save_insurance_fund(context, new_balance)?;

    let mut account = storage::load_account(context, caller)?;
    account.credit_perp(args.amount)?;
    // `InsuranceClear` — see `depositInsuranceFund`.
    storage::save_account(context, caller, account, AccountUpdateReason::InsuranceClear)?;

    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::InsuranceFundChanged {
            delta: -delta,
            newBalance: new_balance,
        }
        .to_log_data(),
    });

    Ok(Bytes::new())
}

/// `getInsuranceFund()` — returns the current insurance fund balance.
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

/// Routes position **bad debt** — a realized loss beyond the position's own margin —
/// directly to the Insurance Fund, WITHOUT touching any wallet (isolated margin).
///
/// The IF balance is reduced by as much of `bad_debt` as it can cover; any uncovered
/// remainder is socialized bad debt (logged via `InsuranceFundDepleted`). Unlike the
/// old `resolve_maker_wallet_deficit`, this does NOT credit a wallet — the loss was
/// already contained to the position's margin in `apply_position_fill`, so the wallet
/// is never involved. Shared by every close path (maker fill, taker fill, liquidation).
///
/// TOTAL beyond the storage layer: it runs after the caller's writes (the match flush, the end of
/// an ADL), inside the liquidation sweep among them, so nothing past the fund write may fail. The
/// absorbed amount is a `u64` and the row's `delta` an `int64`, so it is published in pieces of at
/// most `2^63` (a negative `delta` reaches `i64::MIN`), each row with the balance after it: one row
/// whenever `absorbed ≤ 2^63`, as always; two past it. Bad debt gets past `2^63` on an ISOLATED
/// insolvent close whose credit is past `i64` (`apply_position_fill`), and the fund absorbs that
/// much once it holds `2^63` — a state admin deposits can reach. The amount used to be narrowed
/// to `i64` AFTER the fund write: the sweep's `panic!`, a commit-only #23 write-then-revert on a
/// user's own close or a taker's fill (review 2026-11-21, round 3).
pub(crate) fn absorb_bad_debt_into_insurance_fund<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    bad_debt: u64,
) -> Result<(), PerpError> {
    if bad_debt == 0 {
        return Ok(());
    }
    let (absorbed, remaining) = storage::absorb_from_insurance_fund(context, bad_debt)?;
    if absorbed > 0 {
        let new_if_balance = storage::load_insurance_fund(context)?;
        // `new_if_balance + left ≤` the balance before the absorption, a `u64`.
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
                    newBalance: new_if_balance + left,
                }
                .to_log_data(),
            });
        }
    }
    if remaining > 0 {
        context.log(Log {
            address: PERP_DEX_ADDRESS,
            data: IPerpDex::InsuranceFundDepleted {
                marketId: market_id,
                badDebt: remaining,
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
    fn absorb(fund: u64, bad_debt: u64) -> (u64, Vec<(i64, u64)>, Vec<u64>) {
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
        (storage::load_insurance_fund(&mut h).unwrap(), changed, depleted)
    }

    /// **An absorption past `2^63` is published in two rows** (review 2026-11-21, round 3). The
    /// `int64` delta holds a negative `2^63` (`i64::MIN`) and no more; the amount used to be
    /// narrowed to `i64` after the fund write and refused there ("settlement: bad-debt IF
    /// absorption: value exceeds i64::MAX"). One row at or under `2^63`, the same row as before
    /// wherever that narrowing held; each piece's row carries the balance after it.
    #[test]
    fn an_absorption_past_2_63_is_published_in_two_rows() {
        const H: u64 = 1 << 63;
        let max = i64::MAX as u64;
        // Unchanged: at most `i64::MAX`, one row; nothing absorbed, no row; past the fund, the
        // rest `InsuranceFundDepleted`.
        assert_eq!(absorb(100, 30), (70, vec![(-30, 70)], vec![]));
        assert_eq!(absorb(0, 30), (0, vec![], vec![30]));
        assert_eq!(absorb(20, 30), (0, vec![(-20, 0)], vec![10]));
        assert_eq!(absorb(u64::MAX, max), (H, vec![(-i64::MAX, H)], vec![]));
        assert_eq!(absorb(u64::MAX, 0), (u64::MAX, vec![], vec![]));
        // `2^63`: one row at `i64::MIN` (it used to be refused).
        assert_eq!(absorb(u64::MAX, H), (max, vec![(i64::MIN, max)], vec![]));
        assert_eq!(absorb(H, u64::MAX), (0, vec![(i64::MIN, 0)], vec![max]));
        // Past `2^63`: `2^63` first, then the rest.
        let two = vec![(i64::MIN, max), (-1, max - 1)];
        assert_eq!(absorb(u64::MAX, H + 1), (max - 1, two, vec![]));
        assert_eq!(absorb(H + 5, u64::MAX), (0, vec![(i64::MIN, 5), (-5, 0)], vec![max - 5]));
        assert_eq!(absorb(u64::MAX, u64::MAX), (0, vec![(i64::MIN, max), (-i64::MAX, 0)], vec![]));
        // The review's state: a fund of `2^63` and a bad debt of 9,227,983,721,048,813,607.
        let bad = 9_227_983_721_048_813_607;
        assert_eq!(absorb(H, bad), (0, vec![(i64::MIN, 0)], vec![bad - H]));
        let fund = H + 1_000_000;
        let two = vec![(i64::MIN, 1_000_000), (-1_000_000, 0)];
        assert_eq!(absorb(fund, bad), (0, two, vec![bad - fund]));
    }
}
