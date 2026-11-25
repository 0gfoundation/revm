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

    // Cannot fail: `debit_perp` above already refused an `amount` past `i64::MAX`.
    let delta = checked_u64_to_i64(args.amount, "depositInsuranceFund: delta")?;
    // EXACT: the fund is a `u128`. As a `u64` this was a `checked_add` refusing AFTER the admin
    // wallet's debit was written (and that wallet's own counterparty is this fund).
    let new_balance = storage::load_insurance_fund(context)? + u128::from(args.amount);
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
    let amount = u128::from(args.amount);
    if amount > balance {
        return Err(perp_err(
            "withdrawInsuranceFund: amount exceeds fund balance",
        ));
    }
    let new_balance = balance - amount;
    // The admin wallet's credit is validated on the copy BEFORE the fund write: `credit_perp`
    // refuses a wallet the credit would take past `i64::MAX`, and the fee sink credits the admin
    // (fee recipient) uncapped, so that refusal is reachable. It used to come after the fund write,
    // which under commit-only (before the undo backstop) kept the fund's debit with no matching
    // credit on the reverted call.
    let mut account = storage::load_account(context, caller)?;
    account.credit_perp(args.amount)?;
    storage::save_insurance_fund(context, new_balance)?;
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

/// `getInsuranceFund()` — returns the current insurance fund balance (`uint128`).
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
/// most `2^63` (a negative `delta` reaches `i64::MIN`), each row with the (`uint128`) balance after
/// it: one row whenever `absorbed ≤ 2^63`, as always; two past it. Bad debt gets past `2^63` on an
/// ISOLATED insolvent close whose credit is past `i64` (`apply_position_fill`), and the fund
/// absorbs that much once it holds `2^63` — a state admin deposits can reach. The amount used to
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
    let (absorbed, remaining) = storage::absorb_from_insurance_fund(context, bad_debt)?;
    if absorbed > 0 {
        let new_if_balance = storage::load_insurance_fund(context)?;
        // `new_if_balance + left ≤` the balance before the absorption: exact in `u128`.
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
                    newBalance: new_if_balance + u128::from(left),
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
    fn absorb(fund: u128, bad_debt: u64) -> (u128, Vec<(i64, u128)>, Vec<u64>) {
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
        // `i64::MAX`, as a `u64`.
        let max = u64::MAX >> 1;
        let w = |v: u64| u128::from(v);
        // Unchanged: at most `i64::MAX`, one row; nothing absorbed, no row; past the fund, the
        // rest `InsuranceFundDepleted`.
        assert_eq!(absorb(100, 30), (70, vec![(-30, 70)], vec![]));
        assert_eq!(absorb(0, 30), (0, vec![], vec![30]));
        assert_eq!(absorb(20, 30), (0, vec![(-20, 0)], vec![10]));
        assert_eq!(absorb(w(u64::MAX), max), (w(H), vec![(-i64::MAX, w(H))], vec![]));
        assert_eq!(absorb(w(u64::MAX), 0), (w(u64::MAX), vec![], vec![]));
        // `2^63`: one row at `i64::MIN` (it used to be refused).
        assert_eq!(absorb(w(u64::MAX), H), (w(max), vec![(i64::MIN, w(max))], vec![]));
        assert_eq!(absorb(w(H), u64::MAX), (0, vec![(i64::MIN, 0)], vec![max]));
        // Past `2^63`: `2^63` first, then the rest.
        let two = vec![(i64::MIN, w(max)), (-1, w(max - 1))];
        assert_eq!(absorb(w(u64::MAX), H + 1), (w(max - 1), two, vec![]));
        assert_eq!(absorb(w(H + 5), u64::MAX), (0, vec![(i64::MIN, 5), (-5, 0)], vec![max - 5]));
        let two = vec![(i64::MIN, w(max)), (-i64::MAX, 0)];
        assert_eq!(absorb(w(u64::MAX), u64::MAX), (0, two, vec![]));
        // The review's state: a fund of `2^63` and a bad debt of 9,227,983,721,048,813,607.
        let bad = 9_227_983_721_048_813_607;
        assert_eq!(absorb(w(H), bad), (0, vec![(i64::MIN, 0)], vec![bad - H]));
        let fund = H + 1_000_000;
        let two = vec![(i64::MIN, 1_000_000), (-1_000_000, 0)];
        assert_eq!(absorb(w(fund), bad), (0, two, vec![bad - fund]));
    }

    /// **A fund past `u64::MAX` absorbs exactly** (T1: the fund is a `u128`). It covers any `u64`
    /// bad debt in full, and each row's `uint128 newBalance` carries the exact balance after it.
    #[test]
    fn a_fund_past_u64_absorbs_exactly_and_publishes_the_exact_balance() {
        const H: u64 = 1 << 63;
        let big = u128::from(u64::MAX) + 10;
        assert_eq!(absorb(big, 30), (big - 30, vec![(-30, big - 30)], vec![]));
        // `u64::MAX` of bad debt: all of it absorbed, in the two `2^63` pieces, nothing depleted.
        let two = vec![(i64::MIN, u128::from(H) + 9), (-i64::MAX, 10)];
        assert_eq!(absorb(big, u64::MAX), (10, two, vec![]));
    }
}
