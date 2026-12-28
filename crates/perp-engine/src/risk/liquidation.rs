//! Liquidation: the ISOLATED close, the clearance fee, `liquidate`, and the per-update
//! liquidation sweep with the deferred-work driver that runs it.

use super::*;

// ── Liquidation ───────────────────────────────────────────────────────────────

/// Result of a single `liquidate_position` attempt (the test-only check-then-apply wrapper).
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LiquidationOutcome {
    /// Position was closed; carries the pre-close signed amount and the clearance
    /// fee credited to the Insurance Fund.
    Liquidated { amount: i64, reward: u64 },
    /// No open position (`amount == 0`) — nothing to do.
    NoPosition,
    /// Position is at or above the maintenance-margin threshold — not liquidatable.
    AboveMaintenance,
    /// DEFENSIVE (T2): valuation at the mark left the representable range — the notional or the
    /// maintenance requirement overflowed, which the market's position bound (Q7) rules out — so
    /// the position cannot be judged: nothing written (J4, the cross episode's rule for a leg it
    /// cannot price). Pending funding no longer gets here: it is judged exactly, and a
    /// funding-bankrupt position is `Liquidated`.
    Faulted,
    /// The position is QUARANTINED (T4: the sweep's attempt on it faulted and was rolled back):
    /// nothing written; no sweep or `liquidate()` touches it until its life ends.
    Quarantined,
}

/// The ISOLATED maintenance verdict on `pos` at `mark_price`, with its pending funding at
/// `funding_index` folded into the silo — `Some(true)` at or above maintenance, `Some(false)`
/// liquidatable, `None` (DEFENSIVE) when the notional or the requirement leaves the representable
/// range (J4), which the market's position bound (Q7) rules out.
///
/// Pure arithmetic, no storage: the same `pending_funding_payment` as the settlement, the silo
/// `M = pos.margin + payment` in `i128` (T2, D5-c — NOT narrowed: a funding debt or credit can take
/// it past `i64` either way), and the one maintenance predicate
/// (`math::is_above_maintenance_margin_i128`), which sums the value in `i128`. It runs FIRST so that
/// an arithmetic fault in VALUING the position — a property of the price, not a bug — is a
/// write-free `Faulted` refusal rather than an `Err`: inside the sweep an `Err` is a skipped
/// candidate (T4), and one after the candidate's checkpoint opened quarantines it, which a price
/// move must not do.
///
/// A FUNDING-BANKRUPT position is `Some(false)`, never `None` (T2): with `M < i64::MIN` its value
/// `notional + vQuote + M` is below 0 — `|notional| ≤ i64::MAX` (Q7), and `vQuote ≤ 0` for a long,
/// `≤ i64::MAX` for a short, so `uPnL ≤ i64::MAX` and the value `≤ i64::MAX + M < 0 ≤ MM`. The
/// APPLY then settles that silo in the liquidation's floor/cap mode
/// (`funding::compute_liquidation_funding_settlement`), so the settled position always gets the
/// verdict given here or the floor/cap moved the excess. This used to be `Faulted` — the payment
/// or the silo past `i64`, then the equity's own `i64` gate — and under T4 a funding-bankrupt
/// position nobody could judge would sit open, unliquidatable, while its debt grew.
fn isolated_maintenance_verdict(
    market: &Market,
    mark_price: u64,
    pos: &crate::types::PerpPosition,
    funding_index: i128,
) -> Option<bool> {
    // `Err` only within `2^63` of `i128`'s range (`calc_funding_payment`).
    let payment = crate::risk::funding::pending_funding_payment(funding_index, pos, market).ok()?;
    let margin = i128::from(pos.margin).checked_add(payment)?;
    crate::math::is_above_maintenance_margin_i128(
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

/// The write-free half of an ISOLATED liquidation: the CHECK ([`check_isolated_liquidation`]).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum IsolatedCheck {
    /// No open position (`amount == 0`) — nothing to do.
    NoPosition,
    /// The position is QUARANTINED (T4): an earlier sweep attempt on it faulted after its
    /// checkpoint opened and was rolled back. No sweep, `liquidate()` or ADL ranking touches it
    /// until its life ends (a full close or a flip, by any route), which ends the quarantine.
    Quarantined,
    /// DEFENSIVE (T2): valuation at the mark left the representable range — the notional or the
    /// maintenance requirement overflowed, which the market's position bound (Q7) rules out — so the
    /// position cannot be judged (J4, the cross episode's rule for a leg it cannot price). Pending
    /// funding is judged exactly ([`isolated_maintenance_verdict`]) and never gets here.
    Faulted,
    /// At or above the maintenance-margin threshold — not liquidatable.
    AboveMaintenance,
    /// Below maintenance: the position as loaded, for [`apply_isolated_liquidation`].
    Liquidatable(crate::types::PerpPosition),
}

/// The CHECK of an ISOLATED liquidation of `user` in `market_id` at `mark_price`: ZERO writes on
/// every return. The caller holds the loaded `market` and a non-zero `mark_price`.
///
/// A position CROSSED in force is never brought here: both callers route it to the account-level
/// episode (`cross_liquidation`). Everything an ISOLATED liquidation does — a per-position
/// maintenance test on the silo, a close of this one market, a clearance fee capped at what this
/// close returns — is undefined for it (it has no silo: `pos.margin == 0`, so the predicate would
/// call it insolvent on its first unit of loss, and its losses settle against the shared wallet).
/// So that is unreachable, and answered `AboveMaintenance` with no write rather than with an `Err`
/// (inside the sweep an `Err` is a skipped candidate, T4).
///
/// TOTAL in its valuation (J4): the position is judged with its pending funding folded in
/// ([`isolated_maintenance_verdict`], pure arithmetic, in `i128` — so the charge counts toward
/// insolvency, a funding DEBT past `i64` included, which makes the position liquidatable), and a
/// valuation that leaves the representable range (defensive: a notional past `i64`) is `Faulted`,
/// never an `Err`. What can still `Err` is the storage layer (a node fault: `Fatal`) and a blob that does
/// not decode (a `Reject` — inside the sweep, a pre-checkpoint skip with no quarantine). A healthy
/// candidate costs its position (`_ref`, no clone) and the market's funding state — never the
/// account: the funding header is built only for a position found liquidatable.
pub(crate) fn check_isolated_liquidation<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
    market: &crate::types::Market,
    mark_price: u64,
) -> Result<IsolatedCheck, PerpError> {
    let pos = storage::load_position_ref(context, user, market_id)?;
    if pos.amount == 0 {
        return Ok(IsolatedCheck::NoPosition);
    }
    if crate::margin::margin_type::effective_margin_type(&pos)
        == crate::types::MarginType::Crossed
    {
        debug_assert!(false, "check_isolated_liquidation: a CROSSED position must be routed to the episode");
        return Ok(IsolatedCheck::AboveMaintenance);
    }
    if pos.liq_quarantined {
        return Ok(IsolatedCheck::Quarantined);
    }
    // validate-then-apply (#23): the verdict is computed IN MEMORY (funding writes nothing), so an
    // AboveMaintenance outcome leaves ZERO writes — what makes the sweep's healthy-candidate scan
    // write-free (it opens no checkpoint for one at all, T4) and manual `liquidate()` refuse
    // cleanly. The verdict reads the index from `FundingState` as the settlement does.
    let funding_index = storage::load_funding_state(context, market_id)?.cumulative_funding_index;
    Ok(match isolated_maintenance_verdict(market, mark_price, &pos, funding_index) {
        None => IsolatedCheck::Faulted,
        Some(true) => IsolatedCheck::AboveMaintenance,
        Some(false) => IsolatedCheck::Liquidatable((*pos).clone()),
    })
}

/// The test-only CHECK-then-APPLY of one ISOLATED liquidation, mapped onto [`LiquidationOutcome`]
/// (the sweep and `liquidate()` call the two halves themselves).
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn liquidate_position<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
    market: &crate::types::Market,
    mark_price: u64,
    liquidator: Address,
    adl_budget: &mut u32,
    deferred: &mut bool,
) -> Result<LiquidationOutcome, PerpError> {
    Ok(match check_isolated_liquidation(context, user, market_id, market, mark_price)? {
        IsolatedCheck::NoPosition => LiquidationOutcome::NoPosition,
        IsolatedCheck::Quarantined => LiquidationOutcome::Quarantined,
        IsolatedCheck::Faulted => LiquidationOutcome::Faulted,
        IsolatedCheck::AboveMaintenance => LiquidationOutcome::AboveMaintenance,
        IsolatedCheck::Liquidatable(pos) => {
            let (amount, reward) = apply_isolated_liquidation(
                context, user, market_id, market, mark_price, liquidator, pos, adl_budget,
                deferred,
            )?;
            LiquidationOutcome::Liquidated { amount, reward }
        }
    })
}

/// The APPLY of an ISOLATED liquidation of `pos` (what [`check_isolated_liquidation`] found
/// `Liquidatable`, nothing written since): settles the funding, closes through the orderbook, hands
/// the rest the book cannot take to ADL, charges the clearance fee to the IF and emits
/// `Liquidation`. Returns `(amount, clearance_fee)`: the pre-close signed amount and the fee
/// credited to the Insurance Fund. Shared by the manual `liquidate` entry point (`run_liquidate`)
/// and the protocol-automatic sweep (`run_liquidation_sweep`).
///
/// It writes almost at once (the funding settle, the cancel-all). Every refusal is the check's, so
/// an `Err` from here is an engine fault — inside the sweep it runs under the candidate's own
/// checkpoint, is rolled back by it, and the candidate is skipped and quarantined (T4); in
/// `liquidate()` it reverts the call.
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
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_isolated_liquidation<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
    market: &crate::types::Market,
    mark_price: u64,
    liquidator: Address,
    mut pos: crate::types::PerpPosition,
    adl_budget: &mut u32,
    // `deferred`: OR-ed with `true` when this liquidation left work a LATER ATTEMPT IN THE SAME
    // BLOCK could finish — i.e. it stopped on a per-call budget, not on the market's actual state.
    // Threaded like `adl_budget` rather than returned.
    deferred: &mut bool,
) -> Result<(i64, u64), PerpError> {
    // Funding settles against `pos.margin` only, so this path does not load/write the account for
    // it: the load existed solely to hand the wallet to the settlement, and the matching
    // `save_account` would have re-written a byte-identical blob (and emitted a spurious
    // `AccountBalanceChanged` for a balance that did not move). The liquidation's real wallet
    // movements happen inside the close legs, which write the account themselves.
    //
    // ── The settle is TOTAL here: the liquidation's floor/cap mode (T2, D5-d) ─────────────────────
    //
    // `compute_liquidation_funding_settlement` settles ANY pending payment (`i128`), so this APPLY
    // has no reachable `Err` of its own — a funding-bankrupt position is liquidated, never skipped
    // and quarantined (T4). A silo the payment would take out of `[−(2^63 − 1), i64::MAX]`:
    //
    // * FLOOR — `M < −(2^63 − 1)`: the silo lands at `−(2^63 − 1)` and `F − M` is bad debt the
    //   insurance fund absorbs now (`apply_funding_settlement`, between `FundingSettled` and the
    //   group header). The position is bankrupt at every price (`uPnL ≤ i64::MAX`), so its close
    //   always leaves a shortfall `−(uPnL_p + F)` at its close price `p` — bad debt too — and the
    //   two sum to `−(uPnL_p + M)`, EXACTLY the shortfall of the unfloored silo. ASSUMPTION (H5):
    //   the prepayment is exact if the floored position closes before any further funding. A rest
    //   left open (an ADL budget or maker-cap deferral) that later RECEIVES funding can recover
    //   above zero — the fund has then overpaid by at most the credits accrued after the floor; one
    //   that keeps PAYING just deepens the same bankrupt silo.
    // * CAP — `M > i64::MAX` (only a SHORT can get here liquidatable: `|N| ≈ i64::MAX` entered cheap,
    //   a silo near `i64::MAX`, then a funding credit): the silo lands at `i64::MAX` and `X =
    //   M − i64::MAX` is credited to the owner's perp wallet below. `uPnL ≥ −i64::MAX`, so the capped
    //   equity `uPnL + i64::MAX ≥ 0` at every representable price: the capped position is solvent
    //   everywhere and its close returns `uPnL_p + i64::MAX`, so `W_final = W + X + uPnL_p + i64::MAX
    //   = W + uPnL_p + M` — the exact model's wallet once the position is FULLY closed. The spill is
    //   real money movement, though (H4): `X` leaves the silo now, becomes FREE collateral in the
    //   cross wallet (withdrawable, `X`-gated like any wallet cash), and stops backing a rest this
    //   pass leaves open; if later funding then bankrupts that rest, the insurance fund pays a
    //   shortfall `X` would have covered. The clearance fee's J5 base is read BEFORE the spill, so a
    //   full close's fee cap is the exact model's close credit `M + uPnL_p`.
    //
    // `None` (in the settle): this path deliberately does NOT load the account up front, and the
    // header the funding group needs is only built when funding actually moved money.
    let (pending_funding, silo_excess) =
        crate::risk::funding::compute_liquidation_funding_settlement(context, user, market, &mut pos)?;
    debug_assert!(
        silo_excess != crate::risk::funding::SiloExcess::default()
            || matches!(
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
        "the settled position must get the verdict `isolated_maintenance_verdict` gave it \
         (or the floor/cap moved the excess)"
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
        apply_funding_settlement(context, p, silo_excess.to_insurance_fund)?;
    }
    // `FundingFee`: the ONLY thing this write persists is what the funding settle did in
    // memory — the funding credit/charge on `pos.margin` plus the `last_funding_index` re-anchor.
    // The close's own legs mark with their own reasons below. Normally superseded: the close
    // publishes for this user and clears the mark. It survives to the drain only when the close
    // publishes nothing at all (empty book AND an insolvent residual AND no eligible ADL holder),
    // where it then meets the clearance fee's `InsuranceClear` and merges to `Multiple`.
    storage::save_position(context, user, market_id, &pos, AccountUpdateReason::FundingFee)?;
    // The CAP's spill (D5-d): the credit the silo's `i64::MAX` could not hold, to the owner's perp
    // wallet — `FundingFee`, the header just published already shows it. J5's base (H4) is the
    // wallet BEFORE it, read here; otherwise it is read after the cancel-all below, as always.
    let mut pre_spill_wallet = None;
    if silo_excess.to_wallet > 0 {
        pre_spill_wallet = Some(storage::load_account_ref(context, user)?.perp_wallet_balance);
        storage::mutate_account_balance(context, user, AccountUpdateReason::FundingFee, |a| {
            a.credit_perp_total_wide(silo_excess.to_wallet)
        })?;
    }
    // Those writes MARK the user, but they persist EXACTLY the `pos` (and the spilled wallet) the
    // group `apply_funding_settlement` just published was derived from — nothing touches them in
    // between — so the end-of-call drain would repeat that payload as a 0-position group with no
    // news in it. Clear it, on the same structural-equality argument as `run_adl`'s loser clear,
    // and only when something really was published.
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
    // position (it settles against `pos.margin`), and after the cancel-all, which moves no money —
    // but BEFORE the CAP's spill when there was one (H4: read above), so the cap sees the exact
    // model's close credit.
    let pre_close_wallet = match pre_spill_wallet {
        Some(w) => w,
        None => storage::load_account_ref(context, user)?.perp_wallet_balance,
    };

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
        // position on the other side to absorb it, and nothing even recorded the imbalance (no
        // open interest was kept then; `MarketHot::open_interest`, the long side maintained by
        // `save_position` since the freeze round, would now show it). Routing it through ADL
        // makes "a position is only ever closed against another position" an UNCONDITIONAL
        // invariant — see `liquidation_conserves_sigma_amount`.
        //
        // The accepted cost is that ADL now fires in any move fast enough to put the book outside
        // the fill-time band, i.e. routinely rather than exceptionally, and that a residual with no
        // eligible counterparty stays open below maintenance instead of being force-closed. Both
        // are deliberate: the frequency is held down by capping leverage and shortening the price
        // update interval, and a deferred position was already the behaviour for insolvent
        // residuals.
        run_adl(context, user, market, mark_price, adl_budget, None)?;
    }

    // ── THE CLEARANCE FEE: a SHARE of what the close left (O17, Q35) ───────────────────────────
    //
    // Owner decision O17 (`docs/perpdex-vault-custody-spec.md` §13): the fee is
    // `liquidation_fee_rate_bps / 10_000` of the VALUE LEFT AFTER THE CLOSE — 5000 = 50% on the
    // testnet — and for an isolated position that value is the CLOSE CREDIT the close returned to
    // the wallet (the silo margin it released plus the realized PnL). It replaces owner decision
    // Q3's `notional(mark, closed) × rate` capped at that credit (Binance's Liquidation Clearance
    // Fee). Computed here, and the FINAL fee is handed to [`charge_clearance_fee`] (§13.3: a cross
    // fee is capped after the rate is applied, so the rate cannot be the charger's).
    //
    // ── THE BASE: J5's `min(close credit, max(0, W_post))` ──────────────────────────────────────
    //
    // The fee is debited from `perp_wallet_balance`, and since cross margin (P2) that is the CROSS
    // wallet: an isolated liquidation's fee must never draw on the collateral of the account's
    // cross positions. Binance deducts it "from the assets made available for the position", i.e.
    // from what the close releases. So the base is the close CREDIT — the wallet's rise across the
    // two close legs (`apply_position_fill` releases the silo plus the realized PnL into it; a fill
    // worse than the bankruptcy price returns nothing, its shortfall being bad debt) — and never
    // more than the wallet then holds: a close credit that only netted a pre-existing negative
    // wallet (a receivable) toward zero is not cash to charge, and a fee must never create or
    // deepen a deficit. `fee ≤ close credit`, so the cross side ends no lower than before the
    // close.
    //
    // ── ON WHAT THIS CALL ACTUALLY CLOSED ──────────────────────────────────────────────────────
    //
    // A liquidation does NOT always finish in one call: the book leg can stop on the band or the
    // distinct-maker cap, and the ADL leg on the shared fill budget or on too little eligible
    // opposite interest. The position then stays open and is re-swept. Each pass charges its own
    // close credit, so the rounds sum to the fee one pass would have charged on the sum of their
    // credits, up to one unit of flooring per round — no state remembers that this victim was
    // already charged. (That holds for ISOLATED only: a CROSSED close split over passes pays no
    // more, and usually less, than one pass — see `cross_liquidation`'s fee.) A call that closed
    // NOTHING — empty book, no ADL budget, or the funding CAP's spill alone raising the wallet —
    // charges nothing (`closed_quantity == 0`).
    //
    // ⚠️ So a BANKRUPT isolated liquidation pays (almost) nothing — Binance's "no clearance fee for
    // a bankrupt position" holds up to a share of ROUNDING DUST, not exactly. Closed through the
    // book worse than its bankruptcy price, it returns nothing and pays 0 — as does a long's
    // residual ADL'd at a `maxPrice` below its `P_b` (`adl::isolated_adl_price`; the gap is bad
    // debt). Otherwise its book-unfillable residual is ADL'd AT its bankruptcy price `P_b`, which
    // `calc_bankruptcy_price` rounds in the position's favour, so that close returns the equity
    // surplus `S` left at `P_b`: up to one price unit's worth of the residual `q` —
    // `0 ≤ S ≤ calc_value(1, q)` (one more on a short), and `≤ calc_value(1, q) − 1` wherever
    // `pd + bd ≤ 6`, as on every devnet market — plus at most a quote unit per ADL fill of flooring
    // where `pd + bd > 6` or the close is partial. That dust IS the close credit, so the fee is
    // `⌊S × bps / 10_000⌋` and the victim keeps the rest. The devnet gate's case — long 0.01 BTC @
    // $100,000 on a 332_333_333 silo, mark $40,000: `P_b = 6_676_667`, `S = 33`, fee 16 at 5000
    // bps — is pinned by
    // `a_bankrupt_isolated_adl_pays_its_bankruptcy_price_rounding_dust_as_the_clearance_fee`. A
    // book fill BETTER than `P_b` is no dust: it realizes a real surplus, charged its share.
    let post_amount = storage::load_position_ref(context, user, market_id)?.amount;
    let closed_quantity = liquidation_quantity.saturating_sub(post_amount.unsigned_abs());
    let post_close_wallet = storage::load_account_ref(context, user)?.perp_wallet_balance;
    // `i128` wallets (exact): no cast.
    let close_credit = (post_close_wallet - pre_close_wallet).max(0);
    let base = close_credit.min(post_close_wallet.max(0));
    let clearance_fee = charge_clearance_fee(
        context,
        user,
        closed_quantity,
        share_bps(base, market.liquidation_fee_rate_bps),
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

    Ok((liq_amount, clearance_fee))
}

/// `⌊max(0, value) × bps / 10_000⌋` — the clearance fee's rate applied to a value (O17: the share
/// of what a close left), floored once. EXACT and TOTAL: the product is formed in `U256`
/// (`value < 2^127`, `bps < 2^32`), and the result is at most `value` for `bps ≤ 10_000`
/// (`MAX_LIQUIDATION_FEE_RATE_BPS`), so it fits an `i128`; a corrupt `bps` past that saturates.
pub(crate) fn share_bps(value: i128, bps: u32) -> i128 {
    use alloy_primitives::U256;
    if value <= 0 || bps == 0 {
        return 0;
    }
    let q = U256::from(value.unsigned_abs()) * U256::from(bps) / U256::from(10_000u32);
    i128::try_from(u128::try_from(q).unwrap_or(u128::MAX)).unwrap_or(i128::MAX)
}

/// Charge the liquidation clearance fee `fee` — FINAL, computed by the caller (§13.3) — to
/// `user`'s perp wallet and credit it to the insurance fund. Returns the fee charged.
///
/// The caller computes the fee because the two margin types differ in it (O17): an ISOLATED
/// liquidation passes `⌊min(close credit, max(0, W_post)) × bps / 10_000⌋` (Q35, see
/// `liquidate_position`), a CROSS one each phase's `min(due, ⌊headroom × bps / 10_000⌋)` (Q33 /
/// Q34, see `cross_liquidation`) — a cap applied AFTER the rate, so the rate cannot be applied
/// here (it would be applied twice on the cross side). A call that closed nothing
/// (`closed_quantity == 0`) or a fee `≤ 0` charges nothing, writes nothing and emits nothing.
///
/// TOTAL (J4) beyond the storage layer: the fee is clamped to `i64::MAX` (the per-operation amount
/// `debit_perp` takes, and the `int64 delta` of `InsuranceFundChanged`; C-7), so `debit_perp`
/// cannot fail. It never binds on a reachable state: either caller's fee is at most `bps / 10_000`
/// of a value the liquidation has just computed from positions Q7 holds within `i64`. The wallet
/// is `i128` (exact) and the fund an `i128` credited with saturation (Q23, unreachable) — a
/// negative fund is filled first (O15).
pub(crate) fn charge_clearance_fee<H: PerpHost>(
    context: &mut H,
    user: Address,
    closed_quantity: u64,
    fee: i128,
) -> Result<u64, PerpError> {
    if closed_quantity == 0 || fee <= 0 {
        return Ok(0);
    }
    // C-7: at most `i64::MAX` — the conversion IS that `min` (total, no `as`).
    let delta = i64::try_from(fee).unwrap_or(i64::MAX);
    // `delta > 0`, so this is the same value as a `u64`.
    let fee = delta.unsigned_abs();
    let old_if = storage::load_insurance_fund(context)?;
    let mut account = storage::load_account(context, user)?;
    account.debit_perp(fee)?;
    // `InsuranceClear`: the counterparty of this wallet move IS the insurance fund — the clearance
    // fee is debited here and credited to the fund just below.
    storage::save_account(context, user, account, AccountUpdateReason::InsuranceClear)?;
    let new_if = crate::risk::insurance::fund_plus(old_if, fee);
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
/// [`check_isolated_liquidation`] and [`apply_isolated_liquidation`]: decodes calldata, loads the
/// market + mark price (refusing a market with no oracle price), and maps the check to the
/// caller-facing result. `caller` is recorded as the liquidator.
///
/// An ISOLATED position is closed in one pass, which can leave a rest open: the book leg stopped
/// on the distinct-maker cap (never ADL'd — see [`apply_isolated_liquidation`]), or the ADL budget
/// ran out. Either sets the market's `deferred_work`, the sweep's rule, so `drainDeferredWork`
/// finishes it without waiting for the next tick. A position whose pending funding takes its silo
/// past `int64` is liquidated like any other (T2): the settle floors a debt at `−(2^63 − 1)`, the
/// excess to the insurance fund, and caps a credit at `2^63 − 1`, the excess to the owner's perp
/// wallet — never refused. One that cannot be valued at the mark (J4; defensive — a notional past
/// `i64`, which the position bound rules out) is refused write-free with
/// [`LIQUIDATE_FAULTED_REJECT`], as the sweep skips it. A QUARANTINED one
/// (T4 — the sweep's attempt on it faulted, `SweepItemSkipped`) is refused write-free with
/// [`LIQUIDATE_POSITION_QUARANTINED_REJECT`]; a CROSSED position whose ACCOUNT is quarantined
/// with [`LIQUIDATE_ACCOUNT_QUARANTINED_REJECT`]. A quarantine lasts until the position (CROSSED:
/// the account's last cross position) closes. A liquidatable ISOLATED position whose mark is older
/// than `STALE_MULT` price intervals is refused write-free with [`LIQUIDATE_MARK_STALE_REJECT`]
/// (v46 C, spec Q48 — the cross legs' rule; a flagged account takes the episode instead).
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
/// stopped publishing); once it ticks again, this call closes it. So is a HALTED market's leg (the
/// emergency stop: its mark and positions are frozen); once it resumes, this call closes it — after
/// that market's first push, if the frozen mark is by then stale (its age runs from the push that
/// computed it: halted pushes advance only the index). Gas stays flat.
pub fn run_liquidate<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = liquidateCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("liquidate: invalid calldata"))?;

    let market = storage::load_market_ref(context, args.marketId)?
        .ok_or_else(|| perp_err("liquidate: unknown market"))?;
    // The emergency stop (spec §5.3): nothing is liquidated on a HALTED market — its mark is
    // frozen, and so are its positions. Refused before anything else reads the user, so it also
    // covers the cross-episode route below (a keeper resumes an episode from another market).
    // Reduce-only liquidates as normal.
    if storage::effective_trading_status(context, &market)?.is_halted() {
        return Err(perp_err("liquidate: market halted"));
    }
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
    // is a resume, not the only way out.) A QUARANTINED account (T4) takes the same route, from
    // any market where it holds nothing, so the refusal names the quarantine.
    let route_to_episode = {
        let pos = storage::load_position_ref(context, args.user, args.marketId)?;
        if pos.amount != 0 {
            crate::margin::margin_type::effective_margin_type(&pos)
                == crate::types::MarginType::Crossed
        } else {
            storage::load_account_ref(context, args.user)?.has_liq_flags()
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
    match check_isolated_liquidation(context, args.user, args.marketId, &market, mark_price)? {
        // v46 C (spec Q48): no ISOLATED position is closed at a mark older than `STALE_MULT`
        // intervals outside a push — the cross legs' rule (Q10). Decided after the check, so
        // `no open position`, `above maintenance` and the other outcomes keep their texts and
        // precedence. A FLAGGED account takes the episode instead, as those outcomes do (the
        // episode skips stale legs itself); any other is refused, write-free.
        IsolatedCheck::Liquidatable(_)
            if cross_liquidation::liq_mark_is_stale(&market, context.timestamp()) =>
        {
            if storage::load_account_ref(context, args.user)?.in_liquidation() {
                return run_liquidate_episode(context, args.user, args.marketId, caller);
            }
            Err(perp_err(LIQUIDATE_MARK_STALE_REJECT))
        }
        IsolatedCheck::Liquidatable(pos) => {
            apply_isolated_liquidation(
                context,
                args.user,
                args.marketId,
                &market,
                mark_price,
                caller,
                pos,
                &mut adl_budget,
                &mut deferred,
            )?;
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
        IsolatedCheck::NoPosition => Err(perp_err("liquidate: no open position")),
        // An ISOLATED position above its own maintenance, one that cannot be valued at the mark
        // (J4), or a quarantined one (T4): nothing written (the check writes nothing). For a
        // FLAGGED account the call is the episode's instead — a keeper told "any `marketId`" may
        // well pick the market of a healthy (or quarantined) isolated position (P3 review) — and
        // the episode judges the account for itself.
        outcome @ (IsolatedCheck::AboveMaintenance
        | IsolatedCheck::Faulted
        | IsolatedCheck::Quarantined) => {
            if storage::load_account_ref(context, args.user)?.in_liquidation() {
                return run_liquidate_episode(context, args.user, args.marketId, caller);
            }
            Err(perp_err(match outcome {
                IsolatedCheck::Faulted => LIQUIDATE_FAULTED_REJECT,
                IsolatedCheck::Quarantined => LIQUIDATE_POSITION_QUARANTINED_REJECT,
                _ => "liquidate: position is above maintenance margin",
            }))
        }
    }
}

/// `liquidate()`'s refusal for a liquidatable ISOLATED position whose market's mark is older than
/// `STALE_MULT` (3) price intervals (v46 C, spec Q48): nothing written. The next push of that
/// market re-judges it at a fresh mark (its sweep is exempt from the rule).
pub(crate) const LIQUIDATE_MARK_STALE_REJECT: &str = "liquidate: mark price is stale";

/// `liquidate()`'s refusal for an ISOLATED position whose valuation at the mark leaves the
/// representable range (J4 — its notional or its maintenance requirement overflows): nothing
/// written. The sweep skips such a position the same way. DEFENSIVE since T2: the market's position
/// bound (Q7) keeps every notional valuable, and pending funding — which used to get here past
/// `i64` — is judged exactly, so a funding-bankrupt position is liquidated instead.
pub(crate) const LIQUIDATE_FAULTED_REJECT: &str =
    "liquidate: position cannot be valued at the mark price";

/// `liquidate()`'s refusal for a QUARANTINED ISOLATED position (T4: the sweep's attempt on it
/// faulted after its checkpoint opened and was rolled back, `SweepItemSkipped` kind 0): nothing
/// written. It lasts until the position's life ends, or until `rearmLiquidation(user, marketId, 0)`
/// (v46 E).
pub(crate) const LIQUIDATE_POSITION_QUARANTINED_REJECT: &str = "liquidate: position quarantined";

/// `liquidate()`'s refusal for an account whose CROSS liquidation is QUARANTINED (T4, the
/// account's `LIQ_FLAG_QUARANTINED` — `SweepItemSkipped` kind 1): nothing written, through any
/// market. It lasts until the account's last cross position closes, or until
/// `rearmLiquidation(user, marketId, 1)` (v46 E).
pub(crate) const LIQUIDATE_ACCOUNT_QUARANTINED_REJECT: &str = "liquidate: account quarantined";

/// `liquidate()`'s cross route: the account-level episode for `user` starting at `market_id`, with
/// a fresh [`cross_liquidation::MANUAL_CROSS_STEP_BUDGET`] steps and [`ADL_BUDGET_PER_UPDATE`] ADL
/// fills. A quarantined account (T4), and a healthy, unflagged one, are refused before any write.
fn run_liquidate_episode<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
    liquidator: Address,
) -> Result<Bytes, PerpError> {
    if storage::load_account_ref(context, user)?.liq_quarantined() {
        return Err(perp_err(LIQUIDATE_ACCOUNT_QUARANTINED_REJECT));
    }
    let check = cross_liquidation::check_cross_account(context, user)?;
    if !check.will_write() {
        return Err(perp_err(LIQUIDATE_CROSS_HEALTHY_REJECT));
    }
    let mut budget = cross_liquidation::MANUAL_CROSS_STEP_BUDGET;
    let mut adl_budget = ADL_BUDGET_PER_UPDATE;
    // No sweep owns this call: the episode writes any continuation to its market's `deferred_work`
    // directly, so this stays false. Nor does it report a stale-leg skip (no `SweepBacklog`).
    let mut deferred = false;
    let mut stale_skipped = false;
    let caller = cross_liquidation::EpisodeCaller {
        sweep_market: None,
        fresh_markets: &[],
        liquidator,
    };
    match cross_liquidation::liquidate_cross_account(
        context,
        user,
        market_id,
        caller,
        check,
        &mut budget,
        &mut adl_budget,
        &mut deferred,
        &mut stale_skipped,
    )? {
        // Unreachable after `will_write` (kept total: the same refusal, still write-free).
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
/// (load + pure check per healthy candidate, no checkpoint). That O(N) scan on the
/// (delayed-execution) newPayload critical path is a known scale limit; the real fix
/// is the tick-bucket candidate index (auto-liq Phase E), which visits only
/// liquidatable candidates. Overflow of THIS cap defers to the next update: the
/// registry is re-scanned every update and un-liquidated candidates stay underwater
/// until the mark moves, so nothing is permanently missed.
///
/// Per MARKET, like the caps below: each market of a price batch (`updateIndexPrices`) runs its
/// sweeps on counters of its own.
///
/// v44 (V3): this is the per-sweep total of PLACING trigger fires and liquidation steps. Trigger
/// fires that place an order spend at most [`MAX_TRIGGER_ACTIONS_PER_UPDATE`] of it, and the
/// liquidation sweep gets `50 − placing fires` (so never fewer than 20); fires that place nothing
/// are charged to [`MAX_NOOP_FIRES_PER_UPDATE`] instead (`run_deferred_sweeps`).
pub(super) const MAX_SWEEP_ACTIONS_PER_UPDATE: u32 = 50;

/// Max trigger fires that PLACE a child order — fixed stop-loss / take-profit conditionals and
/// trailing stops, combined — per `updateIndexPrice` / `drainDeferredWork` sweep (v44 V3, owner
/// 2026-12-13: "once 30 stops have triggered, start on the liquidations"). A placing fire is any
/// fire that reached the child's placement, whatever happened there: a fill, an unfilled expiry, a
/// matcher refusal (`TriggerRejected`), a faulted placement (`TriggerFaulted`), a touch-capped or
/// tranche re-arm. It is carved out of [`MAX_SWEEP_ACTIONS_PER_UPDATE`]: the liquidation sweep gets
/// what the placing fires left, at least `50 − 30 = 20`, so a crowd of stops can no longer starve
/// liquidations. `pub(crate)` so the trading-side tests can name it.
pub(crate) const MAX_TRIGGER_ACTIONS_PER_UPDATE: u32 = 30;

/// Max trigger fires that place NOTHING per sweep (v44 V3, Q19): the fired order had nothing to
/// close — the position it is bound to ended in a match that had no budget left to cancel it
/// (`AlgoOrderCancelled` 11, `PositionClosed`), or, for one bound to no position, its position is
/// flat, flipped or fully committed ahead of it (6, `ReduceOnlyWouldOpen`) — so it was
/// retired right after `AlgoOrderTriggered`. Its OWN cap, outside the 50: a reduce-only conditional
/// needs no position or margin at placement, so charging these to the 30 would let a zero-capital
/// account rest dummies one tick past the mark and push every real stop to the drain. Each costs a
/// level rewrite, a per-user list write, a delete and two logs (no matching), so 64 — the band GC's
/// and the trailing activations' cap — bounds them the same way.
pub(crate) const MAX_NOOP_FIRES_PER_UPDATE: u32 = 64;

const _: () = assert!(MAX_TRIGGER_ACTIONS_PER_UPDATE <= MAX_SWEEP_ACTIONS_PER_UPDATE);

/// Total ADL fills allowed in ONE market's sweep (shared by every liquidation in it). ADL closes a
/// book-unfillable residual as forced trades against opposite-side holders (scheme X: the opposite
/// side, not the Insurance Fund, takes the residual's shortfall wherever a representable price at
/// or under `maxPrice` lets it — see `adl::run_adl` for the cases that bill the fund); each fill
/// writes two positions, so this bounds the per-tx work on the delayed-execution critical path. A
/// residual not fully closed within the budget stays open and is re-swept next update. The fills
/// already made stay settled — including any bad debt they billed the fund (a `p_b == 0` short's
/// shortfall, a fallback winner's, an ISOLATED long's gap below a `maxPrice` its `p_b` is above) —
/// and the opposite side's offsetting gains persist. A long held at `maxPrice` has paid its filled
/// slices' gaps out of the rest's silo first, so the rest's bankruptcy price is higher at the next
/// pass, and a `maxPrice` raise before then makes the rest's winners pay it
/// (`adl::isolated_adl_price`).
const ADL_BUDGET_PER_UPDATE: u32 = 128;

/// Protocol-automatic liquidation sweep of one market, run synchronously inside the oracle push
/// after the new mark + funding are persisted (so the `Liquidation` events attach to that
/// receipt) — in a price batch after the prices and the stops of EVERY market of it. Scans
/// the market's open-position registry and liquidates every candidate below
/// maintenance at the new mark.
///
/// # Each candidate in three stages (T4)
///
/// 1. **PROBE** — write-free: its kind (an ISOLATED position, or one CROSSED in force, whose
///    ACCOUNT is the candidate) and its quarantine. A quarantined candidate is passed over at no
///    cost: no budget, no checkpoint, no deferral.
/// 2. **CHECK** — write-free, BEFORE any checkpoint: the ISOLATED maintenance verdict
///    ([`check_isolated_liquidation`]), or the account-level health check
///    (`cross_liquidation::check_cross_account` — `E < Σ_C MM`, the total health check
///    `margin::view::cross_health`: the account, its cross-leg blob and the legs' markets, no
///    position walk, cross P4). Healthy, stale or unvaluable (J4) candidates end here, leaving no
///    trace — no checkpoint, no event, no deferral — so almost every candidate costs its reads alone.
/// 3. **APPLY** — under the candidate's OWN checkpoint, only for one that will write:
///    [`apply_isolated_liquidation`], or the cross episode
///    (`cross_liquidation::liquidate_cross_account`), which starts at this market and spends the
///    same step budget. The registry is a SET, so an account is processed at most once per sweep,
///    however many of its markets an episode touches.
///
/// # A faulted candidate is SKIPPED, never the tick (owner decisions 2026-11-25)
///
/// Every refusal is decided in the CHECK and is write-free, so an `Err` is an engine fault (a bug
/// or an arithmetic overflow, never a market condition). `Fatal` (a node-local storage fault) is
/// never caught: the candidate's checkpoint is closed and it propagates. A `Reject`:
///
/// * in the APPLY stage: the candidate's checkpoint is REVERTED — every write and log of the
///   attempt is gone, no `Liquidation`, `CrossLiquidationStarted`, `Adl`, `OrderCancelled` or
///   `Trade` row of it survives — the sweep's shared locals are restored
///   ([`settle_skip_locals`]: the ADL budget and the deferral as before the attempt, the step
///   budget charged `max(1, steps the attempt spent)` so the per-tick step bound holds), the
///   candidate is QUARANTINED (its ISOLATED position's `liq_quarantined`, or its ACCOUNT's
///   `LIQ_FLAG_QUARANTINED`: no sweep, `liquidate()` or ADL ranking touches it, and it trades
///   reduce-only, until what it protects closes or the admin's `rearmLiquidation` clears the flag
///   after a fixing release, v46 E), and `SweepItemSkipped(quarantined = true)`
///   is emitted AFTER the revert. After [`MAX_APPLY_FAULTS_PER_SWEEP`] such skips the sweep stops
///   trying candidates in this call (amendment A2): a SHARED or third-party fault — a maker every
///   candidate's book leg reaches, an ADL winner, the fee recipient — would otherwise quarantine
///   every candidate that reaches it, so the worst case is per CANDIDATE, bounded at 4 per sweep
///   call, not one per bug. Per CALL of this function: an oracle tick is one, a price batch one per
///   market, and so is each `drainDeferredWork`
///   while the market's deferred bit stays set for other work, so drains in the same block add up
///   to 4 each (`MAX_APPLY_FAULTS_PER_SWEEP`). The untried candidates are untouched and the stop
///   reports no deferral of its own. T2's maker-side validate-then-apply hoists ship in the same
///   release, before any deploy: a maker a book leg reaches decides every fallible step before its
///   working copy adopts the fill, and a maker-side arithmetic fault cancels THAT maker
///   (`MakerInsolvent`) instead of failing the leg (`trading::settlement::settle_maker_fill_core`;
///   the S4 short of exactly `i64::MIN` used to panic there). What is left of the shared class is
///   the K-class vehicle (the fee recipient unset, `admin == ZERO`) and genuine bugs.
/// * BEFORE the checkpoint (the probe or the check: the candidate's own record, or a shared one its
///   check reads — a `FundingState`, a leg's `Market` — does not decode): the candidate is skipped
///   with no flag, no budget charge and no deferral — nothing was written or spent — and is
///   re-reported on every pass (amendment A3). Quarantining on it would mass-quarantine innocent
///   candidates over one corrupt SHARED blob. At most [`MAX_PRECHECK_SKIP_EVENTS_PER_SWEEP`] such
///   skips per call emit `SweepItemSkipped(quarantined = false)`; the rest are counted node-locally
///   only. They never count toward the apply cap.
///
/// Both skip kinds go through `sweep_skip::record_sweep_skip` (node-local counters, and a STRICT
/// panic in the engine's own tests unless the test opted in). Structural faults — the registry
/// itself not decoding — still fail the whole tick (amendment A11), or in a price batch this
/// market's step of it.
fn run_liquidation_sweep<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    market: &crate::types::Market,
    mark_price: u64,
    // What the trigger leg's PLACING fires left of `MAX_SWEEP_ACTIONS_PER_UPDATE`, never less than
    // `50 − MAX_TRIGGER_ACTIONS_PER_UPDATE` = 20 — see `run_deferred_sweeps`. The owner's rule
    // (v44 V3): triggers go first, but at most 30 placing fires per call, then liquidations; a stop
    // past the 30th whose owner is below maintenance is liquidated here, and the cancel-all spends
    // that stop (reason 3).
    budget: &mut u32,
    // The markets whose mark THIS transaction computed (one on a push, every priced one in a
    // batch) — exempt from the cross episode's stale-mark guard and, for this market, from the
    // isolated one (v46 C, Q48). Empty on a drain.
    fresh_markets: &[u64],
) -> Result<SweepOutcome, PerpError> {
    use crate::sweep_skip::{
        record_sweep_skip, skip_log, Skip, SkipLocals, MAX_APPLY_FAULTS_PER_SWEEP,
        MAX_PRECHECK_SKIP_EVENTS_PER_SWEEP,
    };
    // Snapshot the registry (owned Vec, deterministic insertion order). Liquidations
    // mutate the live registry via save_position, but iterating the snapshot is stable;
    // a candidate already closed by an earlier cascade in this sweep resolves to
    // NoPosition (skipped), and cascade-created candidates are picked up next update.
    let candidates = storage::load_position_registry(context, market_id)?;
    let len = candidates.len();
    // v46 C (spec Q48): outside a push (a drain), an ISOLATED candidate is not liquidated at a
    // mark older than `STALE_MULT` intervals — the cross legs' rule (Q10), decided ONCE here. A
    // push's sweep is EXEMPT (C14): it judges at the mark this transaction just computed, even one
    // from an old stamp accepted late.
    let isolated_stale = !fresh_markets.contains(&market_id)
        && cross_liquidation::liq_mark_is_stale(market, context.timestamp());
    // One ADL-fill budget shared across every liquidation in this sweep (bounds per-tx
    // ADL work regardless of how many positions liquidate).
    let mut adl_budget = ADL_BUDGET_PER_UPDATE;
    // Set by any liquidation that stopped on a PER-CALL budget rather than on the market's state.
    // Today that is the distinct-maker cap inside the book leg — whose rest that pass leaves open
    // rather than ADL'd, for the drain to walk the book again (Q6); the shared ADL budget is read
    // directly below, since it lives here.
    let mut deferred = false;
    // v46 F (spec Q73, C5, C7): a stale mark left something unexamined — an isolated candidate
    // with a position passed over above, or a stale leg a cross episode of this sweep skipped.
    // `SweepBacklog` bit 5; never a deferral.
    let mut stale_passed = false;
    // T4: APPLY-stage skips so far (A2's cap), and pre-checkpoint skip EVENTS so far (A3's cap).
    let mut apply_faults = 0u32;
    let mut precheck_events = 0u32;
    for (i, user) in candidates.into_iter().enumerate() {
        let before = SweepLocals { budget: *budget, adl_budget, deferred, stale_passed };
        // The candidate's checkpoint: opened INSIDE `sweep_candidate`, closed HERE on every path —
        // committed on `Ok`, reverted on any `Err` (a `Fatal` included). `kind` is known once the
        // probe has classified the candidate.
        let mut cp: Option<H::Checkpoint> = None;
        let mut kind: Option<CandidateKind> = None;
        let r = sweep_candidate(
            context,
            user,
            market_id,
            market,
            mark_price,
            fresh_markets,
            isolated_stale,
            budget,
            &mut adl_budget,
            &mut deferred,
            &mut stale_passed,
            &mut cp,
            &mut kind,
        );
        crate::fault::note_item(None);
        let applying = cp.is_some();
        let reason = match r {
            Ok(Step::Next) => {
                if cp.take().is_some() {
                    context.checkpoint_commit();
                }
                continue;
            }
            Ok(Step::Stop) => {
                // Stopped on the cap with at least one live candidate unexamined. Conservative:
                // that candidate may well be healthy, so this can report deferral where none
                // exists — the drain then finds nothing and clears the bit. Reporting a FALSE
                // NEGATIVE here would be the harmful direction, and the return cannot produce one.
                // (A quarantined candidate is passed over before this, so it never causes it, and
                // so is an isolated one at a stale mark, v46 Q48.)
                debug_assert!(cp.is_none(), "the cap stops before any checkpoint");
                // v46 F (Q73): candidate `i` was not examined, nor any after it.
                return Ok(SweepOutcome {
                    deferred: true,
                    unchecked: saturate_u32(len - i),
                    stale_passed,
                });
            }
            Err(e) => {
                // FIRST, on every error — a `Fatal` included, so the journal depth stays balanced.
                if let Some(c) = cp.take() {
                    context.checkpoint_revert(c);
                }
                match e {
                    PerpError::Reject(m) => m,
                    // Fatal (a node-local storage fault) and the shell-only variants: never caught.
                    other => return Err(other),
                }
            }
        };
        // ── THE SKIP (owner decision 3) — after the revert ──
        // A candidate whose position record does not decode cannot be classified: reported as an
        // isolated one.
        let kind = kind.unwrap_or(CandidateKind::Isolated).skip_kind();
        if !applying {
            // PRE-CHECKPOINT (A3): the probe or the check failed write-free. Nothing was written or
            // spent, so nothing is restored, charged or flagged; it is re-reported every pass.
            debug_assert_eq!(
                SweepLocals { budget: *budget, adl_budget, deferred, stale_passed },
                before,
                "a write-free probe/check spent nothing"
            );
            if precheck_events < MAX_PRECHECK_SKIP_EVENTS_PER_SWEEP {
                precheck_events += 1;
                context.log(skip_log(kind, user, market_id, [0; 32], false, &reason));
            }
            record_sweep_skip(&Skip {
                kind,
                user,
                market_id,
                item_id: [0; 32],
                spent: 0,
                quarantined: false,
                reason: &reason,
                locals: SkipLocals {
                    adl_before: before.adl_budget,
                    adl_at_fault: adl_budget,
                    deferred_before: before.deferred,
                    deferred_at_fault: deferred,
                },
            });
            continue;
        }
        // APPLY: restore and charge the locals, quarantine, then the event.
        let locals = SkipLocals {
            adl_before: before.adl_budget,
            adl_at_fault: adl_budget,
            deferred_before: before.deferred,
            deferred_at_fault: deferred,
        };
        let spent = settle_skip_locals(
            before,
            budget,
            &mut adl_budget,
            &mut deferred,
            &mut stale_passed,
        );
        let quarantined = quarantine_candidate(context, user, market_id, kind)?;
        context.log(skip_log(kind, user, market_id, [0; 32], quarantined, &reason));
        record_sweep_skip(&Skip {
            kind,
            user,
            market_id,
            item_id: [0; 32],
            spent,
            quarantined,
            reason: &reason,
            locals,
        });
        apply_faults += 1;
        if apply_faults >= MAX_APPLY_FAULTS_PER_SWEEP {
            // A2: stop trying candidates in this call. No deferral of its own: the untried
            // candidates are retried by the next sweep — the next tick, or a drain the bit allows
            // for other work — and a drain for this stop alone would only meet the same fault.
            // v46 F (Q73, C6): candidate `i` WAS examined (it is the one that faulted); the ones
            // after it were not.
            return Ok(SweepOutcome {
                deferred: adl_budget == 0 || deferred,
                unchecked: saturate_u32(len - i - 1),
                stale_passed,
            });
        }
    }
    // Walked every candidate without hitting the cap (or stopped on A2's fault cap).
    //
    // ⚠️ That is NOT "there is nothing liquidatable". This function reports CAP PRESSURE — work a
    // LATER ATTEMPT IN THE SAME BLOCK could finish because a budget, not the market, stopped it:
    //
    //   * the shared sweep budget       -> the early `return Ok(true)` above
    //   * the shared ADL fill budget    -> `adl_budget == 0` here
    //   * the per-match distinct-maker cap -> `deferred`, set by the book leg
    //
    // All three reset on the next call, so `drainDeferredWork` genuinely makes progress on each.
    // For the maker cap that progress is the book itself: the capped rest was not ADL'd, each
    // capped pass takes at least 128 resting orders off the in-band book, and a pass is deferred
    // only when it also closed something (`apply_isolated_liquidation`), so the cap stops a
    // bounded number of passes and the rest then reaches ADL.
    // What this does NOT report, deliberately, is a residual with no eligible counterparty: that
    // outcome is identical until the mark, the book or the position set changes, so flagging it
    // would spin a keeper's `while (drain())` forever for nothing. Nor a skip: a skipped
    // candidate's own deferral and ADL fills were restored with it.
    //
    // `adl_budget == 0` can be a false POSITIVE (the last fill may have been the last one needed);
    // the drain then finds nothing and clears the bit. A false NEGATIVE would be the harmful
    // direction and neither term can produce one.
    Ok(SweepOutcome { deferred: adl_budget == 0 || deferred, unchecked: 0, stale_passed })
}

/// What [`run_liquidation_sweep`] reports (v46 F, spec §5.9 step 2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SweepOutcome {
    /// Cap pressure: work a later attempt in the same block could finish (see the sweep's end).
    deferred: bool,
    /// Registry entries the sweep never reached: `len − i` at the step-budget stop (candidate `i`
    /// unexamined), `len − i − 1` at the fault-cap break (candidate `i` the faulted one), else 0
    /// (spec Q73, C6). An UPPER bound on the liquidation backlog.
    unchecked: u32,
    /// A stale mark left something unexamined (`SweepBacklog` bit 5, spec C5 / C7).
    stale_passed: bool,
}

/// `n` as a `u32`, saturated (a registry is far below `u32::MAX` entries; the event field is one).
fn saturate_u32(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

/// The liquidation sweep's shared locals — the step budget, the ADL-fill budget, the deferral and
/// the stale-mark note (v46 F) — as they were before one candidate ([`settle_skip_locals`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SweepLocals {
    pub(super) budget: u32,
    pub(super) adl_budget: u32,
    pub(super) deferred: bool,
    pub(super) stale_passed: bool,
}

/// What the PROBE found a candidate to be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CandidateKind {
    /// Its position in the sweep's market, ISOLATED in force.
    Isolated,
    /// Its ACCOUNT: the position is CROSSED in force.
    Cross,
}

impl CandidateKind {
    fn skip_kind(self) -> crate::sweep_skip::SkipKind {
        match self {
            CandidateKind::Isolated => crate::sweep_skip::SkipKind::IsolatedLiquidation,
            CandidateKind::Cross => crate::sweep_skip::SkipKind::CrossLiquidation,
        }
    }
}

/// How [`sweep_candidate`] left the sweep.
enum Step {
    /// Go on with the next candidate (its checkpoint, if one was opened, is committed).
    Next,
    /// The step budget is spent and a live candidate is left: return a deferral.
    Stop,
}

/// What the CHECK decided a candidate's APPLY will do.
enum Attempt {
    Isolated(crate::types::PerpPosition),
    Cross(cross_liquidation::CrossCheck),
}

/// One candidate of [`run_liquidation_sweep`]: the PROBE and the CHECK (write-free, no checkpoint),
/// then — only for a candidate that will write — the APPLY under the checkpoint it opens into
/// `cp`. It never closes that checkpoint itself: the caller commits or reverts it on every path,
/// `?` exits included (no `?` stands between its opening and the caller's match). `kind` is set as
/// soon as the probe has classified the candidate.
#[allow(clippy::too_many_arguments)]
fn sweep_candidate<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
    market: &crate::types::Market,
    mark_price: u64,
    fresh_markets: &[u64],
    // v46 C (Q48): this sweep runs outside a push and the mark is older than `STALE_MULT`
    // intervals — isolated candidates are passed over.
    isolated_stale: bool,
    budget: &mut u32,
    adl_budget: &mut u32,
    deferred: &mut bool,
    stale_passed: &mut bool,
    cp: &mut Option<H::Checkpoint>,
    kind: &mut Option<CandidateKind>,
) -> Result<Step, PerpError> {
    // The probe and the check below must write NOTHING, and push no undo record (a touched/settle
    // mark is one): they run outside any checkpoint, so a write here could not be rolled back with
    // the candidate. Pinned in the engine's tests on both counters.
    #[cfg(test)]
    let w0 = (context.perp_undo_len(), context.perp_write_count());

    // ── (1) PROBE: what the candidate is, and whether it is quarantined ──
    // A cross candidate's in-liquidation flag, read with its quarantine bit: the check below
    // reuses it (nothing is written in between) instead of looking the account up again.
    let mut probe_flagged = false;
    let (k, quarantined, has_position) = {
        let pos = storage::load_position_ref(context, user, market_id)?;
        if pos.amount != 0
            && crate::margin::margin_type::effective_margin_type(&pos)
                == crate::types::MarginType::Crossed
        {
            // The account is the candidate. Resident for the health check anyway.
            debug_assert!(!pos.liq_quarantined, "a CROSSED position is never quarantined itself");
            *kind = Some(CandidateKind::Cross);
            let account = storage::load_account_ref(context, user)?;
            probe_flagged = account.in_liquidation();
            (CandidateKind::Cross, account.liq_quarantined(), true)
        } else {
            *kind = Some(CandidateKind::Isolated);
            (CandidateKind::Isolated, pos.liq_quarantined, pos.amount != 0)
        }
    };
    if quarantined {
        return Ok(Step::Next);
    }
    // v46 C (spec Q48, C5): outside a push, an ISOLATED candidate at a mark older than
    // `STALE_MULT` intervals is passed over — next to the quarantine pass-over and BEFORE the
    // budget check: no flag, no budget, no deferral. The next push re-judges it at a fresh mark.
    // Only a candidate with a position is "left unexamined" (`SweepBacklog` bit 5); a registry
    // entry already flat is nothing.
    if isolated_stale && k == CandidateKind::Isolated {
        *stale_passed |= has_position;
        return Ok(Step::Next);
    }
    if *budget == 0 {
        return Ok(Step::Stop);
    }

    // ── (2) CHECK: before any checkpoint ──
    let attempt = match k {
        CandidateKind::Isolated => {
            match check_isolated_liquidation(context, user, market_id, market, mark_price)? {
                IsolatedCheck::Liquidatable(pos) => Some(Attempt::Isolated(pos)),
                IsolatedCheck::Quarantined => {
                    debug_assert!(false, "the probe passes a quarantined candidate over");
                    None
                }
                // Healthy, stale (closed by an earlier cascade) or unvaluable (J4): no trace.
                IsolatedCheck::NoPosition
                | IsolatedCheck::AboveMaintenance
                | IsolatedCheck::Faulted => None,
            }
        }
        CandidateKind::Cross => {
            let check =
                cross_liquidation::check_cross_account_flagged(context, user, probe_flagged)?;
            check.will_write().then_some(Attempt::Cross(check))
        }
    };
    #[cfg(test)]
    assert_eq!(
        (context.perp_undo_len(), context.perp_write_count()),
        w0,
        "the write-free liquidation probe/check of {user} in market {market_id} wrote perp state \
         or pushed an undo record outside the candidate's checkpoint"
    );
    let Some(attempt) = attempt else {
        return Ok(Step::Next);
    };

    // ── (3) APPLY: only a candidate that will write gets a checkpoint ──
    *cp = Some(context.checkpoint());
    crate::fault::note_item(Some(k.skip_kind()));
    // The fault sweeps' forced-skip reference (`crate::fault`): skip THIS candidate at its start,
    // charging the steps the faulted trial had spent. Always `None` in a node build.
    if let Some(spent) = crate::fault::take_forced_skip(k.skip_kind(), user, market_id, [0; 32]) {
        *budget = budget.saturating_sub(spent);
        return Err(perp_err(crate::fault::FAULT_REASON));
    }
    match attempt {
        Attempt::Isolated(pos) => {
            apply_isolated_liquidation(
                context,
                user,
                market_id,
                market,
                mark_price,
                Address::ZERO,
                pos,
                adl_budget,
                deferred,
            )?;
            *budget -= 1;
        }
        Attempt::Cross(check) => {
            let caller = cross_liquidation::EpisodeCaller {
                sweep_market: Some(market_id),
                fresh_markets,
                liquidator: Address::ZERO,
            };
            // The episode spends its own steps out of `budget`.
            let _out = cross_liquidation::liquidate_cross_account(
                context,
                user,
                market_id,
                caller,
                check,
                budget,
                adl_budget,
                deferred,
                stale_passed,
            )?;
            debug_assert_ne!(
                _out,
                cross_liquidation::CrossLiquidationOutcome::Healthy,
                "a candidate that will write is not Healthy"
            );
        }
    }
    Ok(Step::Next)
}

/// After an APPLY-stage skip: restores the ADL budget, the deferral and the stale-mark note (v46
/// F, spec N4: a reverted episode's stale-leg skip is not reported) to what they were before the
/// faulted attempt (owner decision), and charges the step budget `max(1, spent)` — the steps the
/// attempt had spent (a cross episode's; an isolated attempt charges its step only on success, so
/// 0), at least one, so the per-tick step bound is unchanged. Returns `spent`.
pub(super) fn settle_skip_locals(
    before: SweepLocals,
    budget: &mut u32,
    adl_budget: &mut u32,
    deferred: &mut bool,
    stale_passed: &mut bool,
) -> u32 {
    debug_assert!(before.budget >= 1 && *budget <= before.budget);
    let spent = before.budget.saturating_sub(*budget);
    *budget = before.budget.saturating_sub(spent.max(1));
    *adl_budget = before.adl_budget;
    *deferred = before.deferred;
    *stale_passed = before.stale_passed;
    spent
}

/// After an APPLY-stage skip's revert: QUARANTINES the candidate — its ISOLATED position
/// (`storage::quarantine_position`), or the ACCOUNT of a CROSSED one (`LIQ_FLAG_QUARANTINED`
/// through `mutate_account`, the flags' silent writer). Both writes are silent (no snapshot mark,
/// no event; the skip's own event is the record). `Ok(false)` when the record does not decode (a
/// `Reject`: it cannot carry the flag); a `Fatal` propagates.
fn quarantine_candidate<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
    kind: crate::sweep_skip::SkipKind,
) -> Result<bool, PerpError> {
    let r = match kind {
        crate::sweep_skip::SkipKind::CrossLiquidation => storage::mutate_account(context, user, |a| {
            a.liq_flags |= crate::types::LIQ_FLAG_QUARANTINED
        }),
        _ => storage::quarantine_position(context, user, market_id),
    };
    match r {
        Ok(()) => Ok(true),
        Err(PerpError::Reject(_)) => Ok(false),
        Err(e) => Err(e),
    }
}

/// What one [`run_deferred_sweeps`] left undone — the fields of `SweepBacklog` (v46 F,
/// `docs/perpdex-v46-spec.md` Q72–Q75), from the call's own locals: no read, no write.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SweepReport {
    /// The new `deferred_work` bit — `moreRemaining`, and the drain's return.
    pub(crate) deferred: bool,
    /// `market.deferred_work` as the call found it (Q74's `prior_bit`).
    pub(crate) prior: bool,
    /// `deferredLegs`: the `crate::interface::SWEEP_LEG_*` bits — which leg stopped on a budget
    /// (bits 0–4), and bit 5 when a stale mark left something unexamined (not a deferral).
    pub(crate) legs: u8,
    /// `uncheckedPositions`: registry entries the liquidation sweep never reached (an upper bound
    /// on the backlog, Q73).
    pub(crate) unchecked: u32,
    /// `liquidationSteps`: the steps the liquidation sweep spent of its `50 − placing fires`.
    pub(crate) liq_steps: u16,
    /// `placingFires` / `noopFires`: what the trigger walks spent of their two counters.
    pub(crate) placing: u16,
    pub(crate) noop: u16,
}

impl SweepReport {
    /// Q74: a row when the call leaves work, clears the bit it found, was stopped by the 4-fault
    /// cap (`unchecked > 0` with no deferral), or passed something over at a stale mark (bit 5)
    /// — never in normal operation.
    pub(crate) fn should_emit(&self) -> bool {
        self.deferred || self.prior || self.unchecked > 0 || self.legs != 0
    }

    /// Emits `SweepBacklog` under [`Self::should_emit`]: the push's or the drain's last log after
    /// its sweep — the HANDLER's last (in a price batch, the last of this market's liquidation
    /// step); the shell's end-of-call `AccountBalanceChanged` snapshots, if any, follow it.
    pub(crate) fn emit<H: PerpHost>(&self, context: &mut H, market_id: u64) {
        if !self.should_emit() {
            return;
        }
        context.log(Log {
            address: PERP_DEX_ADDRESS,
            data: IPerpDex::SweepBacklog {
                marketId: market_id,
                moreRemaining: self.deferred,
                deferredLegs: self.legs,
                uncheckedPositions: self.unchecked,
                liquidationSteps: self.liq_steps,
                placingFires: self.placing,
                noopFires: self.noop,
            }
            .to_log_data(),
        });
    }
}

/// `n` as a `u16`, saturated (every counter it carries is bounded by a per-call budget ≤ 64).
fn saturate_u16(n: u32) -> u16 {
    u16::try_from(n).unwrap_or(u16::MAX)
}

/// The two capped sweeps, in order, plus the `Market::deferred_work` bookkeeping they share.
///
/// The single pushes and [`run_drain_deferred_work`] go through here; a price batch
/// ([`run_update_index_prices`]) runs the same two halves, [`run_stop_sweeps`] for all its markets
/// and then [`run_liquidations`] for all of them. So the ORDER and the bit's meaning are defined
/// once. Returns what was left behind ([`SweepReport`], whose `deferred` is the new bit), or `None`
/// when no sweep ran (a halted market): no `SweepBacklog` then.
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
/// drain transaction has touched nothing either. It holds in a price batch too: a market's band GC
/// runs after the stops of the markets before it, which touch their own books only, and before any
/// liquidation, the one sweep that reaches into another market's.
///
/// # The bit is written ONLY on transition
///
/// A no-op drain (bit already `0`, both sweeps clean) must cost one `Market` read and NOTHING else;
/// writing `0` over `0` would turn the cheap keeper poll into a per-call storage write. On the
/// oracle path the saving is nominal — `save_mark_price` re-emits the `Market` blob every update
/// anyway — but the rule belongs here rather than at one call site.
///
/// # A HALTED market runs nothing
///
/// On a market whose EFFECTIVE trading status (`status`, as the caller read it) is halted — its
/// own `setMarketStatus` or the global `setGlobalStatus` — this returns `false` at once, writing
/// nothing: no trailing peak, no band expiry, no conditional fire or activation, no liquidation
/// (emergency stop, spec §5). Neither caller gets here with one (the oracle path takes
/// `apply_halted_index_price_update` instead, the drain returns first); the guard keeps the rule
/// in the one function every sweep goes through. Nothing is lost by it: none of these legs is
/// latched, so the first tick or drain after the market resumes re-derives everything from its own
/// mark, and the `deferred_work` bit is left as it is for that call to read.
pub(super) fn run_deferred_sweeps<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    market: &Market,
    // The window `mark_price` was computed at (`IndexPriceState::mark_ts`) — the trailing
    // structure's tick sequence.
    seq: u64,
    mark_price: u64,
    // The markets whose mark THIS transaction computed: this one on the oracle path, none on a
    // drain, which re-reads the stored mark.
    fresh_markets: &[u64],
    // `market`'s EFFECTIVE trading status (`storage::effective_trading_status`), as the caller
    // read it.
    status: crate::types::TradingStatus,
) -> Result<Option<SweepReport>, PerpError> {
    if status.is_halted() {
        return Ok(None);
    }
    let stops = run_stop_sweeps(context, market_id, market, seq, mark_price)?;
    run_liquidations(context, market_id, market, mark_price, stops, fresh_markets).map(Some)
}

/// What [`run_stop_sweeps`] hands to [`run_liquidations`].
#[derive(Clone, Copy, Debug)]
pub(super) struct StopsDone {
    /// The `SWEEP_LEG_*` bits of its legs that stopped on a budget.
    legs: u8,
    /// Fires that placed an order, which the liquidations' step budget is short of.
    placing: u32,
    /// Fires that placed nothing.
    noop: u32,
}

/// `leg` when `on`, else no bit.
fn leg_bit(on: bool, leg: u8) -> u8 {
    if on {
        leg
    } else {
        0
    }
}

/// The first half of [`run_deferred_sweeps`]: everything but the liquidations — the trailing peaks,
/// the band expiry, the fixed triggers, the trailing fires and the activations, in this order. Not
/// for a halted market.
pub(super) fn run_stop_sweeps<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    market: &Market,
    seq: u64,
    mark_price: u64,
) -> Result<StopsDone, PerpError> {
    // ── Trailing stops, step 1: fold the mark into the peaks — FIRST and NOT budgeted ─────────
    //
    // A peak the budget skipped would make a stop fire later than it should, and a skipped tick
    // can never be replayed, so this is the one leg that always runs in full. It is idempotent at
    // a fixed `(seq, mark)`, which is what lets the drain call this whole function again.
    crate::trading::algo::trailing::on_mark(context, market_id, seq, mark_price)?;

    let gc_deferred = run_out_of_band_expiry_sweep(context, market_id, market)?;

    // ── Triggers first, at most 30 placing fires, then liquidations on the rest of 50 (v44 V3) ──
    //
    // Triggers go first: a stop-loss that executes REMOVES the position the liquidation sweep
    // would otherwise have had to handle, so spending here reduces what is left to do below. But
    // they no longer share one pot with the liquidations. Owner, 2026-12-13: "once 30 stops have
    // triggered, start on the liquidations, so at most 30 stops per round". Fires that PLACE a
    // child spend `MAX_TRIGGER_ACTIONS_PER_UPDATE` (30); fires that place nothing (position gone or
    // fully committed: reason 6 / 11) spend their own `MAX_NOOP_FIRES_PER_UPDATE` (64), so a crowd
    // of zero-capital dummies cannot take real stops' slots (Q19). Either counter at 0 stops both
    // walks with a deferral. The liquidation sweep gets `50 − placing fires`, never less than 20,
    // so no crowd of stops can starve it either. The accepted consequence (owner): a stop past the
    // 30th placing fire whose owner is below maintenance is liquidated in this call, and the
    // liquidation's cancel-all spends that stop (`AlgoOrderCancelled` reason 3).
    let mut triggers = crate::trading::algo::TriggerBudgets::per_update();
    // A HALTED market never gets here (the guard above), and that is what keeps every conditional
    // it holds alive through the halt: a fired conditional IS a new order, `place_order_core` would
    // refuse it write-clean ("market halted"), and `fire` treats a refusal as an OUTCOME — the
    // order would be SPENT (`TriggerRejected`) although nothing traded.
    let trigger_deferred =
        crate::trading::algo::run_trigger_sweep(
            context,
            market_id,
            market,
            mark_price,
            &mut triggers,
        )?;
    // Trailing fires share both counters, after the fixed triggers (no price-priority merge
    // between the two: it would only matter on overflow, which the drain finishes at the same
    // mark). A SEPARATE call, because the fixed sweep returns early when a counter runs out.
    let trailing_deferred =
        crate::trading::algo::trailing::run_fire_sweep(
            context,
            market_id,
            market,
            mark_price,
            &mut triggers,
        )?;
    // Activations on their OWN cap: a crowd of crossing activation prices must not spend the
    // budget stop-losses and liquidations need. AFTER the fire walk, and the order is
    // load-bearing: a fire in this tick can END a position — as the taker, or as the maker
    // another owner's fired order hits — that a pending trailing stop is bound to. That fire's
    // match cancels the stop (`algo::cancel_dead_conditionals`), and one it had no budget for is
    // spent as `PositionClosed` when its activation is due; with the activations first, both would
    // have activated on a position about to end, one of the activation cap each. (L4 — a new
    // activation cannot fire on its own tick — covers only the other direction: nothing activated
    // here could have fired in the walk above.) Pinned by `kill_t19_*` in the trailing spec suite.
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
    // v46 F (spec Q73): which leg stopped on a budget.
    use crate::interface::{
        SWEEP_LEG_BAND_EXPIRY, SWEEP_LEG_TRAILING_ACTIVATIONS, SWEEP_LEG_TRAILING_FIRES,
        SWEEP_LEG_TRIGGERS,
    };
    Ok(StopsDone {
        legs: leg_bit(gc_deferred, SWEEP_LEG_BAND_EXPIRY)
            | leg_bit(trigger_deferred, SWEEP_LEG_TRIGGERS)
            | leg_bit(trailing_deferred, SWEEP_LEG_TRAILING_FIRES)
            | leg_bit(activation_deferred, SWEEP_LEG_TRAILING_ACTIVATIONS),
        placing: MAX_TRIGGER_ACTIONS_PER_UPDATE - triggers.placing,
        noop: MAX_NOOP_FIRES_PER_UPDATE - triggers.noop,
    })
}

/// The second half of [`run_deferred_sweeps`]: the liquidation sweep on what `stops`, the first
/// half's result, left of the step budget, then the `deferred_work` bit for both halves. `market`
/// is read after the first half, or is the copy the first half ran on: it writes no `Market`.
pub(super) fn run_liquidations<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    market: &Market,
    mark_price: u64,
    stops: StopsDone,
    fresh_markets: &[u64],
) -> Result<SweepReport, PerpError> {
    // PLACING fires only: a no-op fire is no liquidation-sized work and takes nothing from the 50.
    // At least `50 − 30` = 20 (the const assertion next to the caps).
    let liq_budget = MAX_SWEEP_ACTIONS_PER_UPDATE - stops.placing;
    let mut budget = liq_budget;
    let sweep =
        run_liquidation_sweep(context, market_id, market, mark_price, &mut budget, fresh_markets)?;
    let deferred = stops.legs != 0 || sweep.deferred;

    let prior = market.deferred_work != 0;
    if prior != deferred {
        storage::save_deferred_work(context, market_id, deferred)?;
    }
    // v46 F (spec Q73): which leg stopped on a budget, and bit 5.
    use crate::interface::{SWEEP_LEG_LIQUIDATIONS, SWEEP_LEG_STALE_MARK};
    let legs = stops.legs
        | leg_bit(sweep.deferred, SWEEP_LEG_LIQUIDATIONS)
        | leg_bit(sweep.stale_passed, SWEEP_LEG_STALE_MARK);
    Ok(SweepReport {
        deferred,
        prior,
        legs,
        unchecked: sweep.unchecked,
        liq_steps: saturate_u16(liq_budget.saturating_sub(budget)),
        placing: saturate_u16(stops.placing),
        noop: saturate_u16(stops.noop),
    })
}
