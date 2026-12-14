//! Negative-balance clearance (cross margin P3; owner decisions Q8 and R4) — Binance's
//! `INSURANCE_CLEAR`.
//!
//! A cross wallet may go below zero (a cross loss settles into it whatever its sign — see
//! `types::UserAccount::perp_wallet_balance`), and so may an isolated-only one, by the part of a
//! maker commission that neither the wallet's headroom nor the fill's opening margin can pay —
//! chiefly a pure close whose proceeds an insolvent close ate (the residue of
//! `trading::settlement::split_fee`, the route v44 already had; a v45 flip's closing-leg share is
//! paid only out of the wallet's headroom beyond the new silo, and not at all for a maker with a
//! cross position or another order in the market, so it never adds to it). While the account holds
//! ANY position that deficit
//! is a receivable: the account's other positions may still close in profit, an isolated silo will
//! hand its close credit back to this very wallet, and `A < 0` / `X = 0` keep every taker open,
//! every new rest and every outflow shut in the meantime — and an order resting from before cannot
//! open on it either: a maker fill that opens needs cash at hand, cross as isolated
//! (`trading::settlement::settle_maker_fill_core`; so a cleared wallet, at 0, opens nothing until
//! money comes in). Binance's rule for clearing it (cross report §1.6 item 9, F23)
//! is the account holding NO open position, cross or isolated; we apply it at the moment that first
//! becomes true — the end of the call that closed the last one (deviation D6: no ten-minute timer
//! on chain), whatever route closed it.
//!
//! # Who pays
//!
//! The insurance fund covers ALL of `−W` and the wallet is set to exactly 0. The fund is signed
//! (owner decision O15): when it holds less, it goes below zero by the rest — the on-chain record
//! of the uncovered shortfall, which later inflows fill first — and `InsuranceFundDepleted` reports
//! the part its positive balance did not cover. Nothing is socialised: the convention every other
//! deficit follows (isolated bad debt, `risk::insurance::absorb_bad_debt_into_insurance_fund`).
//! The wallet still ends at 0: the shortfall is the protocol's, not a debt left on an account that
//! has nothing open to collect it from.
//!
//! # Events
//!
//! `InsuranceFundChanged(−deficit, fund)` — always, the whole deficit —, then
//! `InsuranceFundDepleted(market, deficit − min(deficit, max(0, fund before)))` when the fund did
//! not cover it all (Q22) — `market` is the one whose close made the account flat. The wallet is
//! `i128`, so the deficit can pass both `2^63` and `u64::MAX`; the two rows carry an `int64 delta`
//! and a `uint64 badDebt`, so each is published in pieces that fit (one row whenever the amount
//! fits, as always) — the convention of `risk::insurance::absorb_bad_debt_into_insurance_fund` and
//! of ADL's bad-debt split. Then the account's own `AccountBalanceChanged` with
//! reason `INSURANCE_CLEAR` (7), a 0-position group: Binance's `ACCOUNT_UPDATE` with
//! `m = INSURANCE_CLEAR`. It follows the row the call published for the account's last state, so a
//! consumer sees the deficit appear and then cleared (Binance R11 shows exactly that pair three
//! seconds apart).
//!
//! # Total
//!
//! It runs at the end of every successful call, after the liquidation sweep, ADL and every fill,
//! so it must not fail: the only `Err` is the storage layer's. Every bound is a clamp.

use alloy_primitives::IntoLogData;
use primitives::{Address, Log};

use crate::{
    host::PerpHost, interface::IPerpDex, storage, types::AccountUpdateReason, PerpError,
    PERP_DEX_ADDRESS,
};

/// Clear `user`'s negative perp wallet against the insurance fund if the account holds no position
/// any more — see the module docs. `market_id` is the market whose close made it flat (the
/// `InsuranceFundDepleted` subject). Writes and publishes nothing when there is nothing to clear:
/// a position is open again (the call opened one after the close), or the wallet is not below
/// zero.
pub(crate) fn clear_negative_wallet<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
) -> Result<(), PerpError> {
    let deficit = {
        let account = storage::load_account_ref(context, user)?;
        if account.open_position_count != 0 || account.perp_wallet_balance >= 0 {
            return Ok(());
        }
        // `|W|` of an `i128` fits a `u128` exactly.
        account.perp_wallet_balance.unsigned_abs()
    };
    // The deficit is a `u128` (at most `2^127`, `i128::MIN`'s magnitude), the fund an `i128`.
    let fund = storage::load_insurance_fund(context)?;
    // The part the fund's positive balance covers; the rest is `uncovered` (Q22). Exact.
    let covered = deficit.min(fund.max(0).unsigned_abs());
    let uncovered = deficit - covered;
    // Q23 (v0.4): subtract the `u128` directly — never convert it to `i128` first: a `2^127`
    // deficit would saturate to `2^127 − 1` there and the fund would record one unit less than the
    // wallet was cleared of. Exact whenever the fund is `≥ 0`; it saturates only when an already
    // negative fund would pass `i128::MIN` — some `2^63` wallet moves away, unreachable.
    let new_fund = fund.saturating_sub_unsigned(deficit);
    debug_assert!(
        fund.checked_sub_unsigned(deficit) == Some(new_fund),
        "insurance fund saturated at i128::MIN clearing {deficit} from {fund}"
    );
    storage::save_insurance_fund(context, new_fund)?;
    // Silent writer: the row below is published directly, with its own reason.
    storage::mutate_account(context, user, |a| a.perp_wallet_balance = 0)?;
    // In pieces of at most `2^63` (a negative `int64 delta` reaches `i64::MIN`), each with the
    // balance after it: `new_fund + left`, exact short of the saturation above. One row whenever
    // the deficit is at most `2^63`. The row count — `⌈deficit / 2^63⌉` now that the fund no longer
    // bounds it — is bounded by the history that built the deficit: every wallet move is at most
    // `u64::MAX`, so each further `2^63` piece took at least one paid operation.
    let mut left = deficit;
    while left > 0 {
        let piece = left.min(1 << 63);
        left -= piece;
        context.log(Log {
            address: PERP_DEX_ADDRESS,
            data: IPerpDex::InsuranceFundChanged {
                // `piece ≤ 2^63`; only `2^63` itself has no positive `i64`, and its negation is
                // exactly `i64::MIN`.
                delta: i64::try_from(piece).map(|p| -p).unwrap_or(i64::MIN),
                newBalance: new_fund.saturating_add_unsigned(left),
            }
            .to_log_data(),
        });
    }
    // In `uint64` pieces; one row whenever the shortfall fits.
    let mut left = uncovered;
    while left > 0 {
        let piece = u64::try_from(left).unwrap_or(u64::MAX);
        left -= u128::from(piece);
        context.log(Log {
            address: PERP_DEX_ADDRESS,
            data: IPerpDex::InsuranceFundDepleted { marketId: market_id, badDebt: piece }
                .to_log_data(),
        });
    }
    storage::publish_account_snapshot_now(context, user, AccountUpdateReason::InsuranceClear)
}

#[cfg(test)]
mod tests {
    use crate::interface::IPerpDex::{
        AccountBalanceChanged, InsuranceFundChanged, InsuranceFundDepleted,
    };
    use crate::{storage, InMemoryHost};
    use alloy_sol_types::SolEvent;
    use primitives::Address;

    const USER: Address = Address::repeat_byte(0x42);

    #[derive(Debug, PartialEq)]
    enum Row {
        Changed(i64, i128),
        Depleted(u64),
        /// `(reason, totalCrossWalletBalance)`
        Balance(u8, i128),
    }

    /// Clears a flat account's wallet `w` against a fund of `fund`: `(fund after, wallet after,
    /// rows)`.
    fn clear(fund: i128, w: i128) -> (i128, i128, Vec<Row>) {
        let mut h = InMemoryHost::new(1);
        storage::save_insurance_fund(&mut h, fund).unwrap();
        storage::mutate_account(&mut h, USER, |a| a.perp_wallet_balance = w).unwrap();
        h.logs.clear();
        super::clear_negative_wallet(&mut h, USER, 7).unwrap();
        let rows = h
            .logs
            .iter()
            .map(|l| {
                let (t, d) = (l.data.topics(), &l.data.data);
                if t[0] == InsuranceFundChanged::SIGNATURE_HASH {
                    let e = InsuranceFundChanged::decode_raw_log(t, d).unwrap();
                    Row::Changed(e.delta, e.newBalance)
                } else if t[0] == InsuranceFundDepleted::SIGNATURE_HASH {
                    let e = InsuranceFundDepleted::decode_raw_log(t, d).unwrap();
                    assert_eq!(e.marketId, 7);
                    Row::Depleted(e.badDebt)
                } else {
                    let e = AccountBalanceChanged::decode_raw_log(t, d).unwrap();
                    assert_eq!(e.user, USER);
                    Row::Balance(e.reason, e.totalCrossWalletBalance)
                }
            })
            .collect();
        let after = storage::load_account(&mut h, USER).unwrap().perp_wallet_balance;
        (storage::load_insurance_fund(&mut h).unwrap(), after, rows)
    }

    /// **O15 — the fund pays the WHOLE deficit, whatever it holds** (§11.5 "清负钱包"): a fund
    /// that covers it, an empty one, a negative one. The wallet ends at 0 every time; the rows are
    /// `InsuranceFundChanged(−deficit, fund after)`, then `InsuranceFundDepleted` for the part the
    /// fund's positive balance did not cover (Q22), then the account's `INSURANCE_CLEAR` row at 0.
    #[test]
    fn the_fund_clears_the_whole_deficit_whatever_it_holds() {
        let ok = Row::Balance(7, 0);
        assert_eq!(clear(100, -30), (70, 0, vec![Row::Changed(-30, 70), ok]));
        let ok = Row::Balance(7, 0);
        assert_eq!(clear(30, -30), (0, 0, vec![Row::Changed(-30, 0), ok]));
        let ok = Row::Balance(7, 0);
        let rows = vec![Row::Changed(-30, -20), Row::Depleted(20), ok];
        assert_eq!(clear(10, -30), (-20, 0, rows));
        let ok = Row::Balance(7, 0);
        assert_eq!(clear(0, -30), (-30, 0, vec![Row::Changed(-30, -30), Row::Depleted(30), ok]));
        let ok = Row::Balance(7, 0);
        let rows = vec![Row::Changed(-30, -50), Row::Depleted(30), ok];
        assert_eq!(clear(-20, -30), (-50, 0, rows));
        // Nothing to clear: no write, no row.
        assert_eq!(clear(-20, 0), (-20, 0, vec![]));
        assert_eq!(clear(5, 3), (5, 3, vec![]));
    }

    /// **Q23 (v0.4): the `u128` deficit is subtracted directly, never converted to `i128` first.**
    /// A wallet at `i128::MIN` is a deficit of exactly `2^127`; from a fund of `2^127 − 1` the
    /// direct subtraction gives exactly `−1`, where converting first would saturate the deficit to
    /// `2^127 − 1` and leave the fund at 0 — one unit recorded less than the wallet was cleared of.
    /// (A call with that deficit would publish `2^64` rows of `2^63`: the row count is bounded by
    /// the history that built the deficit, not exercised here.) The rows' split on a deficit just
    /// past `2^63`, from a fund of 3: two `Changed` rows, one `Depleted`.
    #[test]
    fn a_deficit_past_2_63_is_cleared_exactly() {
        assert_eq!((i128::MAX).saturating_sub_unsigned(1u128 << 127), -1);
        let converted = i128::try_from(1u128 << 127).unwrap_or(i128::MAX);
        assert_eq!((i128::MAX).saturating_sub(converted), 0, "the unit the conversion loses");
        assert_eq!((i128::MAX).checked_sub_unsigned(1u128 << 127), Some(-1));

        let h63 = 1i128 << 63;
        let (fund, w, rows) = clear(3, -(h63 + 5));
        assert_eq!((fund, w), (3 - h63 - 5, 0));
        assert_eq!(
            rows,
            vec![
                Row::Changed(i64::MIN, 3 - h63 - 5 + 5),
                Row::Changed(-5, 3 - h63 - 5),
                Row::Depleted((1u64 << 63) + 2),
                Row::Balance(7, 0),
            ]
        );
    }
}
