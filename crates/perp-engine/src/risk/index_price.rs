//! Index price and mark price: the oracle and book-derived index updates, the basis mode, the
//! index / mark reads, and the oracle math helpers (including the mid-price sampler the book
//! calls on every best-quote change).

use super::*;
use crate::batch::{price_batch_lens, MAX_BATCH_PRICE_MARKETS};
use crate::sweep_skip::{record_sweep_skip, step_skip_log, Skip, SkipKind, SkipLocals};

// ── Index price & mark price computation ──────────────────────────────────────

/// How far ahead of the executing block the timestamp of an `updateIndexPrice` or
/// `updateIndexPrices` may be (Q2).
///
/// 0G executes delayed: an oracle transaction is signed before the block that runs it, so an
/// honest stamp is normally AT OR BELOW block time. A lead comes only from clock skew between the
/// feed and the consensus-layer proposer (block times are the CL's; consecutive blocks can share
/// a second), plus a feed that bumps a stale window by one `priceUpdateInterval` (15 s on every
/// devnet market) — so the 5 s signed-order skew would refuse honest pushes. The harm a lead
/// does is bounded by this value: an honest feed is frozen out for at most 60 s, and funding
/// settles at most 60 s early (0.2 % of an 8 h epoch). Flat, not `k · priceUpdateInterval`: a
/// 3 600 s market would otherwise admit a lead of hours. One minute, as `MAX_RECV_WINDOW`.
///
/// Bounds the RAW timestamp as sent, not the floored window: the caller controls and sees the
/// raw value, the stored (floored) lead is still at most this, and the tolerance does not grow
/// with the interval.
pub const MAX_ORACLE_FUTURE_SKEW_SECS: u64 = 60;

/// Reject reason for an `updateIndexPrice` timestamp beyond [`MAX_ORACLE_FUTURE_SKEW_SECS`].
pub const ORACLE_FUTURE_TIMESTAMP_REJECT: &str =
    "updateIndexPrice: timestamp is more than 60 s ahead of the block";

/// v46 C (`docs/perpdex-v46-spec.md` Q37): a price is stale `STALE_PRICE_INTERVALS` (5)
/// `priceUpdateInterval`s past its mark's window. The ABI constant, the one value.
pub use crate::interface::STALE_PRICE_INTERVALS;

/// The oldest a FRESH mark may be at `market`'s interval: `STALE_PRICE_INTERVALS × P`,
/// saturating (`getPriceStaleness`'s `maxAge`).
#[inline]
pub(crate) fn stale_price_max_age(market: &Market) -> u64 {
    STALE_PRICE_INTERVALS.saturating_mul(market.price_update_interval)
}

/// **The stale-price guard's predicate** (v46 C, spec Q37 / Q44): `market`'s price is STALE at
/// block time `now` when its oracle never computed a mark (`mark_ts == 0`: `addMarket`'s
/// `initialMarkPrice` is not a price — Q44, whatever the clock), or when
/// `now − mark_ts > STALE_PRICE_INTERVALS × priceUpdateInterval` (saturating; a window ahead of the
/// block is fresh). `mark_ts` is the floored window of the push that computed the mark, mirrored in
/// [`Market::mark_ts`], so this is a compare on the `Market` the caller already holds: no read.
///
/// Not a status: each operation judges it at its own block time, and the next accepted push that
/// recomputes the mark lifts it. A HALTED market's mark ages (a halted push does not compute one);
/// the halt's own refusals come first wherever a market's own operation is judged, and the
/// account-wide checks skip halted members (`margin::view::stale_cross_market`, Q43).
///
/// Deliberately NOT liquidation's `STALE_MULT` rule (3 intervals, Q45f,
/// `cross_liquidation::liq_mark_is_stale`).
#[inline]
pub(crate) fn price_is_stale(market: &Market, now: u64) -> bool {
    market.mark_ts == 0 || now.saturating_sub(market.mark_ts) > stale_price_max_age(market)
}

/// `updateIndexPrice(uint64 marketId, uint64 indexPrice, uint64 timestamp)`
///
/// Callable by the configured oracle address ONLY (v44 V2b: `not authorised: oracle not set` /
/// `not authorised: caller is not oracle`, checked before the market is read, on a halted market
/// too). A `timestamp` more than
/// [`MAX_ORACLE_FUTURE_SKEW_SECS`] ahead of the block is refused (Q2); any other is floored to the
/// market's `priceUpdateInterval` and ignored when that window is not newer than the stored one.
///
/// Steps:
/// 1. Compute Price1, Price2, ContractPrice and take their median, snapped to tick_size, as mark
///    price. Price2 is the index plus the basis of the market's `basis_mode`, that basis bounded to
///    ±`math::MAX_BASIS_BPS` (3%) of the index this push publishes on either mode (v44 V1,
///    [`crate::math::bound_basis`]), so every mark a normal push computes lies within ±3% of that
///    index, less up to one tick of flooring.
/// 2. Compute the premium sample and any funding-epoch rollover — every fallible step, before
///    the first write.
/// 3. Persist the index, mark and funding state.
/// 4. Run the band expiry and the liquidation sweep.
/// 5. Emit the single merged `MarkPriceUpdated` (index + mark + components + funding state).
///
/// On a market whose EFFECTIVE trading status is HALTED (the emergency stop, spec §5) the same
/// checks run, and an accepted push records the INDEX only — the mark stays frozen, a running
/// funding epoch is forfeited, no sweep runs, and `MarkPriceUpdated` carries the frozen mark: see
/// [`apply_halted_index_price_update`]. A reduce-only market is updated as a normal one.
pub fn run_update_index_price<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = updateIndexPriceCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("updateIndexPrice: invalid calldata"))?;

    require_oracle(caller, context)?;

    let market =
        check_external_price(context, args.marketId, args.indexPrice)?.map_err(perp_err)?;
    // Q2: the raw stamp may lead the block by at most MAX_ORACLE_FUTURE_SKEW_SECS. Checked BEFORE
    // the staleness no-op below, so a far-future stamp is refused loudly even when its window is
    // stale, and pre-write (validate-then-apply). No lower bound: an old stamp is accepted, and
    // ignored there when its window is not newer.
    if args.timestamp > context.timestamp().saturating_add(MAX_ORACLE_FUTURE_SKEW_SECS) {
        return Err(perp_err(ORACLE_FUTURE_TIMESTAMP_REJECT));
    }
    let pushed =
        write_external_price(context, market, args.marketId, args.indexPrice, args.timestamp, caller)?;
    if let Some(pushed) = pushed {
        sweep_pushed_price(context, pushed)?;
    }
    Ok(Bytes::new())
}

/// Reject reason for an `updateIndexPrices` timestamp beyond [`MAX_ORACLE_FUTURE_SKEW_SECS`].
pub const BATCH_FUTURE_TIMESTAMP_REJECT: &str =
    "updateIndexPrices: timestamp is more than 60 s ahead of the block";

/// `updateIndexPrices(uint64[] marketIds, uint64[] indexPrices, uint64 timestamp)` (v47,
/// `docs/perpdex-v47-batch-price-spec.md`)
///
/// [`run_update_index_price`] for up to [`MAX_BATCH_PRICE_MARKETS`] markets, in three stages. Each
/// goes through the markets in ascending id and finishes before the next one starts:
///
/// 0. the prices, with their events ([`write_external_price`]);
/// 1. the stops of every market whose mark stage 0 computed ([`run_stop_sweeps`]);
/// 2. the liquidations of every market that finished stage 1 ([`run_liquidations`]).
///
/// So every margin check of the call, whichever market's sweep makes it, sees every new price of
/// the call, and every stop has had its turn before the first liquidation. The budgets are those of
/// a single push, per market. A market without a new price keeps its mark and is judged and closed
/// at it, under the age rules as they are (`STALE_MULT`, `STALE_PRICE_INTERVALS`); the marks
/// computed here are exempt from the first in every sweep of the call.
///
/// What concerns the whole call reverts it before any write: the calldata, the caller, the number
/// and the order of the markets, the timestamp. What concerns one market skips that market's step
/// alone: a refused price ([`check_external_price`]), or an engine fault ([`batch_step`]). A market
/// whose stops faulted gets no liquidation sweep: that would cancel its users' orders, meet the
/// same corrupt structure and quarantine up to `MAX_APPLY_FAULTS_PER_SWEEP` of them. The accounts
/// are settled after the last stage, by the call shell (`storage::flush_account_snapshots`). That
/// is no market's step: a fault there reverts the whole call.
///
/// Each step loads its market again: a cross episode of an earlier one may have set its
/// `deferred_work`.
pub fn run_update_index_prices<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    // The lengths are held to the calldata BEFORE the decode allocates by them.
    price_batch_lens(input_bytes).map_err(|_| perp_err("updateIndexPrices: invalid calldata"))?;
    let args = updateIndexPricesCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("updateIndexPrices: invalid calldata"))?;

    require_oracle(caller, context)?;

    let n = args.marketIds.len();
    if n == 0 || n > MAX_BATCH_PRICE_MARKETS {
        return Err(perp_err(format!(
            "updateIndexPrices: expected 1 to {MAX_BATCH_PRICE_MARKETS} markets"
        )));
    }
    if args.indexPrices.len() != n {
        return Err(perp_err("updateIndexPrices: marketIds and indexPrices differ in length"));
    }
    // No duplicate, and the outcome is a function of the set of markets.
    if args.marketIds.windows(2).any(|w| w[0] >= w[1]) {
        return Err(perp_err("updateIndexPrices: marketIds must be strictly ascending"));
    }
    if args.timestamp > context.timestamp().saturating_add(MAX_ORACLE_FUTURE_SKEW_SECS) {
        return Err(perp_err(BATCH_FUTURE_TIMESTAMP_REJECT));
    }

    // ── Stage 0: the prices ──────────────────────────────────────────────────
    let mut pushed = Vec::with_capacity(n);
    for (&market_id, &price) in args.marketIds.iter().zip(&args.indexPrices) {
        let step = batch_step(context, market_id, SkipKind::PriceStep, |context| {
            let market = match check_external_price(context, market_id, price)? {
                Ok(market) => market,
                Err(refusal) => return Ok(Err(refusal)),
            };
            let pushed =
                write_external_price(context, market, market_id, price, args.timestamp, caller)?;
            if let Some(pushed) = &pushed {
                pushed.log_events(context);
            }
            Ok(Ok(pushed))
        })?;
        match step {
            Some(Ok(Some(p))) => pushed.push(p),
            // The feed's mistake about one market, not a fault: reported, and not recorded as one.
            Some(Err(refusal)) => {
                context.log(step_skip_log(SkipKind::PriceStep, market_id, refusal))
            }
            // No mark computed (the window is not newer, or the market is halted), or a fault.
            Some(Ok(None)) | None => {}
        }
    }
    let fresh_markets: Vec<u64> = pushed.iter().map(|p| p.market_id).collect();

    // ── Stage 1: the stops ───────────────────────────────────────────────────
    let mut stopped = Vec::with_capacity(pushed.len());
    for p in &pushed {
        let stops = batch_step(context, p.market_id, SkipKind::StopsStep, |context| {
            let market = p.load_market(context)?;
            run_stop_sweeps(context, p.market_id, &market, p.window, p.mark_price)
        })?;
        if let Some(stops) = stops {
            stopped.push((p, stops));
        }
    }

    // ── Stage 2: the liquidations ────────────────────────────────────────────
    for (p, stops) in stopped {
        batch_step(context, p.market_id, SkipKind::LiquidationsStep, |context| {
            let market = p.load_market(context)?;
            let id = p.market_id;
            let report =
                run_liquidations(context, id, &market, p.mark_price, stops, &fresh_markets)?;
            report.emit(context, id);
            Ok(())
        })?;
    }
    Ok(Bytes::new())
}

/// Runs one step of a price batch, one market in one stage, under its own checkpoint. A `Reject`
/// from it is an engine fault: every write and log of the step is rolled back, the fault is
/// reported (`IndexPriceStepSkipped`, and node-locally like a sweep's skipped item) and `None` lets
/// the call go on. `Fatal` and the shell errors are not caught: the checkpoint is closed and they
/// propagate.
fn batch_step<H: PerpHost, T>(
    context: &mut H,
    market_id: u64,
    kind: SkipKind,
    step: impl FnOnce(&mut H) -> Result<T, PerpError>,
) -> Result<Option<T>, PerpError> {
    let cp = context.checkpoint();
    crate::fault::note_step(Some(kind));
    // The fault sweeps' forced-skip reference (`crate::fault`): fail THIS step at its start. Always
    // `None` in a node build.
    let forced =
        crate::fault::take_forced_skip(kind, Address::ZERO, market_id, [0; 32]).is_some();
    let r = if forced { Err(perp_err(crate::fault::FAULT_REASON)) } else { step(context) };
    crate::fault::note_step(None);
    match r {
        Ok(done) => {
            context.checkpoint_commit();
            Ok(Some(done))
        }
        Err(PerpError::Reject(reason)) => {
            // FIRST: the row must survive.
            context.checkpoint_revert(cp);
            context.log(step_skip_log(kind, market_id, &reason));
            record_sweep_skip(&Skip {
                kind,
                user: Address::ZERO,
                market_id,
                item_id: [0; 32],
                spent: 0,
                quarantined: false,
                reason: &reason,
                locals: SkipLocals::default(),
            });
            Ok(None)
        }
        Err(e) => {
            context.checkpoint_revert(cp);
            Err(e)
        }
    }
}

/// The market an external price is for, or the text it is refused with. Writes nothing; an `Err` is
/// a fault, never a refusal.
fn check_external_price<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    price: u64,
) -> Result<Result<std::sync::Arc<Market>, &'static str>, PerpError> {
    if price == 0 {
        return Ok(Err("updateIndexPrice: indexPrice must be > 0"));
    }
    let Some(market) = storage::load_market_ref(context, market_id)? else {
        return Ok(Err("updateIndexPrice: unknown market"));
    };
    if price > market.max_price {
        return Ok(Err("updateIndexPrice: indexPrice exceeds market maximum"));
    }
    Ok(Ok(market))
}

/// Writes one external price that passed [`check_external_price`] and the timestamp bound, and
/// runs no sweep. `None` when no mark was computed: the window is not newer (nothing written), or
/// the market is HALTED (the index recorded and its event logged).
fn write_external_price<H: PerpHost>(
    context: &mut H,
    market: std::sync::Arc<Market>,
    market_id: u64,
    price: u64,
    timestamp: u64,
    updater: Address,
) -> Result<Option<PushedPrice>, PerpError> {
    let effective_timestamp = align_price_update_timestamp(timestamp, market.price_update_interval);
    let prev_index_state = storage::load_index_price_state(context, market_id)?;
    if effective_timestamp <= prev_index_state.timestamp {
        return Ok(None);
    }
    // ── The emergency stop (spec §5.1) ───────────────────────────────────────
    // Every check above is the one a normal market gets: a HALTED market's feed is authorised and
    // validated exactly as before, and a stale window is still the silent no-op. What the status
    // changes is what an accepted push DOES — on a halted market it records the index only (see
    // `apply_halted_index_price_update`). Read here, once, and handed on to the sweeps.
    let status = storage::effective_trading_status(context, &market)?;

    // ── Handover from the book-derived index ─────────────────────────────────
    // The external feed is authoritative again, but jumping straight to it would move the
    // mark — and therefore every maintenance check — by the whole accumulated difference in
    // one update. Blend linearly to it over INDEX_RAMP_SECS instead. The ramp always LANDS on
    // the external price (see `index_ramp_blend`), so this delays the handover, it does not
    // dilute it.
    let mut mode = storage::load_index_mode_state(context, market_id)?;
    if mode.from_book {
        // First external update after a book-driven stretch: anchor the ramp where the book
        // left the index.
        mode.ramp_from = prev_index_state.index_price;
        mode.ramp_start_ts = effective_timestamp;
        mode.from_book = false;
    }
    let index_price = if mode.ramp_from != 0 {
        let elapsed = effective_timestamp.saturating_sub(mode.ramp_start_ts);
        let blended = crate::math::index_ramp_blend(
            mode.ramp_from,
            price,
            elapsed,
            crate::math::INDEX_RAMP_SECS,
        );
        if elapsed >= crate::math::INDEX_RAMP_SECS {
            mode.ramp_from = 0;
            mode.ramp_start_ts = 0;
        }
        blended.clamp(1, market.max_price)
    } else {
        price
    };
    // Keep the accumulator in step with the exposed index on THIS path too, so the book path
    // never needs a seeding special case.
    mode.index_scaled = crate::math::scaled_from_index(index_price);

    if status.is_halted() {
        apply_halted_index_price_update(
            context,
            market_id,
            &market,
            index_price,
            effective_timestamp,
            updater,
            prev_index_state,
            Some(&mode),
        )?;
        return Ok(None);
    }
    write_index_price_update(
        context,
        market_id,
        market,
        index_price,
        effective_timestamp,
        updater,
        prev_index_state,
        &mode,
        status,
    )
    .map(Some)
}

/// `updateIndexPriceFromBook(uint64 marketId)` — advance the index from this market's own book
/// while the external feed has nothing to publish.
///
/// Takes no timestamp on purpose: there is no external observation to stamp. The future-dated
/// freeze a caller-supplied stamp can cause is bounded on the external path by
/// [`MAX_ORACLE_FUTURE_SKEW_SECS`]; here a stamp would still be unsafe, because `alpha` is
/// derived from the elapsed time — a caller could submit several updates in ONE block with
/// hand-rolled timestamps (each within that bound) and walk the EWMA toward convergence. The
/// per-update cap bounds the step, not the number of steps.
///
/// On a market whose EFFECTIVE trading status is HALTED it is an `updateIndexPrice` that carries
/// the index already stored (spec §4 puts both selectors in one row: "succeeds, records only the
/// index"): the same window gating, then the stored index re-recorded at the new window, the
/// funding epoch forfeited (rule D4) and the halted-form `MarkPriceUpdated` emitted — see
/// [`apply_halted_index_price_update`]. It derives NO new index: its only input is the book, which
/// the halt freezes (cancels could still move it). A market with no index yet is a silent success
/// there, not the refusal a normal market gets.
pub fn run_update_index_price_from_book<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = updateIndexPriceFromBookCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("updateIndexPriceFromBook: invalid calldata"))?;

    // Oracle-only, like `updateIndexPrice` (v44 V2b), before the market is read: the halted path
    // below is gated too (Q11).
    require_oracle(caller, context)?;

    let market = storage::load_market_ref(context, args.marketId)?
        .ok_or_else(|| perp_err("updateIndexPriceFromBook: unknown market"))?;

    let effective_timestamp =
        align_price_update_timestamp(context.timestamp(), market.price_update_interval);
    let prev_index_state = storage::load_index_price_state(context, args.marketId)?;
    if effective_timestamp <= prev_index_state.timestamp {
        return Ok(Bytes::new());
    }
    // ── The emergency stop (spec §4 row "updateIndexPrice(FromBook)", §5.1–§5.2) ─────────────
    // On a market whose EFFECTIVE status is HALTED this push is the external feed's halted push
    // with the STORED index: recorded unchanged at the new window, the funding epoch forfeited
    // (D4), the frozen mark published. A halt seen only through this selector (a US-equity closed
    // session) must forfeit the epoch too, or the first normal push after the resume would
    // forward-fill the halted slots and settle an epoch across the halt (§5.2: no funding for
    // halted time). No new index is DERIVED: the book is frozen (a cancel can still move it), so
    // stepping the EWMA toward it would publish a price nobody traded at. The index-mode state is
    // not touched (no EWMA step, no ramp change), so it is not rewritten. Same window gating as
    // the external halted push (above); a market with no index yet has nothing to re-record —
    // a silent success, so a feeder alternating the two selectors never reverts on a halt.
    let status = storage::effective_trading_status(context, &market)?;
    if status.is_halted() {
        if prev_index_state.index_price == 0 {
            return Ok(Bytes::new());
        }
        // Bounded like every recorded index: `updateMarket` may have lowered `maxPrice` below
        // the stored index during the halt.
        let index_price = prev_index_state.index_price.min(market.max_price);
        apply_halted_index_price_update(
            context,
            args.marketId,
            &market,
            index_price,
            effective_timestamp,
            caller,
            prev_index_state,
            None,
        )?;
        return Ok(Bytes::new());
    }
    // A closed-session oracle needs the session to have been open once: with no prior index
    // there is nothing to walk away from, and the mark would derive from the book alone.
    if prev_index_state.index_price == 0 {
        return Err(perp_err(
            "updateIndexPriceFromBook: market has no index price yet",
        ));
    }

    let mut mode = storage::load_index_mode_state(context, args.marketId)?;
    if mode.index_scaled == 0 {
        // Market last updated before this field existed, or never through the external path.
        mode.index_scaled = crate::math::scaled_from_index(prev_index_state.index_price);
    }

    // Everything below is pure arithmetic on values already loaded — no fallible step sits
    // between here and the first write, which is what validate-then-apply requires.
    let dt = effective_timestamp.saturating_sub(prev_index_state.timestamp);
    let alpha = crate::math::ewma_alpha(dt);
    let hot = storage::load_market_hot(context, args.marketId)?;
    let ipd =
        crate::math::book_impact_delta(hot.best_bid, hot.best_ask, prev_index_state.index_price);
    mode.index_scaled =
        crate::math::ewma_index_step(mode.index_scaled, alpha, ipd, market.max_price);
    mode.from_book = true;
    // A book update supersedes any ramp still in flight (the feed went away again).
    mode.ramp_from = 0;
    mode.ramp_start_ts = 0;

    let index_price = crate::math::index_from_scaled(mode.index_scaled).clamp(1, market.max_price);

    let pushed = write_index_price_update(
        context,
        args.marketId,
        market,
        index_price,
        effective_timestamp,
        caller,
        prev_index_state,
        &mode,
        status,
    )?;
    sweep_pushed_price(context, pushed)?;
    Ok(Bytes::new())
}

/// A push that computed a mark ([`write_index_price_update`]): written, its sweeps still to run and
/// its price events still to log.
struct PushedPrice {
    market_id: u64,
    /// The push's floored window: the index's, and the mark's (`Market::mark_ts`).
    window: u64,
    mark_price: u64,
    /// The market's effective trading status, never halted.
    status: crate::types::TradingStatus,
    mark_event: IPerpDex::MarkPriceUpdated,
    /// Set when the push ended a funding epoch.
    funding_event: Option<IPerpDex::FundingRateComputed>,
}

impl PushedPrice {
    /// The market as the sweeps must see it.
    ///
    /// LOADED AGAIN, never the copy the push was computed from: that Arc predates `save_mark`, so
    /// its `mark_price` is the OLD one. The sweep threads this `Market` down to `match_order`,
    /// which centres the fill-time price band on `market.mark_price` — so the old copy would check
    /// maintenance against the NEW mark while banding the close around the OLD one, disagreeing by
    /// exactly the move that triggered the sweep. At the default band that puts the whole live book
    /// out of range after any large move: the close absorbs nothing, the residual is insolvent, and
    /// it routes to ADL instead of the book and the insurance fund — inverting the intended
    /// precedence precisely when the sweep matters most.
    fn load_market<H: PerpHost>(
        &self,
        context: &mut H,
    ) -> Result<std::sync::Arc<Market>, PerpError> {
        let market = storage::load_market_ref(context, self.market_id)?.ok_or_else(|| {
            crate::errors::perp_invariant_err("index price update: market vanished before sweep")
        })?;
        debug_assert_eq!(
            market.mark_price, self.mark_price,
            "liquidation sweep: the band centre must be the mark the maintenance check uses"
        );
        debug_assert_eq!(market.mark_ts, self.window, "the mirror is this push's window");
        Ok(market)
    }

    /// Logs the price events: `MarkPriceUpdated`, then `FundingRateComputed` if an epoch ended.
    fn log_events<H: PerpHost>(&self, context: &mut H) {
        let mut log = |data| context.log(Log { address: PERP_DEX_ADDRESS, data });
        log(self.mark_event.to_log_data());
        if let Some(funding) = &self.funding_event {
            log(funding.to_log_data());
        }
    }
}

/// What a single push does once its price is written: the market's sweeps, synchronously inside this
/// oracle tx (so `Liquidation` logs attach to this receipt, and there is zero window before the
/// sweep runs), then the price events, then `SweepBacklog`.
fn sweep_pushed_price<H: PerpHost>(
    context: &mut H,
    pushed: PushedPrice,
) -> Result<(), PerpError> {
    let market = pushed.load_market(context)?;
    let backlog = run_deferred_sweeps(
        context,
        pushed.market_id,
        &market,
        pushed.window,
        pushed.mark_price,
        &[pushed.market_id],
        pushed.status,
    )?;
    pushed.log_events(context);
    // v46 F (spec Q72, Q74): what the sweeps left undone, as the handler's last log — only when
    // there is something to say. The shell's end-of-call `AccountBalanceChanged` snapshots, if
    // any, follow it (`call::run_perp_dex_call`).
    if let Some(report) = backlog {
        report.emit(context, pushed.market_id);
    }
    Ok(())
}

/// The half of an index-price update that does not care where the price came from: everything up to
/// the sweeps, which the caller runs on the returned [`PushedPrice`].
///
/// Split out so the external price, alone or in a batch, and `updateIndexPriceFromBook` cannot
/// drift: mark recomputation, the index-history checkpoints, the premium accumulator, funding epoch
/// rollover and the events are one code path with one write set, reached by two different ways of
/// deriving `index_price`.
///
/// CONTRACT — the caller owns all of this, because it is selector-specific: authorisation,
/// calldata decoding, loading `market`, bounding `index_price` into `1..=market.max_price`,
/// flooring the timestamp, and the `effective_timestamp <= prev_index_state.timestamp`
/// staleness gate. `prev_index_state` is the state that gate read — it is consumed here as the
/// history checkpoint closing the previous interval, so re-loading it would cost a second
/// probe for a value the caller already holds.
///
/// Everything above the first `storage::save_*` is read-only, which is what lets a caller
/// validate-then-apply (#23).
///
/// Never reached on a market whose EFFECTIVE trading status is halted: both callers send that to
/// [`apply_halted_index_price_update`]. `status` is the status they read, handed on to the sweeps
/// ([`PushedPrice::status`]) so it is not read twice.
///
/// The stored `IndexPriceState` gets `mark_lag = 0`: this push (re)computes the mark, so the
/// mark's window is the index's (`IndexPriceState::mark_ts`).
#[allow(clippy::too_many_arguments)]
fn write_index_price_update<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    market: std::sync::Arc<Market>,
    index_price: u64,
    effective_timestamp: u64,
    updater: Address,
    prev_index_state: IndexPriceState,
    mode: &IndexModeState,
    status: crate::types::TradingStatus,
) -> Result<PushedPrice, PerpError> {
    debug_assert!(!status.is_halted(), "a halted market's push publishes no mark");
    // Enforced once, for both paths. NOT a debug_assert: the premium index at
    // `(mark - index) * FUNDING_RATE_ONE / index` below divides with a plain `/`, and the
    // release profile is `panic = "abort"` — a zero here would take the NODE down rather than
    // revert the transaction.
    if index_price == 0 {
        return Err(crate::errors::perp_invariant_err(
            "index price update: index price must be > 0",
        ));
    }

    // ── 1. Compute mark price components ─────────────────────────────────────
    let mut funding = storage::load_funding_state(context, market_id)?;
    let MarkInputs { price1, price2, legacy_history, ewma_basis } = compute_mark_inputs(
        context,
        market_id,
        &market,
        index_price,
        effective_timestamp,
        &funding,
        prev_index_state,
    )?;

    // Contract price: latest traded price, falling back to index before any trade.
    let last_traded = storage::load_last_traded_price(context, market_id)?;
    let contract_price = if last_traded == 0 {
        index_price
    } else {
        last_traded
    };

    let raw_mark = median_u64(price1, price2, contract_price);

    // Snap to tick_size (floor), bounded by [tick_size, max_price].
    let mark_price = if market.tick_size > 0 {
        let snapped = (raw_mark / market.tick_size) * market.tick_size;
        snapped.max(market.tick_size).min(market.max_price)
    } else {
        raw_mark.min(market.max_price).max(1)
    };

    // ── 2. Premium index + funding epoch, COMPUTED before the first write ─────
    // Every fallible step of the funding update — the slot fill, the epoch average, the
    // cumulative-index fold and both funding-clock advances — runs here, on values already loaded,
    // so a refusal reverts with nothing written (validate-then-apply). The writes themselves follow
    // in step 3, in the order they always ran. The premium index and the accumulator are `i128`,
    // each sample capped at `math::PI_CAP` (T2): neither can refuse any more on a reachable state,
    // and `calc_funding_rate` is total.
    let mut computed_rate: Option<(i64, i128, u64)> = None; // (rate, avg_pi, sample_count)
    // What `MarkPriceUpdated` publishes: the rate THIS epoch would settle at if it ended now.
    // Seeded with the last settled rate so a market with funding disabled (`funding_interval == 0`,
    // the block below never runs) still reports something meaningful rather than zero.
    let mut predicted_rate = funding.last_funding_rate;
    // What step 3 persists for funding: (whether `funding` is saved, the accumulator).
    let mut funding_writes: Option<(bool, PremiumIndexAccumulator)> = None;
    if market.funding_interval > 0 {
        let mut acc = storage::load_premium_accumulator(context, market_id)?;
        let mut save_funding = false;

        // PI = (mark_price − index_price) × FUNDING_RATE_ONE / index_price, in `i128` and EXACT
        // (`|mark − index| < 2^64`, so the product is below `2^84`: the checked form is total;
        // `index_price > 0` is enforced above), then taken at most `math::PI_CAP` = `2^70` (T2).
        // The cap is rate-preserving (the proof is on `PI_CAP`), so the premium index can no longer
        // refuse the tick — it used to, past `i64`. A sample is above `−10^6` (the mark is ≥ 1).
        let pi: i128 = (i128::from(mark_price) - i128::from(index_price))
            .checked_mul(i128::from(FUNDING_RATE_ONE))
            .ok_or_else(|| perp_overflow("index price update: premium index"))?
            / i128::from(index_price);
        let pi = pi.min(crate::math::PI_CAP);

        // Initialize epoch on first oracle update. The first observed PI is the
        // first theoretical sample slot for this funding epoch.
        //
        // This is ALSO where funding resumes after an emergency halt: the halted market's first
        // accepted push — by any selector, all take `apply_halted_index_price_update` — forfeited
        // the running epoch (rule D4), so the first push after it resumes finds no epoch
        // (`epoch_start_ts == 0`) and no boundary (`next_funding_ts == 0`) and starts a fresh one
        // here — window + `fundingInterval`, as on a new market. The halted stretch is never
        // sampled. (A halt no accepted push observed — lifted before the next one, or every push in
        // it stale — forfeited nothing: the epoch simply continues, its missed slots forward-filled
        // as across any oracle silence.)
        if acc.epoch_start_ts == 0 {
            acc.start_epoch(effective_timestamp, effective_timestamp, pi)?;
            if funding.next_funding_ts == 0 {
                funding.next_funding_ts = effective_timestamp
                    .checked_add(market.funding_interval)
                    .ok_or_else(|| perp_overflow("index price update: next funding timestamp"))?;
            }
        }

        // Epoch boundary: compute the new funding rate, reset accumulator.
        if effective_timestamp >= funding.next_funding_ts {
            // The epoch's last slots are EVERY grid slot strictly before the boundary, forward-filled
            // (SIDE-1). That is `next − P` while the boundary is on the grid of the interval in
            // force — always, while `priceUpdateInterval` never changed — but a change can leave
            // `next` off the new grid, and then the last grid slot before it is not `next − P`: that
            // slot was dropped (one slot short), unless a push happened to land on it.
            let epoch_last_slot_ts = funding.next_funding_ts.saturating_sub(1);
            acc.fill_slots_until(epoch_last_slot_ts, market.price_update_interval, None)?;
            let avg_pi = acc.average()?;
            let rate = calc_funding_rate(avg_pi, market.interest_rate);
            let sample_count = acc.sample_count;

            funding.last_funding_rate = rate;
            // Fold this epoch's funding into the cumulative index so positions
            // can settle lazily against the delta since their last touch.
            let index_step = (mark_price as i128)
                .checked_mul(rate as i128)
                .ok_or_else(|| perp_overflow("index price update: funding index step"))?;
            funding.cumulative_funding_index = funding
                .cumulative_funding_index
                .checked_add(index_step)
                .ok_or_else(|| perp_overflow("index price update: funding index"))?;
            // The first boundary after this push, in one step however many epochs the oracle
            // was silent for (Q2: the loop it replaces ran once per missed epoch). Settles ONE
            // epoch at this mark either way.
            funding.next_funding_ts = crate::math::next_funding_boundary_after(
                funding.next_funding_ts,
                effective_timestamp,
                market.funding_interval,
            )
            .ok_or_else(|| perp_overflow("index price update: next funding timestamp"))?;
            // ... rounded UP onto the grid of the interval in force (SIDE-1, S1). After a
            // `priceUpdateInterval` change the boundary keeps the phase of the epoch's first window
            // and can sit OFF the new grid; a boundary off the grid settles at the first window
            // after it, so every later epoch would settle late by the same `P − phase` seconds
            // (up to `P − 1`), for good, behind a published `nextFundingTime` no feed can hit.
            // Rounding up keeps the next epoch's start `next − F` on the grid as well (F is a
            // multiple of P) and at or before this window. A no-op while the boundary is on the
            // grid — always, while P never changed; only the transitional epoch (the one running
            // at the change) keeps the off-grid boundary, and the `next − 1` fill above covers it.
            let p = market.price_update_interval;
            if p > 0 && funding.next_funding_ts % p != 0 {
                funding.next_funding_ts = funding
                    .next_funding_ts
                    .checked_add(p - funding.next_funding_ts % p)
                    .ok_or_else(|| perp_overflow("index price update: next funding timestamp"))?;
            }
            save_funding = true;

            acc = PremiumIndexAccumulator::default();
            acc.start_epoch(
                funding.next_funding_ts - market.funding_interval,
                effective_timestamp,
                pi,
            )?;
            computed_rate = Some((rate, avg_pi, sample_count));
        } else if acc.epoch_start_ts > 0 || funding.next_funding_ts > 0 {
            acc.fill_slots_until(effective_timestamp, market.price_update_interval, Some(pi))?;
            // Save updated next_funding_ts if it was just initialized.
            save_funding = true;
        }
        // SIDE-1, invariant S1: an accepted push lands its OWN premium sample. Its window is a slot
        // of the grid in force (floored to it) and after every slot already filled (the last one is
        // at most the previous window, and the boundary fill stops before the boundary, which this
        // window has passed), so the fill above — or the epoch start — ends on it with its PI.
        debug_assert!(
            acc.last_sample_ts == effective_timestamp && acc.last_pi == pi,
            "SIDE-1: an accepted push lands its own premium sample ({acc:?} at {effective_timestamp}, \
             PI {pi})"
        );

        // Recomputed on EVERY push, from the accumulator as it now stands — after this sample was
        // folded in (`fill_slots_until`), or after the boundary reset re-seeded it with this sample.
        // One i128 division; no new storage, and `market.interest_rate` is already loaded.
        predicted_rate = calc_funding_rate(acc.average()?, market.interest_rate);

        funding_writes = Some((save_funding, acc));
    }

    // ── 3. Persist index price, mark price, funding state ─────────────────────
    // The first write: every decision this update makes is above it. `mark_lag: 0` — the mark
    // saved below is this window's, whatever lag a halted push before it left (resumed market).
    let published = IndexPriceState {
        index_price,
        timestamp: effective_timestamp,
        mark_lag: 0,
    };
    storage::save_index_price_state(context, market_id, &published)?;
    if let Some((mut index_history, max_index_checkpoints)) = legacy_history {
        index_history.push_retaining(published, max_index_checkpoints, effective_timestamp);
        storage::save_index_price_history(context, market_id, &index_history)?;
    }
    if let Some(basis) = &ewma_basis {
        storage::save_price_basis_ewma(context, market_id, basis)?;
    }
    storage::save_index_mode_state(context, market_id, mode)?;
    // The mark and its window in one `Market` write (v46 C, spec Q38): `Market::mark_ts` mirrors
    // the `IndexPriceState::mark_ts()` just saved (`mark_lag: 0`, so this window).
    storage::save_mark(context, market_id, mark_price, effective_timestamp)?;
    if let Some((save_funding, acc)) = &funding_writes {
        if *save_funding {
            storage::save_funding_state(context, market_id, &funding)?;
        }
        storage::save_premium_accumulator(context, market_id, acc)?;
    }

    // ── 4. The events, for the caller to log ──────────────────────────────────
    // ONE price event per update. This used to be `IndexPriceUpdated` immediately followed by
    // `MarkPriceUpdated` describing the same mark under a different field name, which every
    // consumer then had to de-duplicate; the two are merged.
    //
    // `fundingRate`/`nextFundingTime` are read off the `funding` local, which is the SAME
    // `FundingState` loaded at the top of this function for `compute_price1` and is post-update
    // (the epoch branch above assigns and saves through it; nothing between here and there writes
    // funding state). So it costs zero extra reads and it agrees with `getFundingState` — including
    // BETWEEN epochs, where no `FundingRateComputed` fires and a consumer previously had to cache
    // the last rate across pushes.
    Ok(PushedPrice {
        market_id,
        window: effective_timestamp,
        mark_price,
        status,
        mark_event: IPerpDex::MarkPriceUpdated {
            marketId: market_id,
            markPrice: mark_price,
            indexPrice: index_price,
            fundingRate: predicted_rate,
            estimatedSettlePrice: crate::math::calc_estimated_settle_price(
                mark_price,
                predicted_rate,
            ),
            nextFundingTime: funding.next_funding_ts,
            price1,
            price2,
            // The FLOORED oracle timestamp: which price window this update belongs to, NOT when it
            // was delivered. A `@markPrice` stream's `E` is block time, not this.
            priceWindowTs: effective_timestamp,
            updater,
        },
        funding_event: computed_rate.map(|(rate, avg_pi, sample_count)| {
            IPerpDex::FundingRateComputed {
                marketId: market_id,
                fundingRate: rate,
                avgPremiumIndex: avg_pi,
                sampleCount: sample_count,
                timestamp: effective_timestamp,
            }
        }),
    })
}

/// The two computed components of the mark's median, and what computing them leaves to persist.
struct MarkInputs {
    /// The index adjusted by the funding basis (`compute_price1`).
    price1: u64,
    /// The index plus the top-of-book basis of the market's `basis_mode`, bounded to
    /// ±[`crate::math::basis_bound`] of the index (v44 V1).
    price2: u64,
    /// Window basis: the index history with the previous checkpoint pushed, and its retention
    /// bound — the caller pushes this update's own checkpoint before it saves.
    legacy_history: Option<(crate::types::IndexPriceHistory, usize)>,
    /// EWMA basis: the basis stepped to this window.
    ewma_basis: Option<crate::types::PriceBasisEwma>,
}

/// Price1 and Price2 for an update publishing `index_price` at `effective_timestamp`, off `funding`
/// as the caller holds it. READ-ONLY: what the basis leaves to persist is returned, so a caller
/// decides what it writes ([`write_index_price_update`] all of it; the halted path the index
/// checkpoints only). The one refusal (an index past `i64`, unreachable under `maxPrice`) is before
/// any write.
///
/// Price2's basis is bounded HERE, once, for both modes (v44 V1, Q1): whatever the window average
/// or the EWMA says, `price2 ∈ index_price ± ⌊index_price · 3%⌋`. The reference is `index_price`
/// as passed — the index THIS update publishes (Q2), not the checkpoints a window average was
/// taken against. The window samples themselves stay raw. On the halted path the bounded price2
/// is published, not taken into a mark.
#[allow(clippy::too_many_arguments)]
fn compute_mark_inputs<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    market: &Market,
    index_price: u64,
    effective_timestamp: u64,
    funding: &FundingState,
    prev_index_state: IndexPriceState,
) -> Result<MarkInputs, PerpError> {
    // Price1: index adjusted by funding basis.
    let price1 = compute_price1(index_price, funding, market, effective_timestamp);

    // Price2: index plus the top-of-book basis. WHICH basis is per market — see
    // `Market::basis_mode`. The USD-M markets stay on the window form and are not touched by
    // the EWMA branch at all; the two mechanisms coexist rather than one replacing the other.
    // Either basis is bounded below, after the branch (v44 V1).
    let mut legacy_history: Option<(crate::types::IndexPriceHistory, usize)> = None;
    let mut ewma_basis: Option<crate::types::PriceBasisEwma> = None;
    let ma_basis = if market.basis_mode == crate::types::BASIS_MODE_EWMA {
        // Sampled HERE — at oracle cadence, against the index being published — rather than on
        // every best-quote change against a historical index. Measuring contemporaneously is
        // what keeps this a basis rather than a lagged mid, and this cadence means a quote has
        // to survive an oracle tick before it can reach the mark at all.
        let mut basis = storage::load_price_basis_ewma(context, market_id)?;
        let hot = storage::load_market_hot(context, market_id)?;
        let mid = crate::math::top_of_book_mid(hot.best_bid, hot.best_ask);
        if mid != 0 {
            if basis.last_sample_ts == 0 {
                // Seed, rather than letting the first sample decay in from a basis of zero.
                basis.basis_scaled = (mid as i128 - index_price as i128)
                    .saturating_mul(crate::math::INDEX_SCALE as i128);
            } else {
                let dt = effective_timestamp.saturating_sub(basis.last_sample_ts);
                basis.basis_scaled =
                    crate::math::step_price_basis(basis.basis_scaled, dt, mid, index_price);
            }
            basis.last_sample_ts = effective_timestamp;
        }
        // De-scaled with its own rounding and bounded (`effective_basis` applies `bound_basis`
        // itself, so the bound below is a no-op on this branch's result).
        let b = crate::math::effective_basis(basis.basis_scaled, index_price);
        ewma_basis = Some(basis);
        b
    } else {
        let window = storage::load_price_basis_window(context, market_id)?;
        let max_index_checkpoints = max_index_price_checkpoints(market.price_update_interval);
        let mut index_history = storage::load_index_price_history(context, market_id)?;
        // Retaining every checkpoint the window ending here reads, whatever the count the CURRENT
        // interval allows (SIDE-1: right after a `priceUpdateInterval` raise that count is below
        // what the finer old cadence left inside the window).
        index_history.push_retaining(prev_index_state, max_index_checkpoints, effective_timestamp);
        // Raw: the average truncates toward zero and is bounded after it (Q3).
        let b = window.moving_average_basis(&index_history, effective_timestamp)?;
        legacy_history = Some((index_history, max_index_checkpoints));
        b
    };
    // v44 V1 (owner decision 2026-12-13): ONE bound for both modes, ±`MAX_BASIS_BPS` of the index
    // this update publishes. It clamps price2's INPUT, not the mark: `contract_price` still votes,
    // but the median lies between price1 and price2, so the mark follows trades only within ±3%.
    let ma_basis = crate::math::bound_basis(i128::from(ma_basis), index_price);
    let index_price_i64 = checked_u64_to_i64(index_price, "index price update: indexPrice")?;
    let price2 = index_price_i64.saturating_add(ma_basis).max(1) as u64;
    debug_assert!(
        price2.abs_diff(index_price) <= crate::math::basis_bound(index_price),
        "price2 {price2} is outside index {index_price} ± the basis bound"
    );
    Ok(MarkInputs { price1, price2, legacy_history, ewma_basis })
}

/// [`write_index_price_update`] for a market whose EFFECTIVE trading status is HALTED — the
/// emergency stop's price freeze (spec §5.1–§5.2, decisions D2/D4). The caller owns the same
/// CONTRACT as for a normal market (authorisation, decoding, the floor and the staleness gate, all
/// exactly as before). Two callers:
/// * an external price ([`write_external_price`], alone or in a batch) — the index bounded and
///   derived as on a normal market (the handover ramp is in `mode`, `Some`, saved with the index);
/// * `updateIndexPriceFromBook` — `index_price` is the STORED index, re-recorded unchanged at the
///   new window (the frozen book derives nothing), and `mode` is `None`: the index-mode state does
///   not change, so it is not rewritten.
///
/// What an accepted push DOES on a halted market:
/// * records the INDEX side — `IndexPriceState` (so `getIndexPrice` follows the feed through the
///   halt), the index-mode state when given, and on the window basis the index checkpoints that
///   basis reads: index-only bookkeeping, kept so the first push after the market resumes
///   measures its basis against the index the feed actually published during the halt. The
///   state's `mark_lag` keeps the frozen MARK's window (`IndexPriceState::mark_ts`, unchanged by
///   this push), so the mark ages through the halt while the index's timestamp advances — owner
///   rule Q10's stale-mark test reads it, for a cross episode after the market resumes;
/// * FORFEITS a running funding epoch, rule D4 ([`forfeit_funding_clock`]): `nextFundingTime := 0`,
///   the accumulator deleted, the settled rate and the cumulative funding index kept. Only the
///   first halted push finds a clock to clear; it is also the first push that observes the halt, so
///   an epoch whose boundary passed during the halt (or in an oracle silence before it) is
///   forfeited too, never settled at the frozen mark. The halted stretch accrues no funding, and
///   the first push after the market resumes starts a fresh epoch (`write_index_price_update`'s
///   "initialize epoch" branch);
/// * emits `MarkPriceUpdated` — the backend's only price stream — carrying the FROZEN mark (not a
///   median), the new index, the last SETTLED rate (no epoch is running to predict), its
///   `estimatedSettlePrice`, `nextFundingTime = 0`, and `price1`/`price2` computed as the normal
///   path computes them, read-only: `price1` off the cleared clock is the index itself, and an EWMA
///   basis is stepped to this window without being stored.
///
/// What it does NOT do: write the mark, sample the premium index, advance the EWMA basis (it
/// samples the book, which the halt freezes), emit `FundingRateComputed`, or run any sweep —
/// trailing peaks, the band expiry, conditional triggers, trailing activations, liquidations. The
/// market's `deferred_work` bit stays as the last normal tick or drain left it, for the first
/// drain or tick after the market resumes.
///
/// Everything above the first write is read-only (validate-then-apply).
#[allow(clippy::too_many_arguments)]
fn apply_halted_index_price_update<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    market: &Market,
    index_price: u64,
    effective_timestamp: u64,
    updater: Address,
    prev_index_state: IndexPriceState,
    mode: Option<&IndexModeState>,
) -> Result<(), PerpError> {
    // The normal path's guard, for the same reason: the basis arithmetic below reads the index.
    if index_price == 0 {
        return Err(crate::errors::perp_invariant_err(
            "index price update: index price must be > 0",
        ));
    }
    // The frozen mark's window, carried over: this push moves the index's time, not the mark's.
    // `effective_timestamp > prev.timestamp >= prev.mark_ts()` (the caller's staleness gate), so
    // the lag is positive.
    let mark_ts = prev_index_state.mark_ts();

    // ── 1. The funding forfeit (D4), decided read-only ───────────────────────
    let funding = storage::load_funding_state(context, market_id)?;
    let acc = storage::load_premium_accumulator(context, market_id)?;
    let clock = forfeit_funding_clock(&funding, &acc);
    // The clock AFTER this push: what `price1` is computed off and what the event publishes.
    let funding = clock.funding.clone().unwrap_or(funding);
    debug_assert_eq!(funding.next_funding_ts, 0, "a halted market runs no funding epoch");

    // ── 2. The median's components, as the normal path computes them ─────────
    // The EWMA basis stepped here is published through `price2` and then dropped: not stored.
    let MarkInputs { price1, price2, legacy_history, ewma_basis: _ } = compute_mark_inputs(
        context,
        market_id,
        market,
        index_price,
        effective_timestamp,
        &funding,
        prev_index_state,
    )?;

    // ── 3. Persist the index side and the forfeit — NOT the mark ─────────────
    // The first write: every decision this update makes is above it.
    let published = IndexPriceState {
        index_price,
        timestamp: effective_timestamp,
        mark_lag: effective_timestamp.saturating_sub(mark_ts),
    };
    storage::save_index_price_state(context, market_id, &published)?;
    if let Some((mut index_history, max_index_checkpoints)) = legacy_history {
        // A checkpoint is the index alone (`IndexPriceHistory` drops the lag).
        index_history.push_retaining(published, max_index_checkpoints, effective_timestamp);
        storage::save_index_price_history(context, market_id, &index_history)?;
    }
    if let Some(mode) = mode {
        storage::save_index_mode_state(context, market_id, mode)?;
    }
    clock.apply(context, market_id)?;

    // ── 4. The one price event, with the frozen mark ─────────────────────────
    let mark_price = market.mark_price;
    let settled_rate = funding.last_funding_rate;
    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::MarkPriceUpdated {
            marketId: market_id,
            markPrice: mark_price,
            indexPrice: index_price,
            fundingRate: settled_rate,
            estimatedSettlePrice: crate::math::calc_estimated_settle_price(
                mark_price,
                settled_rate,
            ),
            nextFundingTime: funding.next_funding_ts,
            price1,
            price2,
            priceWindowTs: effective_timestamp,
            updater,
        }
        .to_log_data(),
    });

    Ok(())
}


/// `setBasisMode(uint64 marketId, uint8 mode)`
pub fn run_set_basis_mode<H: PerpHost>(
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = setBasisModeCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("setBasisMode: invalid calldata"))?;

    require_admin_or_market_manager(caller, context)?;

    if args.mode > crate::types::BASIS_MODE_EWMA {
        return Err(perp_err("setBasisMode: unknown mode"));
    }
    let mut market = storage::load_market(context, args.marketId)?
        .ok_or_else(|| perp_err("setBasisMode: unknown market"))?;
    market.basis_mode = args.mode;
    storage::save_market(context, &market)?;
    Ok(Bytes::new())
}

/// `getIndexMode(uint64 marketId) returns (bool fromBook, uint128 indexScaled, uint64 rampFrom, uint64 rampStartTs)`
pub fn run_get_index_mode<H: PerpHost>(
    input_bytes: &[u8],
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = getIndexModeCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("getIndexMode: invalid calldata"))?;
    let mode = storage::load_index_mode_state(context, args.marketId)?;
    Ok(Bytes::from(getIndexModeCall::abi_encode_returns(
        &getIndexModeReturn {
            fromBook: mode.from_book,
            indexScaled: mode.index_scaled,
            rampFrom: mode.ramp_from,
            rampStartTs: mode.ramp_start_ts,
            basisMode: storage::load_market_ref(context, args.marketId)?
                .map(|m| m.basis_mode)
                .unwrap_or(0),
        },
    )))
}

/// `getPriceStaleness(uint64 marketId) returns (bool stale, uint64 markTimestamp, uint64 maxAge)`
/// (v46 C, spec Q39): [`price_is_stale`] at the current block, the mark's window
/// ([`Market::mark_ts`]) and `STALE_PRICE_INTERVALS × priceUpdateInterval`. A HALTED market is
/// reported by its mark's age (C15), though the account-wide checks exempt it.
pub fn run_get_price_staleness<H: PerpHost>(
    input_bytes: &[u8],
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = getPriceStalenessCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("getPriceStaleness: invalid calldata"))?;
    let market = storage::load_market_ref(context, args.marketId)?
        .ok_or_else(|| perp_err("getPriceStaleness: unknown market"))?;
    Ok(Bytes::from(getPriceStalenessCall::abi_encode_returns(
        &getPriceStalenessReturn {
            stale: price_is_stale(&market, context.timestamp()),
            markTimestamp: market.mark_ts,
            maxAge: stale_price_max_age(&market),
        },
    )))
}

/// `getIndexPrice(uint64 marketId) returns (uint64 indexPrice, uint64 lastTimestamp)`
pub fn run_get_index_price<H: PerpHost>(
    input_bytes: &[u8],
    context: &mut H,
) -> Result<Bytes, PerpError> {
    let args = getIndexPriceCall::abi_decode_validate(input_bytes)
        .map_err(|_| perp_err("getIndexPrice: invalid calldata"))?;
    let state = storage::load_index_price_state(context, args.marketId)?;
    Ok(Bytes::from(getIndexPriceCall::abi_encode_returns(
        &getIndexPriceReturn {
            indexPrice: state.index_price,
            lastTimestamp: state.timestamp,
        },
    )))
}

// ── Oracle math helpers ───────────────────────────────────────────────────────

/// Price1 = index × [1 + (last_funding_rate × time_until_next / funding_interval)]
///
/// Uses FUNDING_RATE_ONE (1e6) as the fixed-point base for the rate.
/// Returns `index` unchanged if funding is not configured or the epoch has passed.
fn compute_price1(index: u64, funding: &FundingState, market: &Market, now: u64) -> u64 {
    if market.funding_interval == 0 || funding.next_funding_ts == 0 {
        return index;
    }
    let time_until = funding.next_funding_ts.saturating_sub(now);
    if time_until == 0 {
        return index;
    }
    // adjustment = rate × time_until / interval  (still in FUNDING_RATE_ONE units)
    let adjustment = (funding.last_funding_rate as i128) * (time_until as i128)
        / (market.funding_interval as i128);
    let total_factor = FUNDING_RATE_ONE as i128 + adjustment;
    let price1 = ((index as i128) * total_factor / FUNDING_RATE_ONE as i128).max(1);
    price1.min(u64::MAX as i128) as u64
}

fn median_u64(a: u64, b: u64, c: u64) -> u64 {
    let mut arr = [a, b, c];
    arr.sort_unstable();
    arr[1]
}

fn align_price_update_timestamp(timestamp: u64, interval: u64) -> u64 {
    if interval == 0 {
        return timestamp;
    }
    timestamp - (timestamp % interval)
}

fn max_index_price_checkpoints(price_update_interval: u64) -> usize {
    let interval = price_update_interval.max(1);
    (crate::types::PRICE_BASIS_WINDOW_SIZE as u64)
        .div_ceil(interval)
        .saturating_add(2) as usize
}

pub(crate) fn record_mid_price_sample_for_best_quote_change<H: PerpHost>(
    context: &mut H,
    market_id: u64,
    best_bid: u64,
    best_ask: u64,
) -> Result<(), PerpError> {
    // v46 B (spec Q33): inside a `modifyOrders(+Signed)`, or while `modifyOrder(+Signed)` moves an
    // order (v47), the change is only NOTED; the call records one sample per market from its final
    // book ([`record_deferred_mid_samples`]), so the transient book between a cancel and a new
    // order, or without the moved one, never reaches the basis window.
    if storage::defer_mid_sample(context, market_id) {
        return Ok(());
    }
    let mid_price = match (best_bid, best_ask) {
        (0, 0) => return Ok(()),
        (0, ask) => ask,
        (bid, 0) => bid,
        (bid, ask) => ((bid as u128 + ask as u128) / 2) as u64,
    };
    let timestamp: u64 = context.timestamp();

    let mut window = storage::load_price_basis_window(context, market_id)?;
    // Skip the (large) re-store when the observation changed nothing — i.e. every best-quote
    // change after the first within a block-second (same block timestamp: one block, or several
    // blocks sharing a second). Avoids appending an unchanged ~hundreds-of-bytes blob to the
    // per-call commitment log and churning the overlay (P4/#17).
    if window.record_observation(timestamp, mid_price) {
        storage::save_price_basis_window(context, market_id, &window)?;
    }
    Ok(())
}

/// The end of a deferred mid-sample scope (v46 B, spec Q33): one sample per noted market, in the
/// given (ascending) order, from the book's FINAL cached best bid / ask — through
/// [`record_mid_price_sample_for_best_quote_change`] itself, so the `(0, 0)` rule and the
/// first-change-per-block-second rule apply unchanged. Call it after the scope is closed
/// (`storage::take_deferred_mid_samples`); a closed scope makes every sample a real one.
pub(crate) fn record_deferred_mid_samples<H: PerpHost>(
    context: &mut H,
    markets: &[u64],
) -> Result<(), PerpError> {
    for &market_id in markets {
        let best_bid = storage::load_best_bid(context, market_id)?;
        let best_ask = storage::load_best_ask(context, market_id)?;
        record_mid_price_sample_for_best_quote_change(context, market_id, best_bid, best_ask)?;
    }
    Ok(())
}
