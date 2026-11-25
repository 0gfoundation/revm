//! Liquidation: the ISOLATED close, the clearance fee, `liquidate`, and the per-update
//! liquidation sweep with the deferred-work driver that runs it.

use super::*;

// ── Liquidation ───────────────────────────────────────────────────────────────

/// Result of a single `liquidate_position` attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LiquidationOutcome {
    /// Position was closed; carries the pre-close signed amount and the clearance
    /// fee credited to the Insurance Fund.
    Liquidated { amount: i64, reward: u64 },
    /// No open position (`amount == 0`) — nothing to do.
    NoPosition,
    /// Position is at or above the maintenance-margin threshold — not liquidatable.
    AboveMaintenance,
    /// Valuation at the mark left the representable range — the pending funding, the margin it
    /// settles into, the notional or the maintenance requirement overflowed — so the position
    /// cannot be judged: nothing written (J4, the cross episode's rule for a leg it cannot price).
    Faulted,
}

/// The ISOLATED maintenance verdict on `pos` at `mark_price`, with its pending funding at
/// `funding_index` folded into the silo — `Some(true)` at or above maintenance, `Some(false)`
/// liquidatable, `None` when that valuation leaves the representable range (J4).
///
/// Pure arithmetic, no storage: the same `pending_funding_payment`, the same `checked_add` onto
/// `pos.margin` as `compute_funding_settlement`'s ISOLATED branch, and the same predicate on the
/// result — so `Some(_)` is exactly the verdict the settled position gets. It runs FIRST so that an
/// arithmetic fault is told apart from a storage error (`PerpError` does not distinguish them) and
/// becomes a skip instead of an `Err` the sweep would halt on.
///
/// The equity itself must be representable too. `is_above_maintenance_margin` sums it in `i128`
/// (so a MAKER's K9 check cannot fault on it), but the close that follows a `Some(false)` values
/// a liquidated position in `i64` — the ADL price's residual equity at the mark
/// (`risk::adl::isolated_adl_price`) — so a position whose equity leaves `i64` either way stays
/// `Faulted` here, exactly as before that change. (The book leg's close credit no longer needs
/// it: an ISOLATED insolvent close sums it in `i128`, `trading::settlement::apply_position_fill`,
/// review 2026-11-21 round 2. Removing this gate needs that residual equity in `i128` as well.)
fn isolated_maintenance_verdict(
    market: &Market,
    mark_price: u64,
    pos: &crate::types::PerpPosition,
    funding_index: i128,
) -> Option<bool> {
    let payment = crate::risk::funding::pending_funding_payment(funding_index, pos, market).ok()?;
    let margin = pos.margin.checked_add(payment)?;
    crate::math::calc_position_equity(
        mark_price,
        pos.amount,
        pos.v_quote_balance,
        margin,
        market.base_decimals,
        market.price_decimals,
    )
    .ok()?;
    is_above_maintenance_margin(
        &market.tiers,
        mark_price,
        pos.amount,
        pos.v_quote_balance,
        margin,
        market.base_decimals,
        market.price_decimals,
    )
    .ok()
}

/// Core ISOLATED liquidation logic, shared by the manual `liquidate` entry point
/// (`run_liquidate`) and the protocol-automatic sweep (inside
/// `run_update_index_price`). The caller must already hold the loaded `market`
/// and a non-zero `mark_price` (the mark==0 degenerate case is rejected by the
/// wrapper). A position CROSSED in force is never brought here: both callers route it to the
/// account-level episode (`cross_liquidation::liquidate_cross_account`). Judges the position with
/// its pending funding folded in (so the charge counts toward insolvency), writing nothing, then:
/// - `amount == 0`  → `NoPosition`;
/// - not valuable at the mark (an arithmetic fault in that judgement) → `Faulted` (J4);
/// - above maintenance → `AboveMaintenance`;
/// - otherwise settles the funding, closes through the orderbook, hands the rest the book cannot
///   take to ADL, charges the clearance fee to the IF, emits `Liquidation`, and returns
///   `Liquidated`.
///
/// TOTAL in its valuation (J4): the three refusals write NOTHING, and an arithmetic fault in
/// valuing the position is the `Faulted` refusal, never an `Err`. What can still `Err` before the
/// first write is the storage layer (and the account aggregates the funding header sums, which
/// every later write of that account would fail on too); an `Err` after it is a validate-then-apply
/// invariant failure. The sweep halts on both.
///
/// One call is one PASS, and a pass need not close the whole position. When the book leg stops
/// on the distinct-maker cap ([`crate::trading::MAX_LIQUIDATION_MAKER_ACCOUNTS`]) after filling
/// something, the book still holds liquidity a retry can reach, so the rest is NOT handed to ADL:
/// the pass ends there, `*deferred` is set, and the next pass — `drainDeferredWork`, the next tick,
/// or a repeated `liquidate()` — re-judges maintenance at its own mark and continues against the
/// book. A rest the book leg left on the band or an empty book goes to ADL, and so does one whose
/// capped walk filled nothing (every maker it reached was refused at its fill).
///
/// `liquidator` is recorded verbatim in the `Liquidation` event (the caller for a
/// manual liquidation; a system address for the sweep). Bad debt from the close
/// legs is routed to the IF inside the close paths, not here.
pub(crate) fn liquidate_position<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
    market: &crate::types::Market,
    mark_price: u64,
    liquidator: Address,
    adl_budget: &mut u32,
    // `deferred`: OR-ed with `true` when this liquidation left work a LATER ATTEMPT IN THE SAME
    // BLOCK could finish — i.e. it stopped on a per-call budget, not on the market's actual state.
    // Threaded like `adl_budget` rather than returned, because `LiquidationOutcome` is also the
    // AboveMaintenance/NoPosition answer and neither of those says anything about deferral.
    deferred: &mut bool,
) -> Result<LiquidationOutcome, PerpError> {
    let mut pos = storage::load_position(context, user, market_id)?;

    if pos.amount == 0 {
        return Ok(LiquidationOutcome::NoPosition);
    }
    // ── ISOLATED only ─────────────────────────────────────────────────────────────────────────
    //
    // Everything below is the ISOLATED liquidation: a per-position maintenance test on the silo,
    // a close of this one market, a clearance fee capped at what this close returns. None of it is
    // defined for a position CROSSED in force — it has no silo (`pos.margin == 0`), so the
    // predicate would call it insolvent on its first unit of loss, and its losses settle against
    // the shared wallet. Both callers route such a position to the account-level episode instead
    // (`cross_liquidation`), so this is unreachable; answered with NO write — before the funding
    // compute, which for a cross position needs the account this path does not load — rather than
    // with an `Err`, because the sweep halts the node on an `Err` from this function (it cannot
    // tell a storage error or a failure after the first write from anything else).
    if crate::margin::margin_type::effective_margin_type(&pos)
        == crate::types::MarginType::Crossed
    {
        debug_assert!(false, "liquidate_position: a CROSSED position must be routed to the episode");
        return Ok(LiquidationOutcome::AboveMaintenance);
    }
    // validate-then-apply (#23): compute accrued funding IN MEMORY first (funding writes nothing),
    // so the maintenance check sees the post-funding position — including a funding DEBT, which is
    // what lets funding alone liquidate a position held up by profit — but an AboveMaintenance
    // outcome leaves ZERO writes. This is what makes the liquidation sweep's healthy-candidate scan
    // write-free (previously every scanned healthy account wrote a funding settle that only
    // checkpoint_revert discarded) and makes manual liquidate reject cleanly without relying on
    // undo.
    //
    // Funding settles against `pos.margin` only, so this path no longer loads/writes the account at
    // all: the load existed solely to hand the wallet to the settlement, and the matching
    // `save_account` below would have re-written a byte-identical blob (and emitted a spurious
    // `AccountBalanceChanged` for a balance that did not move). The liquidation's real wallet
    // movements happen inside the close legs, which write the account themselves.
    //
    // ── TOTAL (J4): the verdict first, on pure arithmetic ─────────────────────────────────────
    //
    // The sweep halts the node on any `Err` from this function, so the CHECK phase must not turn
    // an arithmetic fault into one: a position whose valuation at the mark leaves the
    // representable range (a notional past `i64` at an extreme mark, a funding payment past `i64`)
    // is `Faulted` — skipped, nothing written — exactly as the cross episode skips a leg it cannot
    // price. Storage errors still propagate (the cross TOTAL policy: "the only `Err` left is the
    // storage layer's"); turning those into skips would hide a node-local fault behind a silent
    // divergence. The verdict reads the index from `FundingState` as the settlement does, and
    // the funding header is built only for a position found liquidatable, so a healthy candidate
    // in the O(N) scan reads its position and the funding state, never the account.
    //
    // `None` (in `compute_funding_settlement`): this path deliberately does NOT load the account
    // (the load was removed when funding stopped touching the wallet — see the note above), and the
    // header the funding group needs is only built when funding actually moved money.
    let funding_index = storage::load_funding_state(context, market_id)?.cumulative_funding_index;
    match isolated_maintenance_verdict(market, mark_price, &pos, funding_index) {
        None => return Ok(LiquidationOutcome::Faulted),
        Some(true) => return Ok(LiquidationOutcome::AboveMaintenance),
        Some(false) => {}
    }
    let pending_funding = compute_funding_settlement(context, user, market, &mut pos, None)?;
    debug_assert!(
        matches!(
            is_above_maintenance_margin(
                &market.tiers,
                mark_price,
                pos.amount,
                pos.v_quote_balance,
                pos.margin,
                market.base_decimals,
                market.price_decimals,
            ),
            Ok(false)
        ),
        "the settled position must get the verdict `isolated_maintenance_verdict` gave it"
    );

    let liq_amount = pos.amount;
    let liquidation_side = if pos.amount > 0 {
        Side::Sell
    } else {
        Side::Buy
    };
    let liquidation_quantity = pos.amount.unsigned_abs();

    // ── APPLY (liquidatable — commit the funding settle, then close) ──
    let funding_published = pending_funding.is_some();
    if let Some(p) = pending_funding {
        apply_funding_settlement(context, p)?;
    }
    // `FundingFee`: the ONLY thing this write persists is what `compute_funding_settlement` did in
    // memory — the funding credit/charge on `pos.margin` plus the `last_funding_index` re-anchor.
    // The close's own legs mark with their own reasons below. Normally superseded: the close
    // publishes for this user and clears the mark. It survives to the drain only when the close
    // publishes nothing at all (empty book AND an insolvent residual AND no eligible ADL holder),
    // where it then meets the clearance fee's `InsuranceClear` and merges to `Multiple`.
    storage::save_position(context, user, market_id, &pos, AccountUpdateReason::FundingFee)?;
    // That write MARKS the user, but it persists EXACTLY the `pos` the group `apply_funding_settlement`
    // just published was derived from — nothing touches it in between — so the end-of-call drain
    // would repeat that payload as a 0-position group with no news in it. Clear it, on the same
    // structural-equality argument as `run_adl`'s loser clear, and only when something really was
    // published.
    //
    // ⚠️ This used to be invisible because the clearance fee ALWAYS wrote the account a few lines
    // down and so always gave the drained row something to say. Now that the fee is levied on
    // what the call actually closed, a liquidation that closes nothing charges nothing — and without
    // this clear it would emit a duplicate. Any later leg that moves money (a fill, ADL, the fee)
    // re-marks the user and the settled end state is still published.
    if funding_published {
        storage::clear_account_snapshot_mark(context, user);
    }

    // Cancel all open orders for this user/market (emits OrderCancelled events).
    cancel_all_orders_for_market(context, user, market_id, market, CancelReason::Liquidation)?;

    // The wallet BEFORE the close legs — the base of the clearance fee's J5 cap (the close credit
    // this close returns to it). After the funding settle, which moves no wallet for an isolated
    // position (it settles against `pos.margin`), and after the cancel-all, which moves no money.
    let pre_close_wallet = storage::load_account_ref(context, user)?.perp_wallet_balance;

    // Try to close through the orderbook; ADL any residual.
    let close = execute_liquidation_market_order(
        context,
        user,
        market,
        liquidation_side,
        liquidation_quantity,
        None,
    )?;
    let remaining = close.remaining;
    // The book leg stopped on the distinct-maker cap after filling something; the cap is per
    // MATCH: a retry gets a fresh allowance against the same book. Same-block recoverable, so the
    // drain must see it.
    *deferred |= close.maker_cap_deferred;
    // ── A maker-capped rest is NOT ADL'd (Q6) ─────────────────────────────────────────────────
    //
    // The cap is a GAS bound on one pass, not a statement about the book: the next maker in band
    // is still there, live. ADL-ing the rest would let a gas cap decide that this position is
    // closed against opposite-side holders rather than the book — Binance's waterfall ADLs only
    // what the market cannot fill. So the pass stops here with the rest open and `*deferred` set;
    // the next pass re-judges maintenance at its own mark (at a fixed mark and a single-tier table
    // the rest keeps the ratio that failed, since the close releases margin pro rata; a multi-tier
    // table may find a smaller rest healthy, and it then stays open — a partial liquidation, as
    // for an ADL-budget leftover) and walks the book again.
    //
    // Only when the capped walk FILLED something (`maker_cap_deferred` requires it). A capped walk
    // that filled nothing spent the cap entirely on makers refused at their fill — K9, the tier or
    // position bound, a frozen account — whose orders it cancelled: no evidence of liquidity, so
    // its rest goes to ADL below as before Q6. Without that, such orders (accepted at placement,
    // refused at every fill) could be restuffed between passes to keep a liquidation deferring with
    // nothing closed while its bad debt grows (Q6 review).
    //
    // It terminates. Every maker a capped walk touched had a resting order fully filled or
    // removed (a refused maker is cancelled, and a partial fill would have ended the walk), and the
    // walk only stops on the cap with the 129th distinct maker still in band, so each capped pass
    // takes at least 128 resting orders off the in-band opposite book: at a fixed book at most
    // ⌈orders / 128⌉ capped passes. And each DEFERRED pass closed at least one lot against the
    // book, so however the book is restuffed, at most `|position|` of them; after them the book
    // leg stops on a fill, the band or an empty book, or fills nothing, and the rest goes to ADL
    // below. Each pass costs at most what one did before: 128 makers and no ADL, instead of 128
    // makers plus ADL.
    //
    // ⚠️ The cap decides WHEN, and — for an isolated position — can still shift WHO pays (second-
    // round review q6-progress-1; accepted by the owner as a known issue, 2026-11-19, not fixed).
    // A deferred pass releases the closed part's silo share plus its PnL to the wallet like any
    // partial close; the rest keeps only its own pro-rata silo. A later pass that fills the rest
    // below THAT share's bankruptcy price books the gap as insurance-fund bad debt, where one
    // uncapped close would have netted it against the surplus the earlier fills released. Keeping
    // the released surplus in the silo instead makes the next pass's re-judgement find the rest
    // healthy (it then stays open) and lets `removePositionMargin` take it out, so a fix needs new
    // per-position state, not this branch.
    if remaining > 0 && !close.maker_cap_deferred {
        // Every residual the BOOK cannot take — solvent or not — is closed as a REAL forced trade
        // against opposite-side holders via ADL, which picks its own price (mark when the residual
        // is still solvent, the bankruptcy price when it is not — either held at `maxPrice`, a long
        // held below its own price leaving the gap to the insurance fund: `adl::isolated_adl_price`).
        // ADL leftover (budget exhausted / no eligible opposite holder) stays open and is re-swept
        // next update.
        //
        // ⚠️ This used to fork: a solvent residual was closed at mark against NO COUNTERPARTY — the
        // protocol simply valued it and zeroed it. That was the one and only place `Σ amount`
        // stopped being conserved, and it leaked permanently: after such a close `Σ long != Σ
        // short`, so every subsequent price move creates or destroys money system-wide with no
        // position on the other side to absorb it, and nothing even recorded the imbalance
        // (`open_interest` has no production writer). Routing it through ADL makes "a position is
        // only ever closed against another position" an UNCONDITIONAL invariant — see
        // `liquidation_conserves_sigma_amount`.
        //
        // The accepted cost is that ADL now fires in any move fast enough to put the book outside
        // the fill-time band, i.e. routinely rather than exceptionally, and that a residual with no
        // eligible counterparty stays open below maintenance instead of being force-closed. Both
        // are deliberate: the frequency is held down by capping leverage and shortening the price
        // update interval, and a deferred position was already the behaviour for insolvent
        // residuals.
        run_adl(context, user, market, mark_price, adl_budget, None)?;
    }

    // ── THE CLEARANCE FEE: a rate on the NOTIONAL this call closed (Q3), capped at the CLOSE
    // CREDIT it returned to the wallet (J5) ───────────────────────────────────────────────────────
    //
    // Binance's Liquidation Clearance Fee is `Position Nominal Value × Liquidation Fee Rate`
    // (cross report F21), and owner decision Q3 makes it that for BOTH margin types:
    // `notional(mark, closed) × liquidation_fee_rate_bps / 10_000`. It used to be the same rate on
    // the silo margin the close CONSUMED, which only an isolated position has — a cross position's
    // `margin` is always 0 — so one rule for both modes needs the notional basis. See
    // [`charge_clearance_fee`] for the arithmetic and the rate's semantics (R7).
    //
    // ── ON WHAT THIS CALL ACTUALLY CLOSED ──────────────────────────────────────────────────────
    //
    // `closed` is the quantity THIS call took off the position (book leg + ADL), never the entry
    // size. A liquidation does NOT always finish in one call: the book leg can stop on the band or
    // the distinct-maker cap, and the ADL leg on the shared fill budget or on too little eligible
    // opposite interest. The position then stays open and is re-swept — and a fee on the size at
    // ENTRY would charge the user again every round, a geometric series paid for OUR gas caps. On
    // the closed quantity the rounds sum to one fee (up to one unit of flooring per round), with no
    // state to remember that this victim was already charged, and a call that closed NOTHING —
    // empty book, no ADL budget — charges nothing.
    //
    // ── J5: AT MOST WHAT THE CLOSE RETURNED TO THE WALLET ──────────────────────────────────────
    //
    // The fee is debited from `perp_wallet_balance`, and since cross margin (P2) that is the CROSS
    // wallet: uncapped, an isolated liquidation's fee would quietly draw on the collateral of the
    // account's cross positions. Binance deducts it "from the assets made available for the
    // position", i.e. from what the close releases. So the cap is the close CREDIT — the wallet's
    // rise across the two close legs (`apply_position_fill` releases the silo plus the realized
    // PnL into it; a fill worse than the bankruptcy price returns nothing, its shortfall being bad
    // debt) — and never more than the wallet then holds: a close credit that only netted a
    // pre-existing negative wallet (a receivable) toward zero is not cash to charge, and a fee must
    // never create or deepen a deficit.
    //
    // ⚠️ So a BANKRUPT isolated liquidation pays (almost) nothing — Binance's "no clearance fee for
    // a bankrupt position" holds up to ROUNDING DUST, not exactly. Closed through the book worse
    // than its bankruptcy price, it returns nothing and pays 0 — as does a long's residual ADL'd at
    // a `maxPrice` below its `P_b` (`adl::isolated_adl_price`; the gap is bad debt). Otherwise its
    // book-unfillable residual is ADL'd AT its bankruptcy price `P_b`, which `calc_bankruptcy_price`
    // rounds in the position's favour, so that close returns the equity surplus `S` left at `P_b`:
    // up to one price unit's worth of the residual `q` — `0 ≤ S ≤ calc_value(1, q)` (one more on a
    // short), and `≤ calc_value(1, q) − 1` wherever `pd + bd ≤ 6`, as on every devnet market — plus
    // at most a quote unit per ADL fill of flooring where `pd + bd > 6` or the close is partial.
    // That dust IS the close credit, so the fee is `min(due, dust)`: it goes to the insurance fund,
    // not to the victim, whose wallet nets `dust − fee` (0 whenever the due covers it). The devnet
    // gate's case — long 0.01 BTC @ $100,000 on a 332_333_333 silo, mark $40,000:
    // `P_b = 6_676_667`, `S = 33`, fee 33 of the 2_000_000 due — is pinned by
    // `a_bankrupt_isolated_adl_pays_its_bankruptcy_price_rounding_dust_as_the_clearance_fee`. A
    // book fill BETTER than `P_b` is no dust: it realizes a real surplus, charged up to the due.
    let post_amount = storage::load_position_ref(context, user, market_id)?.amount;
    let closed_quantity = liquidation_quantity.saturating_sub(post_amount.unsigned_abs());
    let post_close_wallet = storage::load_account_ref(context, user)?.perp_wallet_balance;
    // `i128` wallets (exact): no cast.
    let close_credit = (post_close_wallet - pre_close_wallet).max(0);
    let fee_cap = close_credit.min(post_close_wallet.max(0));
    let clearance_fee = charge_clearance_fee(
        context,
        user,
        market,
        mark_price,
        closed_quantity,
        fee_cap,
    )?;

    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::Liquidation {
            user,
            marketId: market_id,
            liquidator,
            amount: liq_amount,
            reward: clearance_fee,
            markPrice: mark_price,
            marginType: crate::types::MarginType::Isolated.code(),
        }
        .to_log_data(),
    });

    Ok(LiquidationOutcome::Liquidated {
        amount: liq_amount,
        reward: clearance_fee,
    })
}

/// The liquidation CLEARANCE FEE due on `closed_quantity` closed in `market` at `mark_price` —
/// `notional × liquidation_fee_rate_bps / 10_000`, floored — before any cap.
///
/// # The rate (R7)
///
/// `Market::liquidation_fee_rate_bps` is a rate on the closed NOTIONAL, for both margin types —
/// Binance's `exchangeInfo.liquidationFee` (`0.0125` = 125 bps on BTCUSDT / ETHUSDT / BNBUSDT,
/// `0.015` on SOLUSDT; cross report F22). It used to be a rate on the isolated silo margin the
/// close consumed. The engine has no default of its own (every market states its rate at
/// `addMarket` / `updateMarket`), and the devnet markets were never calibrated on the old basis:
/// they all run at 0 (`perpdex-perf` `LIQUIDATION_FEE_RATE_BPS = 0n`, the US-equity
/// `markets.json`), which means "no fee" under both readings. So nothing is re-scaled here; a market
/// that wants Binance's fee states Binance's number, 125.
///
/// # Total
///
/// The notional is `calc_value`, saturated to `u64::MAX` where it would not fit (the cap binds long
/// before); the product is `u128`, saturating. No `Err` — this runs on the sweep path.
pub(crate) fn clearance_fee_due(market: &Market, mark_price: u64, closed_quantity: u64) -> u128 {
    let notional =
        calc_value(mark_price, closed_quantity, market.base_decimals, market.price_decimals)
            .unwrap_or(u64::MAX);
    (notional as u128).saturating_mul(market.liquidation_fee_rate_bps as u128) / 10_000
}

/// Charge the liquidation clearance fee on `closed_quantity` ([`clearance_fee_due`]) to `user`'s
/// perp wallet, at most `cap`, and credit it to the insurance fund. Returns the fee charged.
///
/// The CAP is the caller's, because it is the one thing the two margin types differ in (owner
/// decision Q3): an ISOLATED liquidation passes the close credit its close returned to the wallet
/// (J5 — see `liquidate_position`), a CROSS one `max(0, E_after)`. Either way a bankrupt
/// liquidation passes at most the ROUNDING DUST its close at the bankruptcy price leaves — that
/// price is rounded in the account's favour, so the close keeps a surplus of up to one price unit's
/// worth of the closed size (`≤ calc_value(1, |amount|) − 1` wherever `pd + bd ≤ 6`; the exact
/// bound is `perp_core::math::calc_bankruptcy_price`'s) — and pays `min(due, dust)` into the fund:
/// Binance's "no clearance fee for a bankrupt position" up to that dust (devnet: 33 and 99 on
/// 0.01 BTC, against 2_000_000 and 3_163_005 due).
///
/// TOTAL (J4) beyond the storage layer: the fee is further bounded to `i64::MAX` (the per-operation
/// amount `debit_perp` takes, and the `int64 delta` of `InsuranceFundChanged`), so `debit_perp`
/// cannot fail. The wallet is `i128` and the fund `u128`, so neither the debit nor the fund credit
/// needs a room check, and both are exact. Each used to be a silent clamp: to `W − i64::MIN` (a
/// waiver of the fee on a deeply negative cross wallet) and to `u64::MAX − IF` (a waiver of every
/// clearance fee once the fund neared `u64::MAX`, which two admin deposits reached). A fee of `0`
/// writes nothing and emits nothing.
pub(crate) fn charge_clearance_fee<H: PerpHost>(
    context: &mut H,
    user: Address,
    market: &Market,
    mark_price: u64,
    closed_quantity: u64,
    cap: i128,
) -> Result<u64, PerpError> {
    if closed_quantity == 0 || cap <= 0 || market.liquidation_fee_rate_bps == 0 {
        return Ok(0);
    }
    let old_if = storage::load_insurance_fund(context)?;
    let mut account = storage::load_account(context, user)?;
    // `min(due, cap, i64::MAX)`. The `i64::MAX` bound is the per-operation amount (`debit_perp`'s
    // guard, the `int64 delta` below), and the conversion IS that `min`: total, no `as`. No wallet
    // or fund bound: `W − fee` (`i128`) and `IF + fee` (`u128`) are exact.
    let delta = i64::try_from(
        clearance_fee_due(market, mark_price, closed_quantity).min(cap.unsigned_abs()),
    )
    .unwrap_or(i64::MAX);
    // `delta ≥ 0`, so this is the same value as a `u64`.
    let fee = delta.unsigned_abs();
    if fee == 0 {
        return Ok(0);
    }
    account.debit_perp(fee)?;
    // `InsuranceClear`: the counterparty of this wallet move IS the insurance fund — the clearance
    // fee is debited here and credited to the fund just below.
    storage::save_account(context, user, account, AccountUpdateReason::InsuranceClear)?;
    let new_if = old_if + u128::from(fee);
    storage::save_insurance_fund(context, new_if)?;
    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::InsuranceFundChanged {
            delta,
            newBalance: new_if,
        }
        .to_log_data(),
    });
    Ok(fee)
}

/// `liquidate(address user, uint64 marketId)`
///
/// Anyone can call this to liquidate an under-margined position. Thin wrapper over
/// [`liquidate_position`]: decodes calldata, loads the market + mark price (refusing
/// a market with no oracle price), and maps the core outcome to the caller-facing
/// result. `caller` is recorded as the liquidator.
///
/// An ISOLATED position is closed in one pass, which can leave a rest open: the book leg stopped
/// on the distinct-maker cap (never ADL'd — see [`liquidate_position`]), or the ADL budget ran
/// out. Either sets the market's `deferred_work`, the sweep's rule, so `drainDeferredWork`
/// finishes it without waiting for the next tick. One that cannot be valued at the mark (J4) is
/// refused write-free with [`LIQUIDATE_FAULTED_REJECT`], as the sweep skips it.
///
/// A position CROSSED in force is judged on its ACCOUNT instead (cross P3): the account-level
/// check, then — below cross maintenance — the liquidation episode starting at `marketId`, with a
/// fresh [`cross_liquidation::MANUAL_CROSS_STEP_BUDGET`] steps and [`ADL_BUDGET_PER_UPDATE`] ADL
/// fills (what it leaves becomes a continuation, like the sweep's). A healthy account is refused
/// before any write; a flagged one that has recovered is un-flagged, and that is the call's effect
/// — reachable through ANY market for a flagged account: one where it holds nothing, a CROSSED
/// one, or an ISOLATED one whose position is not itself liquidatable (P3 review — one that is, is
/// liquidated by the call like any isolated position, and the keeper calls again). A market whose
/// mark is stale is skipped here too (Q10: a keeper cannot force a close at a price the oracle has
/// stopped publishing); once it ticks again, this call closes it. Gas stays flat.
pub fn run_liquidate<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = liquidateCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("liquidate: invalid calldata"))?;

    let market = storage::load_market_ref(context, args.marketId)?
        .ok_or_else(|| perp_err("liquidate: unknown market"))?;
    let mark_price = storage::load_mark_price(context, args.marketId)?;
    if mark_price == 0 {
        // A market that never received an oracle price would make the
        // maintenance-margin gate degenerate (notional and threshold both 0),
        // so solvency would be judged on the sign of `v_quote + margin` alone.
        // Refuse to liquidate without a real mark price.
        return Err(perp_err("liquidate: mark price unavailable"));
    }

    // The account-level episode for a position CROSSED in force — and for a FLAGGED account with
    // no position here at all: an episode an earlier call left unfinished resumes (or, the account
    // having recovered, ends) from any market, so a keeper need not know which markets it holds.
    // (A flag cannot outlive the account's last cross position — the end of the call that closed
    // it ends the episode, `cross_liquidation::end_flag_without_cross_position` — so this route
    // is a resume, not the only way out.)
    let route_to_episode = {
        let pos = storage::load_position_ref(context, args.user, args.marketId)?;
        if pos.amount != 0 {
            crate::margin::margin_type::effective_margin_type(&pos)
                == crate::types::MarginType::Crossed
        } else {
            storage::load_account_ref(context, args.user)?.in_liquidation()
        }
    };
    if route_to_episode {
        return run_liquidate_episode(context, args.user, args.marketId, caller);
    }

    let mut adl_budget = ADL_BUDGET_PER_UPDATE;
    // What this pass leaves that a same-block retry could finish — the distinct-maker cap
    // stopping the book leg (whose rest is then NOT ADL'd, Q6), or the ADL budget running out —
    // is written to the market's `deferred_work` bit below, as the sweep would report it. No sweep
    // owns this call, so the bit is the only way the drain learns of it: discarded, a maker-capped
    // rest would wait for the next tick (before Q6 this call ADL'd it at once).
    let mut deferred = false;
    match liquidate_position(
        context,
        args.user,
        args.marketId,
        &market,
        mark_price,
        caller,
        &mut adl_budget,
        &mut deferred,
    )? {
        LiquidationOutcome::Liquidated { .. } => {
            // The sweep's own rule (`run_liquidation_sweep`'s result), written only on the
            // transition like `run_deferred_sweeps` and the cross episode's `mark_deferred`.
            if deferred || adl_budget == 0 {
                if let Some(m) = storage::load_market_ref(context, args.marketId)? {
                    if m.deferred_work == 0 {
                        storage::save_deferred_work(context, args.marketId, true)?;
                    }
                }
            }
            Ok(Bytes::new())
        }
        LiquidationOutcome::NoPosition => Err(perp_err("liquidate: no open position")),
        // An ISOLATED position above its own maintenance, or one that cannot be valued at the mark
        // (J4): nothing written (`liquidate_position` validates before it writes). For a FLAGGED
        // account the call is the episode's instead — a keeper told "any `marketId`" may well pick
        // the market of a healthy isolated position (P3 review) — and the episode judges the
        // account for itself.
        outcome @ (LiquidationOutcome::AboveMaintenance | LiquidationOutcome::Faulted) => {
            if storage::load_account_ref(context, args.user)?.in_liquidation() {
                return run_liquidate_episode(context, args.user, args.marketId, caller);
            }
            Err(perp_err(if outcome == LiquidationOutcome::Faulted {
                LIQUIDATE_FAULTED_REJECT
            } else {
                "liquidate: position is above maintenance margin"
            }))
        }
    }
}

/// `liquidate()`'s refusal for an ISOLATED position whose valuation at the mark leaves the
/// representable range (J4 — its notional, its pending funding or its maintenance requirement
/// overflows): nothing written. The sweep skips such a position the same way.
pub(crate) const LIQUIDATE_FAULTED_REJECT: &str =
    "liquidate: position cannot be valued at the mark price";

/// `liquidate()`'s cross route: the account-level episode for `user` starting at `market_id`, with
/// a fresh [`cross_liquidation::MANUAL_CROSS_STEP_BUDGET`] steps and [`ADL_BUDGET_PER_UPDATE`] ADL
/// fills. A healthy, unflagged account is refused before any write.
fn run_liquidate_episode<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
    liquidator: Address,
) -> Result<Bytes, PerpError> {
    let mut budget = cross_liquidation::MANUAL_CROSS_STEP_BUDGET;
    let mut adl_budget = ADL_BUDGET_PER_UPDATE;
    // No sweep owns this call: the episode writes any continuation to its market's `deferred_work`
    // directly, so this stays false.
    let mut deferred = false;
    let caller = cross_liquidation::EpisodeCaller {
        sweep_market: None,
        fresh_market: None,
        liquidator,
    };
    match cross_liquidation::liquidate_cross_account(
        context,
        user,
        market_id,
        caller,
        &mut budget,
        &mut adl_budget,
        &mut deferred,
    )? {
        cross_liquidation::CrossLiquidationOutcome::Healthy => {
            Err(perp_err(LIQUIDATE_CROSS_HEALTHY_REJECT))
        }
        cross_liquidation::CrossLiquidationOutcome::Recovered
        | cross_liquidation::CrossLiquidationOutcome::Liquidated { .. } => Ok(Bytes::new()),
    }
}

/// `liquidate()`'s refusal for a position CROSSED in force whose ACCOUNT is at or above cross
/// maintenance (`crossMarginBalance ≥ totalCrossMaintMargin`) — nothing written.
pub(crate) const LIQUIDATE_CROSS_HEALTHY_REJECT: &str =
    "liquidate: account is above cross maintenance margin";

/// Max liquidation STEPS per `updateIndexPrice` sweep: one isolated liquidation, or one step of a
/// cross episode (one market's cancel-all, or one market's close — cross P3). This bounds the
/// expensive half — each step cancels or closes through the book + writes — but NOT the
/// registry scan itself: the loop still visits every registered candidate until it
/// has spent this many, so a sweep over N mostly-healthy positions is O(N)
/// (load + funding-settle + revert per healthy candidate). That O(N) scan on the
/// (delayed-execution) newPayload critical path is a known scale limit; the real fix
/// is the tick-bucket candidate index (auto-liq Phase E), which visits only
/// liquidatable candidates. Overflow of THIS cap defers to the next update: the
/// registry is re-scanned every update and un-liquidated candidates stay underwater
/// until the mark moves, so nothing is permanently missed.
pub(super) const MAX_SWEEP_ACTIONS_PER_UPDATE: u32 = 50;

/// Total ADL fills allowed across ONE `updateIndexPrice` (shared by every liquidation
/// in the sweep). ADL closes a book-unfillable residual as forced trades against
/// opposite-side holders (scheme X: the opposite side, not the Insurance Fund, takes the
/// residual's shortfall wherever a representable price at or under `maxPrice` lets it — see
/// `adl::run_adl` for the cases that bill the fund); each fill writes two positions, so this
/// bounds the per-tx work on the delayed-execution critical path. A residual not fully closed
/// within the budget stays open and is re-swept next update. The fills already made stay
/// settled — including any bad debt they billed the fund (a `p_b == 0` short's shortfall, a
/// fallback winner's, an ISOLATED long's gap below a `maxPrice` its `p_b` is above) — and the
/// opposite side's offsetting gains persist. A long held at `maxPrice` has paid its filled slices'
/// gaps out of the rest's silo first, so the rest's bankruptcy price is higher at the next pass,
/// and a `maxPrice` raise before then makes the rest's winners pay it
/// (`adl::isolated_adl_price`).
const ADL_BUDGET_PER_UPDATE: u32 = 128;

/// Protocol-automatic liquidation sweep, run synchronously at the tail of
/// [`run_update_index_price`] after the new mark + funding are persisted (so the
/// `Liquidation` events attach to the oracle's updateIndexPrice receipt). Scans
/// the market's open-position registry and liquidates every candidate below
/// maintenance at the new mark.
///
/// Each candidate is attempted under its own journal checkpoint:
/// - an ISOLATED position ([`liquidate_position`]): `Liquidated` → commit the writes; healthy /
///   stale / unvaluable (`AboveMaintenance` / `NoPosition` / `Faulted`, J4) → revert (the sweep
///   leaves no trace — no event, no deferral, as the cross episode does for a leg it cannot price);
/// - a position CROSSED in force: judged on its ACCOUNT (`E < Σ_C MM`, the total health check
///   `margin::view::cross_health` — the account, its cross-leg blob and the legs' markets, no
///   position walk, cross P4) by the cross episode (`cross_liquidation::liquidate_cross_account`),
///   which starts at this market and spends the same step budget — `Healthy` → revert, anything
///   else → commit. The registry is a SET, so an account is processed at most once per sweep,
///   however many of its markets an episode touches.
///
/// Both are TOTAL in their valuation (J4): a position or leg that cannot be valued is skipped,
/// never an `Err`. An `Err` that either still returns before writing is the storage layer's (or,
/// for an isolated position, a funding payment its `i64` silo cannot hold — the account header is
/// `i128` and total since the T1 widening); that, or any
/// `Err` after the first write, still panics here rather than continuing the sweep past a
/// half-applied candidate. (The call shell's undo backstop would roll such a write set back;
/// turning these panics into a per-candidate rollback is a later step.)
fn run_liquidation_sweep<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    market: &crate::types::Market,
    mark_price: u64,
    // Shared with the trigger sweep, which runs FIRST and eats from the same pot — see
    // `run_deferred_sweeps`. Being starved here is safe (a liquidation deferred is a liquidation
    // delayed); being starved there is a user's stop-loss not firing.
    budget: &mut u32,
    // This market's mark was published by THIS transaction (an oracle tick) — exempt from the
    // cross episode's stale-mark guard. `false` on a drain.
    fresh_mark: bool,
) -> Result<bool, PerpError> {
    // Snapshot the registry (owned Vec, deterministic insertion order). Liquidations
    // mutate the live registry via save_position, but iterating the snapshot is stable;
    // a candidate already closed by an earlier cascade in this sweep resolves to
    // NoPosition (skipped), and cascade-created candidates are picked up next update.
    let candidates = storage::load_position_registry(context, market_id)?;
    // One ADL-fill budget shared across every liquidation in this sweep (bounds per-tx
    // ADL work regardless of how many positions liquidate).
    let mut adl_budget = ADL_BUDGET_PER_UPDATE;
    // Set by any liquidation that stopped on a PER-CALL budget rather than on the market's state.
    // Today that is the distinct-maker cap inside the book leg — whose rest that pass leaves open
    // rather than ADL'd, for the drain to walk the book again (Q6); the shared ADL budget is read
    // directly below, since it lives here.
    let mut deferred = false;
    for user in candidates {
        if *budget == 0 {
            // Stopped on the cap with at least one candidate unexamined. Conservative: that
            // candidate may well be healthy, so this can report deferral where none exists — the
            // drain then finds nothing and clears the bit. Reporting a FALSE NEGATIVE here would be
            // the harmful direction, and the `break` cannot produce one.
            return Ok(true);
        }
        // ── A position CROSSED in force: the ACCOUNT is the candidate ──
        let crossed = {
            let pos = storage::load_position_ref(context, user, market_id)?;
            pos.amount != 0
                && crate::margin::margin_type::effective_margin_type(&pos)
                    == crate::types::MarginType::Crossed
        };
        // Healthy candidates are write-free (funding is computed in memory and only applied when
        // liquidatable), so reverting their checkpoint is a no-op for perp state by construction —
        // it only balances the EVM side (warm marks); the `cfg(test)` guard below pins that. A
        // liquidation that FAILS mid-apply still halts loudly rather than skip silently (the
        // panics below — a per-candidate rollback that continues the sweep is a later step). An
        // `Err` before the first write is never a valuation fault (the check phases are total,
        // J4): halted on too.
        #[cfg(test)]
        let undo_before = context.perp_undo_len();
        let cp = context.checkpoint();
        let wrote = if crossed {
            let caller = cross_liquidation::EpisodeCaller {
                sweep_market: Some(market_id),
                fresh_market: fresh_mark.then_some(market_id),
                liquidator: Address::ZERO,
            };
            match cross_liquidation::liquidate_cross_account(
                context,
                user,
                market_id,
                caller,
                budget,
                &mut adl_budget,
                &mut deferred,
            ) {
                // Healthy: zero perp writes were made.
                Ok(cross_liquidation::CrossLiquidationOutcome::Healthy) => false,
                // The episode spent its own steps out of `budget`.
                Ok(_) => true,
                Err(e) => {
                    panic!(
                        "liquidation sweep: the cross liquidation episode failed mid-apply \
                         (commit-only invariant): {e:?}"
                    );
                }
            }
        } else {
            match liquidate_position(
                context,
                user,
                market_id,
                market,
                mark_price,
                Address::ZERO,
                &mut adl_budget,
                &mut deferred,
            ) {
                Ok(LiquidationOutcome::Liquidated { .. }) => {
                    *budget -= 1;
                    true
                }
                // AboveMaintenance / NoPosition / Faulted: zero perp writes were made.
                Ok(_) => false,
                Err(e) => {
                    panic!(
                        "liquidation sweep: an isolated liquidation failed — a storage-layer error, \
                         or an error after its first write (commit-only invariant): {e:?}"
                    );
                }
            }
        };
        if wrote {
            context.checkpoint_commit();
        } else {
            // The revert below must be a no-op for perp state: no write on either tier and no
            // touched/settle mark since the checkpoint (all of those push undo records, which a
            // rollback would undo — silently changing what this outcome left behind). Undo
            // lengths, not write counts, so the call-scoped marks are covered too.
            #[cfg(test)]
            assert_eq!(
                context.perp_undo_len(),
                undo_before,
                "no-write liquidation outcome for {user} left perp undo records: its revert \
                 would roll back state the outcome claims it never touched"
            );
            context.checkpoint_revert(cp);
        }
    }
    // Walked every candidate without hitting the cap.
    //
    // ⚠️ That is NOT "there is nothing liquidatable". This function reports CAP PRESSURE — work a
    // LATER ATTEMPT IN THE SAME BLOCK could finish because a budget, not the market, stopped it:
    //
    //   * the shared sweep budget            -> the early `return Ok(true)` above
    //   * the shared ADL fill budget         -> `adl_budget == 0` here
    //   * the per-match distinct-maker cap   -> `deferred`, set by the book leg
    //
    // All three reset on the next call, so `drainDeferredWork` genuinely makes progress on each.
    // For the maker cap that progress is the book itself: the capped rest was not ADL'd, each
    // capped pass takes at least 128 resting orders off the in-band book, and a pass is deferred
    // only when it also closed something (`liquidate_position`), so the cap stops a bounded number
    // of passes and the rest then reaches ADL.
    // What this does NOT report, deliberately, is a residual with no eligible counterparty: that
    // outcome is identical until the mark, the book or the position set changes, so flagging it
    // would spin a keeper's `while (drain())` forever for nothing.
    //
    // `adl_budget == 0` can be a false POSITIVE (the last fill may have been the last one needed);
    // the drain then finds nothing and clears the bit. A false NEGATIVE would be the harmful
    // direction and neither term can produce one.
    Ok(adl_budget == 0 || deferred)
}

/// The two capped sweeps, in order, plus the `Market::deferred_work` bookkeeping they share.
///
/// Both the oracle path and [`run_drain_deferred_work`] go through here, so the ORDER and the bit's
/// meaning are defined once. Returns whether work was left behind.
///
/// # The order is not arbitrary
///
/// The band GC runs FIRST. Every level it removes was already unmatchable to a liquidation close
/// banded on the same mark, so it cannot reduce what the close absorbs or flip a book-absorbed
/// close into an insurance-fund or ADL one. What it does change is the BBO — and running first is
/// what makes that safe: nothing has touched the book yet in this call, so the `best_bid`/`best_ask`
/// cache is provably live, which is the documented precondition of the cheap
/// [`crate::trading::remove_from_book_after_cancel`] variant. Running after the sweep would hand it
/// a cache rewritten by an arbitrary number of matches and mid-match auto-cancels.
///
/// That holds identically on the drain path, which is why the drain can reuse this wholesale: a
/// drain transaction has touched nothing either.
///
/// # The bit is written ONLY on transition
///
/// A no-op drain (bit already `0`, both sweeps clean) must cost one `Market` read and NOTHING else;
/// writing `0` over `0` would turn the cheap keeper poll into a per-call storage write. On the
/// oracle path the saving is nominal — `save_mark_price` re-emits the `Market` blob every update
/// anyway — but the rule belongs here rather than at one call site.
pub(super) fn run_deferred_sweeps<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    market: &Market,
    // `IndexPriceState.timestamp` of `mark_price` — the trailing structure's tick sequence.
    seq: u64,
    mark_price: u64,
    // `mark_price` was published by THIS transaction (the oracle path), not re-read (the drain).
    fresh_mark: bool,
) -> Result<bool, PerpError> {
    // ── Trailing stops, step 1: fold the mark into the peaks — FIRST and NOT budgeted ─────────
    //
    // A peak the budget skipped would make a stop fire later than it should, and a skipped tick
    // can never be replayed, so this is the one leg that always runs in full. It is idempotent at
    // a fixed `(seq, mark)`, which is what lets the drain call this whole function again.
    crate::trading::algo::trailing::on_mark(context, market_id, seq, mark_price)?;

    let gc_deferred = run_out_of_band_expiry_sweep(context, market_id, market)?;

    // ── ONE budget, consumed in order: triggers, then liquidations ───────────────────────────
    //
    // Triggers go first, and not merely out of politeness to the user. A stop-loss that executes
    // REMOVES the position the liquidation sweep would otherwise have had to handle, so the two
    // are not competing for the same work — spending here reduces what is left to spend below.
    // The reverse order is strictly worse: a user whose stop did not fire BECAUSE we spent the
    // budget liquidating them is the one outcome nobody can defend.
    //
    // Sharing one counter rather than giving triggers their own cap keeps the per-tick gas bound
    // a single number, so the argument for it does not have to be re-derived.
    let mut budget = MAX_SWEEP_ACTIONS_PER_UPDATE;
    // ── A DEACTIVATED market converts no conditional order ───────────────────────────────────
    //
    // `updateMarket(active = false)` stops every new order, and a fired conditional IS a new order:
    // `place_order_core` would refuse it write-clean ("market not active"), and `fire` treats a
    // refusal as an OUTCOME — the order would be SPENT (`TriggerRejected`) although nothing traded,
    // so a pause would quietly destroy every stop-loss the next ticks crossed. So the three legs
    // that turn a conditional into something else — fixed fires, trailing fires, trailing
    // activations — wait for reactivation. The peaks (`on_mark` above) keep following the
    // published mark, so an activated trailing stop trails through the pause.
    //
    // A skipped leg reports NO deferral: its work is not budget-bound, a drain could do nothing
    // with it, and a set bit would spin a keeper's `while (drain())` for the whole pause. Nothing
    // is lost by that either — none of these legs is latched, so the first tick after
    // reactivation re-derives everything from its own mark (and an activation then starts its
    // peak at that mark), exactly as for work a budget left undrained.
    let (trigger_deferred, trailing_deferred, activation_deferred) = if market.active {
        let trigger_deferred =
            crate::trading::algo::run_trigger_sweep(
                context,
                market_id,
                market,
                mark_price,
                &mut budget,
            )?;
        // Trailing fires share the pot, after the fixed triggers (no price-priority merge between
        // the two: it would only matter on overflow, which the drain finishes at the same mark). A
        // SEPARATE call, because the fixed sweep returns early when the budget runs out.
        let trailing_deferred =
            crate::trading::algo::trailing::run_fire_sweep(
                context,
                market_id,
                market,
                mark_price,
                &mut budget,
            )?;
        // Activations on their OWN cap: a crowd of crossing activation prices must not spend the
        // budget stop-losses and liquidations need. AFTER the fire walk, and the order is
        // load-bearing: a fire in this tick can END a position — as the taker, or as the maker
        // another owner's fired order hits — that a pending trailing stop is bound to, and only
        // fires-then-activations sees that at activation and spends the stop as `PositionClosed`
        // instead of activating it on a position that no longer exists. (L4 — a new activation
        // cannot fire on its own tick — covers only the other direction: nothing activated here
        // could have fired in the walk above.) Pinned by `kill_t19_*` in the trailing spec suite.
        let mut activation_cap =
            crate::trading::algo::trailing::MAX_TRAILING_ACTIVATIONS_PER_UPDATE;
        let activation_deferred = crate::trading::algo::trailing::run_activation_sweep(
            context,
            market_id,
            market,
            seq,
            mark_price,
            &mut activation_cap,
        )?;
        (trigger_deferred, trailing_deferred, activation_deferred)
    } else {
        (false, false, false)
    };
    let sweep_deferred =
        run_liquidation_sweep(context, market_id, market, mark_price, &mut budget, fresh_mark)?;
    let deferred = gc_deferred
        || trigger_deferred
        || trailing_deferred
        || activation_deferred
        || sweep_deferred;

    if (market.deferred_work != 0) != deferred {
        storage::save_deferred_work(context, market_id, deferred)?;
    }
    Ok(deferred)
}
