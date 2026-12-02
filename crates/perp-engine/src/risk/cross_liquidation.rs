//! Cross liquidation (cross margin P3): account-level detection and the liquidation EPISODE.
//!
//! A position CROSSED in force has no silo. Its solvency is the ACCOUNT's — liquidatable exactly
//! when the cross margin balance `E = cWB + Σ_C uPnL_k` is below the cross maintenance margin
//! `Σ_C MM_k` (`margin::view::CrossHealth::below_cross_maintenance`) — so it is never judged,
//! closed or charged per position the way `risk::liquidate_position` treats an ISOLATED one. Both
//! callers route a cross position here instead: the protocol sweep (`run_liquidation_sweep`, on
//! every tick of a market the account holds a position in) and the permissionless `liquidate()`.
//!
//! # Detection is complete
//!
//! `E − Σ MM` only moves when (a) the mark or the funding index of a market the account holds a
//! cross position in moves — which happens only in that market's tick, whose sweep scans its
//! registry, and the account is in it — or (b) the account itself (or a counterparty, through ADL
//! or a fill) writes, which the next tick of any of its markets then sees. So scanning
//! `registry(m)` on `m`'s tick and judging each cross candidate on its whole account catches every
//! account at the latest on the next tick of any market it holds (cross report §3.4); a keeper's
//! `liquidate()` closes even that window.
//!
//! # The episode ([`liquidate_cross_account`])
//!
//! 1. VALIDATE on the TOTAL health check, writing nothing: `E ≥ Σ MM` is healthy (a flag left over
//!    from an earlier episode is then cleared, and that is all).
//! 2. FLAG the account (`UserAccount::liq_flags`, Binance `-2023`: only reduce-only /
//!    closePosition orders until it ends) and emit `CrossLiquidationStarted`.
//! 3. CANCEL every open order in every market of the account — book orders and untriggered
//!    conditional / trailing / closePosition orders, ISOLATED markets included (owner decisions Q2,
//!    R3). One step per market that has anything to cancel.
//! 4. CLOSE market by market: the trigger market first (its mark is the fresh one, the band centred
//!    on it), then the other cross markets by `MM_k` descending, ties by market id ascending
//!    (deviation D2 — Binance publishes no order). Per market: settle its funding into the cross
//!    wallet; a LIMIT IOC for the whole `|amount_k|` at the MM-share bankruptcy price clamped into
//!    the band (Q4, Q5); the clearance fee on the notional closed, capped at `max(0, E_after)`
//!    (Q3); STOP once `E ≥ Σ MM` (Q6 — a partial liquidation); STOP too, at this market, when the
//!    IOC ended on the distinct-maker cap (`trading::MAX_LIQUIDATION_MAKER_ACCOUNTS`): the book
//!    still holds in-band liquidity, so the rest is NOT ADL'd and the episode does not move on —
//!    the market's `deferred_work` is set and the next pass resumes here, against the book (the cap
//!    bounds a pass's gas, it must not decide which position is liquidated); otherwise hand the
//!    unfilled rest to ADL at the mark while `E ≥ 0`, at the bankruptcy price clamped into the band
//!    otherwise (R5 — what the band's edge does not transfer stays in the wallet, for the
//!    account's silos and in the end the insurance fund, Q8), either held at `maxPrice` (owner
//!    decision 2026-11-19: a mark above a just-lowered `maxPrice` fills at `maxPrice`, a long's
//!    gap there staying in the wallet the same way), fee, stop check again. A market
//!    whose mark is `0` (J4) or older than `STALE_MULT` price intervals (Q10), or which is HALTED
//!    (the emergency stop: its own status or the global one — [`leg_is_halted`]), is skipped — and
//!    while any leg is skipped so, no deficit sets an ADL price: the rest goes at the mark. One
//!    step per market. Step 3's cancels reach a halted market too: a cancel is never refused.
//! 5. END: the flag is cleared (`CrossLiquidationEnded`) as soon as the account is healthy again or
//!    holds no cross position; otherwise it stays set until a later tick finishes the job. A last
//!    cross position closed by any OTHER route while the flag is set — the user's own reduce-only
//!    orders, a fired stop, an ADL fill against the account — ends it at the end of that call
//!    ([`end_flag_without_cross_position`]): the flag never outlives the last cross position.
//!
//! # Bounded, and resumable
//!
//! Every step spends the caller's step budget (the sweep's `MAX_SWEEP_ACTIONS_PER_UPDATE`, shared
//! with the trigger legs; a fresh `MANUAL_CROSS_STEP_BUDGET` for `liquidate()`) and every ADL fill
//! the shared ADL budget, so per-tick work keeps the bound it had. Out of budget, the episode
//! records a CONTINUATION through the existing deferred-work mechanism — `Market::deferred_work`
//! on the next market in its order that still holds a cross position — and the next tick or
//! `drainDeferredWork` of that market resumes it: the account is in that market's registry and
//! still flagged. Every phase is idempotent (a market with nothing left to cancel costs nothing, a
//! closed market is skipped), so resuming is simply running the episode again. A close stopped by
//! the distinct-maker cap records its own market the same way and ends the call there (step 4):
//! the drain or tick of that market, or a `liquidate()` through it, resumes with it first. Any tick
//! of ANY market the account still holds a cross position in resumes it just the same (the account
//! is in that registry too — a tick of another market starts there, in D2's order), and a flagged
//! account found healthy there — a mark moved back, a deposit, its own reduce-only closes — is
//! un-flagged with that single write (`Recovered`). Work a same-block retry could not finish (a
//! stale mark, no ADL counterparty) records nothing: it waits for the market's own next tick, or a
//! keeper's `liquidate()` once that mark is fresh again.
//!
//! # TOTAL
//!
//! An `Err` inside the sweep is a whole-episode skip plus an ACCOUNT quarantine (T4,
//! `LIQ_FLAG_QUARANTINED`): the candidate's own checkpoint rolls the attempt back, the account is
//! passed over by every sweep, `liquidate()` and ADL ranking — and trades reduce-only — until its
//! last cross position closes ([`end_flag_without_cross_position`]). Only `Fatal` propagates. The
//! episode must still not turn a market condition into an `Err`, which is what the rest of this
//! section is about. Everything here uses the total health check
//! (`margin::view::cross_health`, the TOTAL policy of `margin::view::cross_fold` on the account's
//! stored cross legs — cross P4), skips what it cannot evaluate (a leg naming a market that does
//! not exist, a leg whose arithmetic faulted, a mark of 0), clamps instead of failing (the
//! bankruptcy price, the band, the fee), and carries the episode events' `crossMarginBalance`
//! (`int128`, like the `i128` wallet it is derived from) and `totalCrossMaintMargin` (`uint128`,
//! T2 — a sum of at most 16 legs' maintenance margins; it used to saturate at the `uint64` bound)
//! exactly. The only `Err` left is the storage layer's.

use alloy_primitives::IntoLogData;
use primitives::{Address, Log};

use crate::{
    host::PerpHost,
    interface::IPerpDex,
    margin::view::{cross_health, CrossHealth, CrossHealthLeg},
    risk::run_adl,
    storage,
    trading::execute_liquidation_market_order,
    types::{AccountUpdateReason, CancelReason, MarginType, Market, PerpPosition, Side},
    PerpError, PERP_DEX_ADDRESS,
};

/// Owner decision Q10: an episode does not close market `k` while `k`'s mark is older than
/// `STALE_MULT × k.price_update_interval` — it would be closing at a price the market may have long
/// left. `k` is then left to its own next tick (whose sweep sees the account in its registry) or to
/// a keeper. The market whose oracle tick is running the sweep is exempt: its mark was written by
/// this very transaction.
pub(crate) const STALE_MULT: u64 = 3;

/// The step budget a manual `liquidate()` of a CROSSED position runs its episode with (cross
/// report §3.4), on top of a fresh ADL budget. A cancel and a close are a step each, so it finishes
/// an account with orders in up to 8 markets, or one at the 16-market cap whose orders are already
/// gone; what it leaves is recorded as a continuation, exactly like the sweep's.
pub(crate) const MANUAL_CROSS_STEP_BUDGET: u32 = 16;

/// The write-free account-level CHECK of an episode ([`check_cross_account`]): the total health
/// check and the liquidation flag, read before any checkpoint.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct CrossCheck {
    pub(crate) health: CrossHealth,
    /// The account is in liquidation (`LIQ_FLAG_IN_LIQUIDATION`): an earlier episode is unfinished.
    pub(crate) flagged: bool,
}

impl CrossCheck {
    /// The episode will WRITE: the account is below cross maintenance (it is flagged, cancelled
    /// and closed), or it is flagged and healthy again (the flag is cleared — `Recovered`).
    /// Otherwise it is `Healthy` and the episode writes nothing, so the sweep opens no checkpoint
    /// for it and `liquidate()` refuses.
    pub(crate) fn will_write(&self) -> bool {
        self.health.below_cross_maintenance() || self.flagged
    }
}

/// The CHECK of `user`'s account: the TOTAL health check (cross P4 — the account, its cross-leg
/// blob and its legs' markets, no index, no position: the whole cost of a healthy candidate, which
/// is what almost every sweep candidate is) and the liquidation flag. Writes nothing.
pub(crate) fn check_cross_account<H: PerpHost>(
    context: &mut H,
    user: Address,
) -> Result<CrossCheck, PerpError> {
    let health = cross_health(context, user, None)?;
    let flagged = storage::load_account_ref(context, user)?.in_liquidation();
    Ok(CrossCheck { health, flagged })
}

/// [`check_cross_account`] for a caller that has just read `user`'s account with nothing written
/// since (the sweep's probe): `flagged` is that read's `in_liquidation()`, so the account is not
/// looked up a second time per healthy candidate. Writes nothing.
pub(crate) fn check_cross_account_flagged<H: PerpHost>(
    context: &mut H,
    user: Address,
    flagged: bool,
) -> Result<CrossCheck, PerpError> {
    Ok(CrossCheck { health: cross_health(context, user, None)?, flagged })
}

/// What [`liquidate_cross_account`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CrossLiquidationOutcome {
    /// At or above cross maintenance and not flagged: NOTHING written. The sweep never opens a
    /// checkpoint for it ([`CrossCheck::will_write`]); `liquidate()` refuses.
    Healthy,
    /// Flagged by an earlier episode, healthy again: the flag was cleared (`CrossLiquidationEnded`)
    /// and nothing else was written.
    Recovered,
    /// The episode ran — flagged, cancelled, closed what its budget and the market state allowed.
    /// `ended`: the flag was cleared in this call (healthy again, or no cross position left).
    Liquidated { ended: bool },
}

/// Who is running an episode, which decides two things.
#[derive(Debug, Clone, Copy)]
pub(crate) struct EpisodeCaller {
    /// The market whose SWEEP runs the episode (its oracle tick or its drain) — a continuation on
    /// it is reported through the sweep's own deferral result instead of a second write of its
    /// `deferred_work`. `None` for `liquidate()`.
    pub(crate) sweep_market: Option<u64>,
    /// The market whose mark this very transaction just published (an oracle tick), exempt from
    /// the stale-mark guard. `None` on a drain and on `liquidate()`, where every mark is the stored
    /// one and is judged by its age.
    pub(crate) fresh_market: Option<u64>,
    /// Recorded verbatim in each `Liquidation` row (the caller for `liquidate()`, `Address::ZERO`
    /// for the sweep).
    pub(crate) liquidator: Address,
}

/// One cross liquidation EPISODE for `user`, starting at `start_market` — see the module docs.
///
/// `check` is the caller's [`check_cross_account`] of this account, read on the state the episode
/// starts from (nothing written since). The caller never passes a QUARANTINED account (T4: the
/// sweep's probe passes it over, `liquidate()` refuses it); nothing here re-reads that.
///
/// `budget` / `adl_budget` are the caller's step and ADL-fill budgets, spent here. `deferred` is
/// OR-ed with `true` when work this call could not finish belongs to `caller.sweep_market` (the
/// sweep reports it as its own deferral); work belonging to any other market sets that market's
/// `deferred_work` directly.
#[allow(clippy::too_many_arguments)]
pub(crate) fn liquidate_cross_account<H: PerpHost>(
    context: &mut H,
    user: Address,
    start_market: u64,
    caller: EpisodeCaller,
    check: CrossCheck,
    budget: &mut u32,
    adl_budget: &mut u32,
    deferred: &mut bool,
) -> Result<CrossLiquidationOutcome, PerpError> {
    // ── (a) VALIDATE — the account-level predicate on the TOTAL health check; NO write before a
    // refusal ──
    //
    // The caller's `check_cross_account` (the sweep runs it BEFORE the candidate's checkpoint, so
    // a healthy candidate opens none). No per-leg terms on this path.
    let CrossCheck { health, flagged } = check;
    if !health.below_cross_maintenance() {
        if !flagged {
            return Ok(CrossLiquidationOutcome::Healthy);
        }
        // An episode an earlier call left unfinished, and the account recovered in between (a
        // mark moved back, a deposit, the user's own reduce-only closes): one write ends it.
        end_episode(context, user, start_market, health.e, health.cross_mm)?;
        return Ok(CrossLiquidationOutcome::Recovered);
    }
    // Under maintenance: the per-leg terms the close order and the priced check read, off the
    // same state (nothing has been written since the check above).
    let mut legs = Vec::new();
    let _same = cross_health(context, user, Some(&mut legs))?;
    debug_assert_eq!(_same, health, "cross_health is a pure read");
    // The global trading status, read ONCE for the whole episode (nothing here writes it): with
    // each market's own status it decides which legs are HALTED (`leg_is_halted`). Below the
    // healthy return, so a healthy candidate — almost every sweep candidate — never pays for it.
    let global_status = storage::load_global_trading_state(context)?.global_status;

    // ── (b) FLAG — Binance's "liquidation mode", on the transition only ──
    if !flagged {
        // `mutate_account`: the flag's dedicated, SILENT writer (`save_account` carries the stored
        // flag over its caller's copy, and no balance moves here, so nothing is published).
        storage::mutate_account(context, user, |a| {
            a.liq_flags |= crate::types::LIQ_FLAG_IN_LIQUIDATION
        })?;
        context.log(Log {
            address: PERP_DEX_ADDRESS,
            data: IPerpDex::CrossLiquidationStarted {
                user,
                triggerMarketId: start_market,
                crossMarginBalance: health.e,
                totalCrossMaintMargin: total_cross_mm_word(health.cross_mm),
            }
            .to_log_data(),
        });
    }
    // Decided ONCE, from the detection legs: a close moves `MM_k` only of the market it closes.
    let order = close_order(&legs, start_market);

    // ── (c) CANCEL ALL — every market of the account, isolated ones included (Q2, R3) ──
    //
    // Cancelling moves neither `E` nor `Σ MM` (no order escrows anything), so it cannot change the
    // stop condition; it runs first so the closes below never meet the account's own orders. The
    // per-user market index is sorted, so the walk is deterministic. Out of budget here, the flag
    // already freezes what is left (a flagged maker is cancelled when the book reaches it, R1
    // exempting only what can only reduce).
    let markets = storage::load_user_markets_ref(context, user)?;
    for &k in markets.iter() {
        if !has_open_orders(context, user, k)? {
            continue;
        }
        if *budget == 0 {
            record_continuation(context, user, &order, caller, global_status, deferred)?;
            return Ok(CrossLiquidationOutcome::Liquidated { ended: false });
        }
        // J4: an index entry naming no market is corrupt state, left out rather than failed on.
        let Some(market) = storage::load_market_ref(context, k)? else {
            continue;
        };
        crate::risk::cancel_all_orders_for_market(
            context,
            user,
            k,
            &market,
            CancelReason::Liquidation,
        )?;
        *budget -= 1;
    }

    // ── (d) / (e) CLOSE — market by market, re-checking after each ──
    //
    // Whether the deficit may set an ADL price at all: only while every cross leg is priced at a
    // mark this call trusts (see `close_market`). Decided once — no mark but this transaction's own
    // moves within it, and the block clock does not.
    let priced = every_cross_leg_is_priced(context, &health, &legs, caller, global_status)?;
    let mut continuation: Option<u64> = None;
    for (i, &k) in order.iter().enumerate() {
        let pos = storage::load_position_ref(context, user, k)?;
        if pos.amount == 0 || !is_crossed(&pos) {
            continue;
        }
        let Some(market) = storage::load_market_ref(context, k)? else {
            continue;
        };
        // J4: no price, nothing to close at (the health check already counts the leg as
        // `uPnL = MM = 0`).
        if market.mark_price == 0 {
            continue;
        }
        // The emergency stop (spec §5.3): a HALTED market's positions are frozen with its mark —
        // never closed, charged a fee or ADL'd from another market's episode. Skipped exactly like
        // a stale leg (Q10) — it also makes `priced` false — and ahead of the staleness test: the
        // freeze holds however recently the mark was computed. Its own sweep does not run while it
        // is halted; once it resumes, its frozen mark is judged by its OWN age (`mark_is_stale`
        // reads the mark's window, not the index's, which halted pushes keep advancing) until its
        // first push recomputes it, and that push (or any later tick) resumes the episode, as for
        // a stale leg.
        if leg_is_halted(&market, global_status) {
            continue;
        }
        // Q10: a stale mark is not a price to liquidate at.
        if caller.fresh_market != Some(k) && mark_is_stale(context, &market)? {
            continue;
        }
        if *budget == 0 {
            record_continuation(context, user, &order[i..], caller, global_status, deferred)?;
            return Ok(CrossLiquidationOutcome::Liquidated { ended: false });
        }
        let Some(step) =
            close_market(context, user, &market, caller.liquidator, adl_budget, priced)?
        else {
            // The leg faulted in the health check (J4): nothing evaluable to close it at, no step
            // spent.
            continue;
        };
        *budget -= 1;
        if step.leftover && continuation.is_none() {
            continuation = Some(k);
        }
        if step.healthy {
            // Q6: back at or above cross maintenance — the rest of the account is the user's
            // again (a PARTIAL liquidation).
            end_episode(context, user, k, step.e, step.cross_mm)?;
            return Ok(CrossLiquidationOutcome::Liquidated { ended: true });
        }
        if step.book_capped {
            // The IOC stopped on the distinct-maker cap with `k`'s book still holding in-band
            // liquidity, and its rest was not ADL'd. Stop the episode HERE rather than move on:
            // the cap bounds when work happens, never what is liquidated, and closing the next
            // market against its book now could liquidate a position that the uncapped close of
            // `k` would have spared (by restoring the account first) while leaving `k` open. `k`
            // still holds a cross position (the rest is > 0), and its drain, its tick or a
            // `liquidate()` through it resumes with `k` first.
            mark_deferred(context, k, caller, deferred)?;
            return Ok(CrossLiquidationOutcome::Liquidated { ended: false });
        }
    }

    // Every market this call could reach has been tried. Healthy now (or no cross position left)
    // ends the episode; otherwise the flag stays, and the work that a same-block retry could
    // finish — an ADL budget that ran out with a rest still open; a maker-capped close returned
    // above — is recorded on its market.
    let health = cross_health(context, user, None)?;
    if !health.below_cross_maintenance() {
        end_episode(context, user, start_market, health.e, health.cross_mm)?;
        return Ok(CrossLiquidationOutcome::Liquidated { ended: true });
    }
    if let Some(k) = continuation {
        mark_deferred(context, k, caller, deferred)?;
    }
    Ok(CrossLiquidationOutcome::Liquidated { ended: false })
}

/// The episode's close order (deviation D2): `start_market` first when it holds a cross position
/// — the market whose tick caught the account, with the fresh mark and the band centred on it —
/// then every other cross market holding a position by `MM_k` DESCENDING (the largest share of the
/// requirement first, so the stop condition is reached in the fewest closes), ties by market id
/// ASCENDING. Built from the detection's health legs — every one a position CROSSED in force and
/// non-zero; a faulted leg is not among them (J4).
fn close_order(legs: &[CrossHealthLeg], start_market: u64) -> Vec<u64> {
    let mut rest: Vec<(u64, i128)> = legs
        .iter()
        .filter(|l| l.market_id != start_market)
        .map(|l| (l.market_id, l.mm))
        .collect();
    rest.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let mut order = Vec::with_capacity(rest.len() + 1);
    if legs.iter().any(|l| l.market_id == start_market) {
        order.push(start_market);
    }
    order.extend(rest.into_iter().map(|(k, _)| k));
    order
}

/// What one market's close left behind.
struct CloseStep {
    /// The account is at or above cross maintenance after the close and its fees (or holds no
    /// cross position any more) — the stop condition.
    healthy: bool,
    /// `E` and `Σ_C MM` after the close and its fees.
    e: i128,
    cross_mm: i128,
    /// Same-block-recoverable work was left in this market by the ADL leg: it stopped on the
    /// shared ADL budget with a residual still open. Recorded as the episode's continuation.
    leftover: bool,
    /// The book leg stopped on the distinct-maker cap after filling something, so the rest was NOT
    /// handed to ADL (Q6): the book still has in-band liquidity a retry can reach. Unless
    /// `healthy`, the episode stops at this market and records it as deferred. (A capped IOC that
    /// filled nothing is not `book_capped`: its rest goes to ADL — see
    /// `LiquidationCloseOutcome::maker_cap_deferred`.)
    book_capped: bool,
}

/// Close `user`'s cross position in `market` — one episode step. `None` when the leg cannot be
/// evaluated (it faulted in the health check, J4), with nothing written. `priced`: every cross leg
/// of the account is priced at a mark the episode trusts ([`every_cross_leg_is_priced`]) — without
/// it no deficit sets an ADL price (see the ADL leg below).
///
/// The rest the IOC leaves goes to ADL when the IOC stopped on its limit, the band or an empty
/// book — never when it stopped on the distinct-maker cap after filling something
/// ([`CloseStep::book_capped`]), whose rest the next pass closes against the book.
fn close_market<H: PerpHost>(
    context: &mut H,
    user: Address,
    market: &Market,
    liquidator: Address,
    adl_budget: &mut u32,
    priced: bool,
) -> Result<Option<CloseStep>, PerpError> {
    let k = market.market_id;
    let mark = market.mark_price;

    // The bankruptcy price off the health check BEFORE anything moves. Pending funding is already
    // in `E` (`cWB`), and settling it below moves `W` by exactly what `cWB` held for it, so the
    // price is the same before and after the settle.
    let mut legs = Vec::new();
    let health = cross_health(context, user, Some(&mut legs))?;
    if !legs.iter().any(|l| l.market_id == k) {
        return Ok(None);
    }

    // ── Funding first, into the cross wallet ──
    //
    // `compute_funding_settlement` refuses a CROSSED position settled without its account (the
    // payment belongs to the cross wallet), so the account goes with it. Settled here rather than
    // left to the close's match: a book leg that fills nothing would never touch the taker, and
    // ADL would then close the position with its accrued funding never settled — forgiven or lost.
    settle_cross_funding(context, user, market)?;

    let pos = storage::load_position(context, user, k)?;
    let liq_amount = pos.amount;
    let qty = liq_amount.unsigned_abs();
    let side = if liq_amount > 0 { Side::Sell } else { Side::Buy };

    // ── (d) the IOC at the MM-share bankruptcy price, clamped into the band (Q4) ──
    let bankruptcy = mm_share_bankruptcy_price(market, &pos, &health, &legs);
    let limit = clamp_into_band(bankruptcy, market);
    let close = execute_liquidation_market_order(context, user, market, side, qty, Some(limit))?;
    let book_capped = close.maker_cap_deferred;
    let mut leftover = false;
    let (mut health, mut reward) =
        charge_fee_and_check(context, user, market, qty - close.remaining)?;

    // ── (e) the unfilled rest → ADL, unless the IOC already restored the account (Q6), or it
    // stopped on the distinct-maker cap having filled something (the book still has in-band
    // liquidity: the episode stops at this market and the next pass walks the book again — see
    // `liquidate_cross_account`) ──
    if health.below_cross_maintenance() && close.remaining > 0 && !book_capped {
        // R5: at the MARK while the account still has equity (the winners lose exposure, not
        // money), at the MM-share bankruptcy price once it has none (the winners absorb this
        // market's share of the deficit). Recomputed on the post-IOC state.
        //
        // ── …CLAMPED INTO THE BAND, like the IOC's limit (P3 review) ──
        //
        // `share_k = E · MM_k / Σ MM` is the whole deficit when the account's other legs are
        // gone: a deficit already REALIZED into the wallet (a reduce-only close through
        // bankruptcy, a funding run, an earlier fallback fill) next to one small leg makes `Σ MM ≈
        // MM_k`, and the unclamped price lands at any multiple of the mark — the J2 concentration
        // the MM split exists to prevent, arriving through `W` instead of through other legs'
        // uPnL, and past `i64` for a large holder at that price. The band is the farthest from
        // the mark this episode trades at, book or ADL: the winners pay at most the band's edge,
        // and what the clamped price does not transfer STAYS IN THE WALLET as a receivable — the
        // account's isolated silos net it as they close, and once it holds no position the
        // insurance fund clears the rest (owner decision Q8), the same fund an isolated close's
        // bad debt reaches. (A market whose band is set wide open accepts the wider price.)
        //
        // ── …and only off a health check every leg of which is priced (P3 review) ──
        //
        // The deficit `E` — and so `share_k` — sums EVERY cross leg at its stored mark, a leg the
        // episode skips (stale, Q10; mark 0 or unpriceable, J4) included. A leg it will not close
        // at its mark is not a price to charge this market's winners a share of a deficit by
        // either: a stale wick would make them pay a deficit that exists only at the stale price
        // (and the stale leg, left open, would hand the difference back to the account when its
        // oracle prints again). So while any leg is unpriced the ADL fills at the MARK — the
        // winners neutral, as at `E ≥ 0` — and the deficit waits on the account until that leg's
        // own tick prices it. The IOC's limit is left as it is: the book trades by choice.
        //
        // ── …and HELD AT `maxPrice`, by `run_adl` (owner decision 2026-11-19) ──
        //
        // The band's upper edge is `maxPrice`, so the bankruptcy price below is under it already.
        // The MARK can sit above it after an `updateMarket` that lowered `maxPrice`, until the
        // next oracle update (this runs on the stored mark under `liquidate()` and the drain).
        // `run_adl` fills at `min(price, maxPrice)` for every ADL, so no fill — cross or isolated —
        // executes above it; a long's gap there stays in this wallet like the band edge's (see
        // `run_adl`).
        let price = if health.e >= 0 || !priced {
            mark
        } else {
            let pos = storage::load_position(context, user, k)?;
            let mut legs = Vec::new();
            let h = cross_health(context, user, Some(&mut legs))?;
            clamp_into_band(mm_share_bankruptcy_price(market, &pos, &h, &legs), market)
        };
        run_adl(context, user, market, mark, adl_budget, Some(price))?;
        let after = storage::load_position_ref(context, user, k)?.amount.unsigned_abs();
        let (h, fee) =
            charge_fee_and_check(context, user, market, close.remaining.saturating_sub(after))?;
        health = h;
        reward = reward.saturating_add(fee);
        leftover = after > 0 && *adl_budget == 0;
    }

    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::Liquidation {
            user,
            marketId: k,
            liquidator,
            amount: liq_amount,
            reward,
            markPrice: mark,
            marginType: MarginType::Crossed.code(),
        }
        .to_log_data(),
    });
    Ok(Some(CloseStep {
        healthy: !health.below_cross_maintenance(),
        e: health.e,
        cross_mm: health.cross_mm,
        leftover,
        book_capped,
    }))
}

/// `price` clamped into `market`'s band around its mark (`math::market_band_bounds`, upper edge at
/// `maxPrice`), the farthest a cross episode trades from the mark — its IOC's limit (Q4) and its
/// ADL price alike. Total: the bounds are `u128`, the result saturates to `u64`.
fn clamp_into_band(price: u64, market: &Market) -> u64 {
    let (upper, lower) = crate::math::market_band_bounds(market);
    (price as u128).max(lower).min(upper).min(u64::MAX as u128) as u64
}

/// The clearance fee on `closed` (Q3: the notional closed × the market's rate, capped at
/// `max(0, E_after)`), then the health check the stop condition reads, fee included ("after
/// deducting realized losses and the Liquidation Clearance Fee").
///
/// ⚠️ A bankrupt account pays (almost) nothing — up to ROUNDING DUST, not exactly 0. Closed at its
/// MM-share bankruptcy price ([`mm_share_bankruptcy_price`], rounded in the account's favour),
/// market `k` moves `E` by `−share_k + ov_k`, `ov_k` being that price's overshoot over its target
/// notional. For a leg of `q` contracts `0 ≤ ov_k ≤ calc_value(1, q)` (one more on a short), and
/// `ov_k ≤ calc_value(1, q) − 1` wherever `pd + bd ≤ 6`, as on every devnet market (the bound is
/// `perp_core::math::calc_bankruptcy_price`'s). The share truncates toward zero, so
/// `E_after ≤ ov_k` — with equality on the last bankrupt leg, whose share is all of `E` — and the
/// fee is at most `min(due, ov_k)`: the dust goes to the insurance fund, not to the account (on the
/// last leg its wallet ends at `ov_k − fee`, 0 whenever the due covers it). A short split across
/// `n` ADL fills where `pd + bd > 6` adds up to `n − 1` quote units, an IOC that filled part of the
/// leg at its limit up to one. The devnet gate's case — long 0.01 BTC, `E = −26_359_001`: fee 99
/// of 3_163_005 due — is pinned by `risk::tests::cross_liquidation`'s
/// `a_bankrupt_cross_account_pays_its_bankruptcy_price_rounding_dust_as_the_clearance_fee`. A close
/// the band clamps, one ADL'd at the mark because a leg is unpriced, or a long's ADL held at a
/// `maxPrice` below the mark deep enough to take its equity under zero, leaves `E_after < 0` and
/// pays 0; an IOC fill BETTER than its limit is no dust — a real surplus, charged up to the due.
fn charge_fee_and_check<H: PerpHost>(
    context: &mut H,
    user: Address,
    market: &Market,
    closed: u64,
) -> Result<(CrossHealth, u64), PerpError> {
    let health = cross_health(context, user, None)?;
    let fee = crate::risk::charge_clearance_fee(
        context,
        user,
        market,
        market.mark_price,
        closed,
        health.e.max(0),
    )?;
    if fee == 0 {
        return Ok((health, 0));
    }
    // The fee left the wallet, so `E` fell by exactly it and `Σ MM` did not move — but re-price
    // rather than patch: the health is never adjusted by a delta (R13).
    Ok((cross_health(context, user, None)?, fee))
}

/// The MM-share bankruptcy price of `pos` (cross report §3.2, owner decision Q5, deviation D4):
/// the price at which closing the whole position realizes `uPnL_k(mark) − share_k`, with
/// `share_k = E · MM_k / Σ MM` — this market's proportional share of the account's equity, or of
/// its deficit when `E < 0`. Closing every market at its share leaves the ratio `E / Σ MM`
/// unchanged at each step and ends at `E = 0`: the deficit is split across the account's cross
/// markets by maintenance margin, not dumped on whichever market ticked first (J2).
///
/// In `calc_bankruptcy_price`'s terms the target is a closing notional of `N_k(mark) − share_k`,
/// rounded in the ACCOUNT's favour (a long sells at no less, a short buys at no more). `0` where no
/// positive price exists (a long may then sell at any price; a short can buy back at none).
///
/// TOTAL, and `share_k` EXACT ([`mm_share`]): the product `E · MM_k` is formed in `U256`, as
/// `AdlRank` forms its products, never divided first. (It used to fall back to `(E / Σ MM) · MM_k`
/// when the `i128` product overflowed, which misprices `share_k` by up to `MM_k` — and this price is
/// the ADL fill price of the episode's residual, so money moves on it: between the ADL winners and
/// the insurance fund. T2 prices funding legs past `i64`, which takes `E` toward `2^70` and made the
/// fallback reachable — H10.) A target outside `i64` saturates to the price bound it points at — and
/// so does a long's target inside it whose price is past every one its value can be computed at
/// (`calc_bankruptcy_price`'s `u64::MAX`, review 2026-11-21; it was the mark); an arithmetic failure
/// returns the mark (the band clamp follows). A leg missing from `legs` — faulted — returns the
/// mark too.
fn mm_share_bankruptcy_price(
    market: &Market,
    pos: &PerpPosition,
    health: &CrossHealth,
    legs: &[CrossHealthLeg],
) -> u64 {
    let mark = market.mark_price;
    let Some(leg) = legs.iter().find(|l| l.market_id == market.market_id) else {
        return mark;
    };
    let share = if health.cross_mm > 0 {
        mm_share(health.e, leg.mm, health.cross_mm)
    } else {
        // `Σ MM == 0` with the account below it means `E < 0` and every leg priced at `MM = 0`:
        // the whole deficit is this market's to clear.
        health.e
    };
    // `N_k(mark)`: the leg's `uPnL` less the entry basis (`uPnL = N + vQuote`, mark ≠ 0 here).
    // Saturating: `|share| <= |E|`, so it cannot bind on any reachable account.
    let target = leg
        .upnl
        .saturating_sub(i128::from(pos.v_quote_balance))
        .saturating_sub(share);
    // A long's price rises with the target, a short's falls (its notional is negative).
    let bound = if (target > 0) == (pos.amount > 0) { u64::MAX } else { 0 };
    let Some(neg_target) = i64::try_from(target).ok().and_then(i64::checked_neg) else {
        return bound;
    };
    crate::math::calc_bankruptcy_price(
        pos.amount,
        neg_target,
        0,
        market.base_decimals,
        market.price_decimals,
    )
    .unwrap_or(mark)
}

/// `share_k = E · MM_k / Σ MM`, EXACT, truncated toward zero — `i128` division's own rounding, so
/// it is bit-identical to `E · MM_k / Σ MM` in `i128` wherever that product fits. The product is
/// formed in `U256` (`|E| < 2^128`, `MM_k < 2^127`: below `2^255`), as `AdlRank` forms its exact
/// products (H10). `Σ MM > 0` and `0 <= MM_k <= Σ MM` (a summand of it), so `|share_k| <= |E|` and
/// the result fits; the clamps below are for a corrupt leg set only.
fn mm_share(e: i128, mm_k: i128, cross_mm: i128) -> i128 {
    use alloy_primitives::U256;
    debug_assert!(cross_mm > 0 && (0..=cross_mm).contains(&mm_k), "{mm_k} of {cross_mm}");
    let q = U256::from(e.unsigned_abs()) * U256::from(mm_k.unsigned_abs())
        / U256::from(cross_mm.unsigned_abs().max(1));
    let mag = u128::try_from(q).unwrap_or(u128::MAX);
    if e < 0 {
        // `-mag`, down to `i128::MIN` (`mag = 2^127` wraps onto it exactly).
        0i128.wrapping_sub_unsigned(mag.min(1 << 127))
    } else {
        i128::try_from(mag).unwrap_or(i128::MAX)
    }
}

/// Every cross position of `user` is priced at a mark the episode trusts: a leg the detection's
/// health check evaluated (`legs`; one it could not — a leg naming no market, or one whose
/// arithmetic faulted, J4 — is counted in `health.faulted_legs` instead), in a market that is not
/// HALTED ([`leg_is_halted`], `global_status` the global status the episode read), with a mark that
/// is neither `0` (J4) nor stale (Q10, judged as the close loop judges it — the market whose tick
/// runs the episode is fresh). The legs the close loop would skip are exactly the ones that fail
/// it.
///
/// The account's cross legs ARE its non-zero positions CROSSED in force (`types::CrossLegs`), so
/// the evaluated legs and the faulted count cover every one of them without a position walk.
/// Total: market and index-state loads.
fn every_cross_leg_is_priced<H: PerpHost>(
    context: &mut H,
    health: &CrossHealth,
    legs: &[CrossHealthLeg],
    caller: EpisodeCaller,
    global_status: u8,
) -> Result<bool, PerpError> {
    if health.faulted_legs != 0 {
        return Ok(false);
    }
    for leg in legs {
        let k = leg.market_id;
        let Some(market) = storage::load_market_ref(context, k)? else {
            return Ok(false);
        };
        if market.mark_price == 0
            || leg_is_halted(&market, global_status)
            || (caller.fresh_market != Some(k) && mark_is_stale(context, &market)?)
        {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The emergency stop (spec §5.3): `market` is HALTED in force — the stricter of its own status
/// and `global_status` (`TradingStatus::effective`, total) — so an episode neither closes nor
/// charges its leg, and no deficit sets an ADL price while the account holds one. Its mark is
/// frozen, and so are its positions; its orders are still cancelled (step 3). Pure: the episode
/// reads the global status once.
fn leg_is_halted(market: &Market, global_status: u8) -> bool {
    crate::types::TradingStatus::effective(market.status, global_status).is_halted()
}

/// Settle `user`'s pending funding in `market` into the cross wallet, persisted and published the
/// way every settled path publishes it (`FundingSettled` + a B-only `FUNDING_FEE` group). Nothing
/// written when nothing is owed.
fn settle_cross_funding<H: PerpHost>(
    context: &mut H,
    user: Address,
    market: &Market,
) -> Result<(), PerpError> {
    let mut pos = storage::load_position(context, user, market.market_id)?;
    let mut account = storage::load_account(context, user)?;
    let Some(pending) = crate::risk::funding::compute_funding_settlement(
        context,
        user,
        market,
        &mut pos,
        Some(&mut account),
    )?
    else {
        // No payment: the re-anchor alone is left to the close's own legs, which settle (to 0)
        // and write the position anyway.
        return Ok(());
    };
    crate::risk::funding::apply_funding_settlement(context, pending, 0)?;
    // Position BEFORE account (`run_add_position_margin`'s order). The group just published is
    // derived from exactly these two copies, so the end-of-call drain would only repeat it — the
    // same clear `liquidate_position` makes after its own funding write.
    storage::save_position(context, user, market.market_id, &pos, AccountUpdateReason::FundingFee)?;
    storage::save_account(context, user, account, AccountUpdateReason::FundingFee)?;
    storage::clear_account_snapshot_mark(context, user);
    Ok(())
}

/// End `user`'s account-level liquidation flags if the account holds no cross position any more —
/// run by the end of a call in which the account closed a CROSSED position while flagged, or
/// closed its last position (`storage::flush_account_snapshots`; recorded by `save_position`).
///
/// Both `liq_flags` bits protect or restrict the account's CROSS positions, so both end with the
/// last of them:
///
/// * **bit 1, the quarantine (T4)** — cleared silently (no event: it was never announced as a
///   state, only as the sweep's skip). This is the ONLY way it ends; there is no re-arm and no
///   admin path.
/// * **bit 0, the liquidation episode** — ended with `CrossLiquidationEnded`. The episode cannot
///   see this itself when the close is not its own: the user's reduce-only orders (accepted while
///   flagged, Q11, and filled as a maker, R1), a fired stop, the account ADL'd as a winner, an
///   isolated liquidation of its last position. Without it the flag would outlive the account's
///   last cross position — and no sweep would ever clear it, since only a market whose registry
///   holds the account visits it. `marketId` on `CrossLiquidationEnded` is the market of that last
///   close; the balances are the account's then (`E` its cross wallet, `Σ MM` 0).
///
/// An account with both bits (quarantined while already in an episode) ends both here: the
/// quarantine first, then the episode with its event.
///
/// Nothing to do — no flag, or still holding a cross position (its markets' ticks resume an
/// episode, R6; a quarantine stays) — writes and emits nothing. Total: the account and the health
/// check.
pub(crate) fn end_flag_without_cross_position<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
) -> Result<(), PerpError> {
    let flags = storage::load_account_ref(context, user)?.liq_flags;
    if flags == 0 {
        return Ok(());
    }
    // The stored cross legs rather than `CrossHealth::has_cross`: the health check leaves a leg it
    // cannot evaluate OUT of every sum (J4), and an unpriceable cross position is still a cross
    // position. The legs ARE the non-zero positions CROSSED in force — under the gate, which with
    // cross margin off (only a test can turn it off) makes none of them CROSSED.
    if crate::margin::margin_type::cross_margin_enabled()
        && !storage::load_cross_legs_ref(context, user)?.is_empty()
    {
        return Ok(());
    }
    if flags & crate::types::LIQ_FLAG_QUARANTINED != 0 {
        // Silent (`mutate_account` marks nothing): no event, no snapshot.
        storage::mutate_account(context, user, |a| {
            a.liq_flags &= !crate::types::LIQ_FLAG_QUARANTINED
        })?;
    }
    if flags & crate::types::LIQ_FLAG_IN_LIQUIDATION != 0 {
        let health = cross_health(context, user, None)?;
        end_episode(context, user, market_id, health.e, health.cross_mm)?;
    }
    Ok(())
}

/// Clear the liquidation flag and emit `CrossLiquidationEnded` with the values that ended it.
fn end_episode<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
    e: i128,
    cross_mm: i128,
) -> Result<(), PerpError> {
    storage::mutate_account(context, user, |a| {
        a.liq_flags &= !crate::types::LIQ_FLAG_IN_LIQUIDATION
    })?;
    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::CrossLiquidationEnded {
            user,
            marketId: market_id,
            crossMarginBalance: e,
            totalCrossMaintMargin: total_cross_mm_word(cross_mm),
        }
        .to_log_data(),
    });
    Ok(())
}

/// Record the continuation of an unfinished episode on the first market of `candidates` (a suffix
/// of the episode order) that still holds a cross position and is not HALTED (its drain does
/// nothing while halted, so a continuation there would wait out the halt although the episode had
/// other markets to close in). Nothing to record when none qualifies.
fn record_continuation<H: PerpHost>(
    context: &mut H,
    user: Address,
    candidates: &[u64],
    caller: EpisodeCaller,
    global_status: u8,
    deferred: &mut bool,
) -> Result<(), PerpError> {
    for &k in candidates {
        let pos = storage::load_position_ref(context, user, k)?;
        if pos.amount != 0 && is_crossed(&pos) {
            // J4: a market that does not exist is not halted; `mark_deferred` skips it as before.
            let halted = storage::load_market_ref(context, k)?
                .is_some_and(|m| leg_is_halted(&m, global_status));
            if halted {
                continue;
            }
            return mark_deferred(context, k, caller, deferred);
        }
    }
    Ok(())
}

/// Flag `market_id` as holding same-block-recoverable work: through the sweep's own result when
/// it is the market the sweep runs for, through its `deferred_work` bit otherwise (written only on
/// the transition, like `run_deferred_sweeps` does).
fn mark_deferred<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    caller: EpisodeCaller,
    deferred: &mut bool,
) -> Result<(), PerpError> {
    if caller.sweep_market == Some(market_id) {
        *deferred = true;
        return Ok(());
    }
    if let Some(m) = storage::load_market_ref(context, market_id)? {
        if m.deferred_work == 0 {
            storage::save_deferred_work(context, market_id, true)?;
        }
    }
    Ok(())
}

/// Q10: `market`'s stored mark is older than `STALE_MULT × price_update_interval`, judged by the
/// window the MARK was computed at (`IndexPriceState::mark_ts`) against the block time. A window
/// ahead of the block — at most `MAX_ORACLE_FUTURE_SKEW_SECS` ahead (Q2), an oracle that stamps
/// its own clock — is fresh.
///
/// The mark's window, NOT the index's `timestamp`: on a normal market the two are one (every push
/// recomputes the mark), but a push on a HALTED market records the index and leaves the mark
/// frozen, so the index's time runs on while the mark ages (`mark_lag`). While halted the leg is
/// skipped before this test ([`leg_is_halted`]); once the market resumes (to normal or
/// reduce-only), its frozen mark is judged by its own age until that market's first push
/// recomputes it — an hours-old mark is stale here, its leg is skipped (and makes `priced` false,
/// so no deficit sets an ADL price off it) whichever market's sweep, drain or `liquidate()` runs
/// the episode, and the resumed market's own first push finishes it. Same blob, same single read
/// per leg as before.
fn mark_is_stale<H: PerpHost>(context: &mut H, market: &Market) -> Result<bool, PerpError> {
    let marked = storage::load_index_price_state(context, market.market_id)?.mark_ts();
    let max_age = STALE_MULT.saturating_mul(market.price_update_interval);
    Ok(context.timestamp().saturating_sub(marked) > max_age)
}

/// Book orders or untriggered conditional orders of `user` in `market_id`.
fn has_open_orders<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
) -> Result<bool, PerpError> {
    Ok(storage::book_order_count(context, user, market_id)? != 0
        || !storage::load_user_algo_orders(context, user, market_id)?.is_empty())
}

fn is_crossed(pos: &PerpPosition) -> bool {
    crate::margin::margin_type::effective_margin_type(pos) == MarginType::Crossed
}

/// `Σ_C MM` as the episode events carry it: EXACT, `uint128` (T2). It is a sum of non-negative
/// maintenance margins, so it is never negative and fits `u128`; it used to be SATURATED at the
/// `uint64` bound (`saturate_u64`, deleted), a display clamp that published a number which still
/// read as the account's requirement and silently was not.
fn total_cross_mm_word(cross_mm: i128) -> u128 {
    debug_assert!(cross_mm >= 0, "Σ_C MM is a sum of non-negative terms: {cross_mm}");
    u128::try_from(cross_mm).unwrap_or_default()
}

#[cfg(test)]
mod episode_event_tests {
    use super::*;
    use crate::host::InMemoryHost;
    use alloy_sol_types::SolEvent;

    /// T2 E14: `CrossLiquidationEnded.totalCrossMaintMargin` carries `Σ_C MM` EXACTLY past `u64`
    /// (it used to saturate at `u64::MAX`). Both episode events moved to `uint128`, so their topic0s
    /// moved: pinned here, as the harness decodes them.
    #[test]
    fn the_episode_events_report_sum_mm_exactly_past_u64() {
        let mut h = InMemoryHost::new(1);
        let user = Address::repeat_byte(0x11);
        let mm = i128::from(u64::MAX) + 5;
        end_episode(&mut h, user, 7, -3, mm).unwrap();
        let log = h.logs.last().expect("the event");
        let ev = IPerpDex::CrossLiquidationEnded::decode_raw_log(log.data.topics(), &log.data.data)
            .unwrap();
        assert_eq!(
            (ev.user, ev.marketId, ev.crossMarginBalance, ev.totalCrossMaintMargin),
            (user, 7, -3, u128::from(u64::MAX) + 5)
        );
        assert_eq!(total_cross_mm_word(0), 0);
        assert_eq!(
            format!("{}", IPerpDex::CrossLiquidationStarted::SIGNATURE_HASH),
            "0x7a6d6fc6043650e79e1cd8277572401323a7ccd963df32d84dd05aae09e45dee"
        );
        assert_eq!(
            format!("{}", IPerpDex::CrossLiquidationEnded::SIGNATURE_HASH),
            "0x372e816c8223268f1189d03ef2b9538ee484dd769668671eb210e6f08febe9b6"
        );
    }
}

#[cfg(test)]
mod mm_share_tests {
    use super::mm_share;

    /// H10: `share_k` is exact where `E · MM_k` passes `i128` — the divide-first fallback it
    /// replaces gave `(E / Σ MM) · MM_k`, off by up to `MM_k` (here `2^59`, an eighth of the share).
    #[test]
    fn the_share_is_exact_past_the_i128_product() {
        let (e, mm_k, cross_mm) = (-((1i128 << 68) + (1 << 65)), 1i128 << 60, 1i128 << 66);
        assert!(e.checked_mul(mm_k).is_none(), "the vehicle overflows the i128 product");
        assert_eq!(mm_share(e, mm_k, cross_mm), -((1i128 << 62) + (1 << 59)));
        assert_eq!((e / cross_mm).saturating_mul(mm_k), -(1i128 << 62), "the old fallback");
        // The extremes: a share of all of `E`, either sign.
        assert_eq!(mm_share(i128::MIN, 7, 7), i128::MIN);
        assert_eq!(mm_share(i128::MAX, 7, 7), i128::MAX);
        assert_eq!(mm_share(i128::MIN, 0, 7), 0);
    }

    /// Bit-identical to the `i128` expression wherever its product fits — truncation toward zero
    /// included, on both signs.
    #[test]
    fn the_share_matches_the_i128_division_wherever_it_fits() {
        let mut s: u64 = 0x5eed_0000_c0ff_ee11;
        let mut next = || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        for _ in 0..20_000 {
            let cross_mm = i128::from(next() >> (next() % 60)) + 1;
            let mm_k = i128::from(next()) % (cross_mm + 1);
            let e = i128::from(next() as i64) * i128::from(next() >> (next() % 64));
            let want = e.checked_mul(mm_k).map(|p| p / cross_mm);
            if let Some(want) = want {
                assert_eq!(mm_share(e, mm_k, cross_mm), want, "{e} · {mm_k} / {cross_mm}");
            }
        }
    }
}
