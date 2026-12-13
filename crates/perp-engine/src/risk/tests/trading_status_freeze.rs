//! Emergency stop, the FROZEN market (`docs/perpdex-emergency-stop-spec.md` §5): what an oracle
//! push, the funding clock, the book-derived index, the drain and the liquidation sweep do on a
//! market whose EFFECTIVE trading status is HALTED — its own status or the global one, every test
//! running both ways — and that a REDUCE-ONLY market runs all of it as a normal one.
//!
//! ```text
//! updateIndexPrice          the index recorded (`getIndexPrice` follows the feed), the mark
//!                           FROZEN, no premium sample, no sweep; MarkPriceUpdated with the frozen
//!                           mark, the new index, the last settled rate, nextFundingTime 0,
//!                           price1/price2 as the normal path computes them
//! funding                   the first halted push forfeits the running epoch (rule D4, as funding
//!                           switched off); the first push after the resume starts a fresh one
//! updateIndexPriceFromBook  the same as updateIndexPrice with the STORED index (no new index
//!                           is derived from the frozen book): recorded at the new window, the
//!                           epoch forfeited, the halted-form MarkPriceUpdated; a market with no
//!                           index yet: success, nothing written
//! drainDeferredWork         false, nothing run, nothing written (pinned with a REAL budget
//!                           overflow in `trading::algo::trailing_spec_tests`)
//! liquidation sweep         does not run; the first push after the resume liquidates
//! ```
//!
//! A cross episode started in ANOTHER market skips a halted leg: `risk::tests::cross_liquidation`'s
//! `halted_leg`.

use super::*;
use crate::interface::IPerpDex::{
    getIndexPriceCall, setGlobalStatusCall, setMarketStatusCall, updateIndexPriceFromBookCall,
    updateMarketCall, FundingRateComputed, Liquidation, MarkPriceUpdated,
};
use crate::types::{
    IndexModeState, PriceBasisEwma, BASIS_MODE_EWMA, BASIS_MODE_WINDOW, TRADING_STATUS_HALTED,
    TRADING_STATUS_NORMAL, TRADING_STATUS_REDUCE_ONLY,
};

/// The funding fixture's `fundingInterval` (four 15 s price windows) and `interestRate` (100 ppm:
/// with a zero premium every epoch settles exactly this rate).
const FUNDING_INTERVAL: u64 = 60;
const INTEREST_RATE: i64 = 100;

// ── helpers ──────────────────────────────────────────────────────────────────────────────────

fn revert_reason(out: &crate::PerpOutput) -> String {
    use alloy_sol_types::SolError as _;
    alloy_sol_types::Revert::abi_decode(&out.bytes)
        .map(|r| r.reason)
        .unwrap_or_else(|_| format!("<not an Error(string)>: {:?}", out.bytes))
}

/// A call through the full shell that must succeed; its logs.
fn ok(ctx: &mut TestCtx, caller: Address, input: &[u8]) -> Vec<primitives::Log> {
    let _ = JournalTr::take_logs(ctx.journal_mut());
    let out = run_perp_dex_call(input, ROLE_GAS, caller, U256::ZERO, false, ctx)
        .expect("a call must succeed or revert cleanly, not hard-fail");
    assert!(!out.reverted, "unexpected revert: {}", revert_reason(&out));
    JournalTr::take_logs(ctx.journal_mut())
}

/// Sets the test market's own status (`global == false`) or the global status, as ADMIN.
fn set_status(ctx: &mut TestCtx, global: bool, status: u8) {
    let input = if global {
        setGlobalStatusCall { status }.abi_encode()
    } else {
        setMarketStatusCall { marketId: MARKET_ID, status }.abi_encode()
    };
    ok(ctx, ADMIN, &input);
}

/// `updateIndexPrice(MARKET_ID, index, ts)` by ADMIN through the shell, the block clock moved up
/// to `ts` first; its logs.
fn push(ctx: &mut TestCtx, index: u64, ts: u64) -> Vec<primitives::Log> {
    advance_block_to(ctx, ts);
    let input =
        updateIndexPriceCall { marketId: MARKET_ID, indexPrice: index, timestamp: ts }.abi_encode();
    ok(ctx, ADMIN, &input)
}

/// The one `MarkPriceUpdated` of a push.
fn mark_event(logs: &[primitives::Log]) -> MarkPriceUpdated {
    let mut evs = decode_events::<MarkPriceUpdated>(logs);
    assert_eq!(evs.len(), 1, "exactly one price event per accepted push");
    evs.remove(0)
}

fn mark(ctx: &mut TestCtx) -> u64 {
    storage::load_mark_price(ctx, MARKET_ID).unwrap()
}

fn index_state(ctx: &mut TestCtx) -> (u64, u64) {
    let s = storage::load_index_price_state(ctx, MARKET_ID).unwrap();
    (s.index_price, s.timestamp)
}

fn writes(ctx: &mut TestCtx) -> u64 {
    JournalTr::perp_write_count(ctx.journal_mut())
}

/// The market with funding ON ([`FUNDING_INTERVAL`], [`INTEREST_RATE`]) and six pushes at the $100
/// mark, 15 … 90: the first epoch (15–75) settles at 75 — rate 100, cumulative index
/// `$100.00 × 100 = 1_000_000`, next boundary 135 — and the second has two samples (75, 90).
fn funding_fixture() -> TestCtx {
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    let mut m = storage::load_market(&mut ctx, MARKET_ID).unwrap().unwrap();
    m.funding_interval = FUNDING_INTERVAL;
    m.interest_rate = INTEREST_RATE;
    storage::save_market(&mut ctx, &m).unwrap();
    for ts in [15, 30, 45, 60, 75, 90] {
        push(&mut ctx, ENTRY_PRICE, ts);
    }
    let f = storage::load_funding_state(&mut ctx, MARKET_ID).unwrap();
    assert_eq!(
        (f.last_funding_rate, f.cumulative_funding_index, f.next_funding_ts),
        (INTEREST_RATE, 1_000_000, 135)
    );
    let acc = storage::load_premium_accumulator(&mut ctx, MARKET_ID).unwrap();
    assert_eq!((acc.epoch_start_ts, acc.sample_count, acc.last_sample_ts), (75, 2, 90));
    ctx
}

// ── the price freeze ─────────────────────────────────────────────────────────────────────────

/// **A halted push records the index and publishes the FROZEN mark.** The market ticks once at
/// $100, is halted, and the feed pushes $120: `getIndexPrice` shows $120 at the new window, the
/// mark stays $100 — not the median, which is $120 here (index, basis 0, no trade) — the `Market`
/// blob is untouched, and the one `MarkPriceUpdated` carries the frozen mark, the new index, the
/// last settled rate (0: funding is off), its settle price, `nextFundingTime = 0` and the
/// components as computed. A stale window is still the silent no-op.
#[test]
fn a_halted_push_records_the_index_and_publishes_the_frozen_mark() {
    for global in [false, true] {
        let mut ctx = make_ctx();
        setup_market(&mut ctx);
        push(&mut ctx, ENTRY_PRICE, 15);
        set_status(&mut ctx, global, TRADING_STATUS_HALTED);
        let market_before = storage::load_market(&mut ctx, MARKET_ID).unwrap().unwrap();

        let logs = push(&mut ctx, 12_000, 30);
        assert_eq!(logs.len(), 1, "[global {global}] the price event and nothing else");
        let e = mark_event(&logs);
        assert_eq!((e.marketId, e.markPrice, e.indexPrice), (MARKET_ID, ENTRY_PRICE, 12_000));
        assert_eq!((e.fundingRate, e.estimatedSettlePrice, e.nextFundingTime), (0, ENTRY_PRICE, 0));
        assert_eq!((e.price1, e.price2, e.priceWindowTs, e.updater), (12_000, 12_000, 30, ADMIN));
        assert_eq!(mark(&mut ctx), ENTRY_PRICE, "[global {global}] the mark is frozen");
        assert_eq!(
            storage::load_market(&mut ctx, MARKET_ID).unwrap().unwrap(),
            market_before,
            "[global {global}] the Market blob (mark, deferred bit, funding mirror) is untouched"
        );
        let input = getIndexPriceCall { marketId: MARKET_ID }.abi_encode();
        let out = run_get_index_price(&input, &mut ctx).unwrap();
        let r = getIndexPriceCall::abi_decode_returns(&out).unwrap();
        assert_eq!((r.indexPrice, r.lastTimestamp), (12_000, 30), "[global {global}]");

        // The staleness gate is unchanged: a window not newer than the stored one is ignored.
        let w0 = writes(&mut ctx);
        assert!(push(&mut ctx, 13_000, 44).is_empty(), "[global {global}] stale: no event");
        assert_eq!((writes(&mut ctx), index_state(&mut ctx)), (w0, (12_000, 30)));
    }
}

/// MAKER's two-sided book in [`basis_twin`]: bid $99.50 / ask $102.50, mid $101.00 — a basis
/// inside the ±3% bound.
const NEAR_BOOK: (u64, u64) = (9_950, 10_250);

/// One fixture per twin: market 1 on `basis_mode`, a first tick at $100 (15), MAKER's two-sided
/// `book` (bid, ask), quoted at block time 20, and a second tick at $100.50 (30), which samples
/// that book on either basis.
fn basis_twin(basis_mode: u8, book: (u64, u64)) -> TestCtx {
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    let mut m = storage::load_market(&mut ctx, MARKET_ID).unwrap().unwrap();
    m.basis_mode = basis_mode;
    storage::save_market(&mut ctx, &m).unwrap();
    push(&mut ctx, ENTRY_PRICE, 15);
    advance_block_to(&mut ctx, 20);
    place_maker_order(&mut ctx, 0, book.0, 1);
    place_maker_order(&mut ctx, 1, book.1, 1);
    push(&mut ctx, 10_050, 30);
    ctx
}

/// **`price1` / `price2` are computed as the normal path computes them** — read-only on a halted
/// market. Two identical markets, on each basis, one halted: the same push ($100.20 at 45)
/// publishes the same `price1`, `price2`, index and window on both, and leaves the same INDEX-side
/// state (index, mode, the window basis's index checkpoints); only the mark differs (frozen vs.
/// the median). The book basis is real (`price2 != index`), and on the EWMA basis the halted twin
/// keeps its stored basis — stepped for the event, not stored — while the live one advances it.
#[test]
fn a_halted_push_computes_price1_and_price2_as_the_normal_path_does() {
    for basis_mode in [BASIS_MODE_WINDOW, BASIS_MODE_EWMA] {
        for global in [false, true] {
            let case = format!("basis {basis_mode}, global {global}");
            let mut live = basis_twin(basis_mode, NEAR_BOOK);
            let mut halted = basis_twin(basis_mode, NEAR_BOOK);
            set_status(&mut halted, global, TRADING_STATUS_HALTED);
            let frozen = mark(&mut halted);
            let ewma_before = storage::load_price_basis_ewma(&mut halted, MARKET_ID).unwrap();

            let a = mark_event(&push(&mut live, 10_020, 45));
            let b = mark_event(&push(&mut halted, 10_020, 45));
            assert_ne!(a.price2, 10_020, "[{case}] the scene has a book basis");
            assert_eq!(
                (b.price1, b.price2, b.indexPrice, b.priceWindowTs),
                (a.price1, a.price2, a.indexPrice, a.priceWindowTs),
                "[{case}] the components are the normal path's"
            );
            assert_eq!(b.markPrice, frozen, "[{case}]");
            assert_eq!(mark(&mut halted), frozen, "[{case}]");
            assert_eq!(mark(&mut live), a.markPrice, "[{case}] the live twin moves its mark");

            // The index side is recorded identically.
            assert_eq!(index_state(&mut halted), index_state(&mut live), "[{case}]");
            let mode = |c: &mut TestCtx| -> IndexModeState {
                storage::load_index_mode_state(c, MARKET_ID).unwrap()
            };
            assert_eq!(mode(&mut halted), mode(&mut live), "[{case}]");
            let history = |c: &mut TestCtx| {
                format!("{:?}", storage::load_index_price_history(c, MARKET_ID).unwrap())
            };
            assert_eq!(history(&mut halted), history(&mut live), "[{case}] index checkpoints");

            // The EWMA basis samples the (frozen) book: published, not stored.
            let ewma = |c: &mut TestCtx| -> PriceBasisEwma {
                storage::load_price_basis_ewma(c, MARKET_ID).unwrap()
            };
            assert_eq!(ewma(&mut halted), ewma_before, "[{case}] the halted basis is not stored");
            if basis_mode == BASIS_MODE_EWMA {
                assert_ne!(ewma(&mut live), ewma_before, "[{case}] the live basis advanced");
            }
        }
    }
}

/// **The halted push publishes the BOUNDED price2, as the live one does** (v44 V1, spec §5.1,
/// §7.2 V1 item 4). The twins above with MAKER's book more than 3% away — bid $105 / ask $107, mid
/// $106: against the push at 45's index of $100.20 the window averages a basis of 475 and the EWMA
/// one of ≈553, both past the bound ⌊10_020 · 3%⌋ = 300. On either basis, halted or not, the
/// event's `price2` is index + 300 = 10_320; only the mark differs (frozen vs. the median, which
/// is the index here: no trade).
#[test]
fn a_halted_push_publishes_the_bounded_price2_as_the_live_one_does() {
    const FAR_BOOK: (u64, u64) = (10_500, 10_700);
    assert_eq!(crate::math::basis_bound(10_020), 300);
    for basis_mode in [BASIS_MODE_WINDOW, BASIS_MODE_EWMA] {
        for global in [false, true] {
            let case = format!("basis {basis_mode}, global {global}");
            let mut live = basis_twin(basis_mode, FAR_BOOK);
            let mut halted = basis_twin(basis_mode, FAR_BOOK);
            set_status(&mut halted, global, TRADING_STATUS_HALTED);
            let frozen = mark(&mut halted);

            let a = mark_event(&push(&mut live, 10_020, 45));
            let b = mark_event(&push(&mut halted, 10_020, 45));
            assert_eq!((a.indexPrice, a.price1, a.price2), (10_020, 10_020, 10_320), "[{case}]");
            assert_eq!((b.indexPrice, b.price1, b.price2), (10_020, 10_020, 10_320), "[{case}]");
            assert_eq!(a.markPrice, 10_020, "[{case}] the live median: no trade, the index");
            assert_eq!(b.markPrice, frozen, "[{case}] the halted mark stays frozen");
        }
    }
}

// ── the funding freeze ───────────────────────────────────────────────────────────────────────

/// **The first halted push FORFEITS the running epoch, exactly as switching funding off does
/// (rule D4); the first push after the resume starts a fresh one.**
///
/// The fixture's second epoch (75–135) holds two samples when the market is halted. The push at 105
/// clears the clock — `nextFundingTime` 0, the accumulator deleted, the settled rate (100) and the
/// cumulative index (1_000_000) kept, no `FundingRateComputed` — leaving exactly the state a twin
/// reaches through `updateMarket(fundingInterval = 0)`. Its event publishes the settled rate, the
/// settle price off the frozen mark and `nextFundingTime = 0`, with `price1` the index (no epoch
/// left to carry a funding basis). Later halted pushes — one past the forfeited boundary (135)
/// included — write no funding state and settle nothing. Resumed, the push at 165 starts an epoch
/// at its own window (boundary 225, one sample) without settling anything; that epoch settles at
/// 225 over its four slots (165–210) alone: the halted stretch was never sampled.
#[test]
fn the_first_halted_push_forfeits_the_epoch_and_the_resume_starts_a_fresh_one() {
    for global in [false, true] {
        let mut ctx = funding_fixture();
        set_status(&mut ctx, global, TRADING_STATUS_HALTED);

        let logs = push(&mut ctx, 10_100, 105);
        assert!(decode_events::<FundingRateComputed>(&logs).is_empty(), "[global {global}]");
        let e = mark_event(&logs);
        assert_eq!((e.markPrice, e.indexPrice), (ENTRY_PRICE, 10_100), "[global {global}]");
        assert_eq!(
            (e.fundingRate, e.estimatedSettlePrice, e.nextFundingTime),
            // $100.00 / (1 + 0.01 %), floored.
            (INTEREST_RATE, 9_999, 0),
            "[global {global}] the settled rate, its settle price, no epoch"
        );
        assert_eq!(e.price1, 10_100, "[global {global}] price1 off the cleared clock");
        let funding = storage::load_funding_state(&mut ctx, MARKET_ID).unwrap();
        assert_eq!(
            (funding.last_funding_rate, funding.cumulative_funding_index, funding.next_funding_ts),
            (INTEREST_RATE, 1_000_000, 0),
            "[global {global}] rate and index kept, clock cleared"
        );
        let acc = storage::load_premium_accumulator(&mut ctx, MARKET_ID).unwrap();
        assert_eq!(acc, PremiumIndexAccumulator::default(), "[global {global}] deleted");
        let m = storage::load_market(&mut ctx, MARKET_ID).unwrap().unwrap();
        assert_eq!(m.cumulative_funding_index, 1_000_000, "[global {global}] the mirror is kept");

        // Exactly rule D4: the twin that switches funding off lands on the same clock.
        let mut twin = funding_fixture();
        let off = updateMarketCall {
            marketId: MARKET_ID,
            tickSize: m.tick_size,
            stepSize: m.step_size,
            minQuantity: m.min_quantity,
            maxQuantity: m.max_quantity,
            maxPrice: m.max_price,
            priceUpdateInterval: m.price_update_interval,
            fundingInterval: 0,
            interestRate: m.interest_rate,
            liquidationFeeRateBps: m.liquidation_fee_rate_bps,
            priceBandBps: m.price_band_bps,
        };
        ok(&mut twin, ADMIN, &off.abi_encode());
        assert_eq!(storage::load_funding_state(&mut twin, MARKET_ID).unwrap(), funding);
        assert_eq!(storage::load_premium_accumulator(&mut twin, MARKET_ID).unwrap(), acc);

        // Further halted pushes, past the forfeited boundary included: nothing settles, nothing
        // of the funding clock is rewritten.
        for ts in [120, 135, 150] {
            let logs = push(&mut ctx, 10_100, ts);
            assert!(decode_events::<FundingRateComputed>(&logs).is_empty(), "[global {global}]");
            assert_eq!(mark_event(&logs).nextFundingTime, 0);
            assert_eq!(storage::load_funding_state(&mut ctx, MARKET_ID).unwrap(), funding);
            assert_eq!(storage::load_premium_accumulator(&mut ctx, MARKET_ID).unwrap(), acc);
        }

        // Resumed: a fresh epoch at the first push.
        set_status(&mut ctx, global, TRADING_STATUS_NORMAL);
        let logs = push(&mut ctx, ENTRY_PRICE, 165);
        assert!(decode_events::<FundingRateComputed>(&logs).is_empty(), "[global {global}]");
        let e = mark_event(&logs);
        assert_eq!(
            (e.markPrice, e.nextFundingTime, e.fundingRate),
            (ENTRY_PRICE, 225, INTEREST_RATE)
        );
        let acc = storage::load_premium_accumulator(&mut ctx, MARKET_ID).unwrap();
        assert_eq!((acc.epoch_start_ts, acc.sample_count, acc.last_sample_ts), (165, 1, 165));
        let f = storage::load_funding_state(&mut ctx, MARKET_ID).unwrap();
        assert_eq!(
            (f.last_funding_rate, f.cumulative_funding_index, f.next_funding_ts),
            (INTEREST_RATE, 1_000_000, 225)
        );
        for ts in [180, 195, 210] {
            push(&mut ctx, ENTRY_PRICE, ts);
        }
        let logs = push(&mut ctx, ENTRY_PRICE, 225);
        let settled = decode_events::<FundingRateComputed>(&logs);
        assert_eq!(settled.len(), 1, "[global {global}]");
        assert_eq!((settled[0].fundingRate, settled[0].sampleCount), (INTEREST_RATE, 4));
        let f = storage::load_funding_state(&mut ctx, MARKET_ID).unwrap();
        assert_eq!((f.cumulative_funding_index, f.next_funding_ts), (2_000_000, 285));
    }
}

/// **A reduce-only market keeps its funding clock running** (and its mark moving): the same push
/// that forfeits the epoch on a halted market samples it here.
#[test]
fn a_reduce_only_push_runs_the_funding_epoch_as_normal() {
    for global in [false, true] {
        let mut ctx = funding_fixture();
        set_status(&mut ctx, global, TRADING_STATUS_REDUCE_ONLY);
        let e = mark_event(&push(&mut ctx, 10_100, 105));
        assert_eq!((e.markPrice, e.nextFundingTime), (10_100, 135), "[global {global}]");
        assert_eq!(mark(&mut ctx), 10_100);
        let acc = storage::load_premium_accumulator(&mut ctx, MARKET_ID).unwrap();
        assert_eq!((acc.epoch_start_ts, acc.sample_count, acc.last_sample_ts), (75, 3, 105));
    }
}

// ── the book-derived index ───────────────────────────────────────────────────────────────────

/// `updateIndexPriceFromBook(MARKET_ID)` by ADMIN through the shell at block time `at`; its logs.
fn book_push(ctx: &mut TestCtx, at: u64) -> Vec<primitives::Log> {
    advance_block_to(ctx, at);
    ok(ctx, ADMIN, &updateIndexPriceFromBookCall { marketId: MARKET_ID }.abi_encode())
}

/// **`updateIndexPriceFromBook` on a halted market is the external feed's halted push with the
/// STORED index** (spec §4: one row for both selectors — "succeeds, records only the index"): the
/// index re-recorded unchanged at the new window, the mark frozen, one `MarkPriceUpdated` with the
/// frozen mark — the very state and event an `updateIndexPrice` of that index gives (its twin
/// below). No new index is derived from the frozen book (MAKER's bid sits far above the index
/// here, so a normal book push WOULD move it), the index-mode state is neither stepped nor
/// rewritten, and the mark's window stays where the last normal push left it (`mark_ts`). The
/// same window gating as the external halted push: a stale window is the silent no-op. A market
/// with no index yet is a SILENT success when halted — the refusal a normal market gets would
/// break a feeder alternating the two selectors. Authorisation still applies.
#[test]
fn update_index_price_from_book_on_a_halted_market_records_the_stored_index() {
    for global in [false, true] {
        let mut ctx = make_ctx();
        setup_market(&mut ctx);
        let input = updateIndexPriceFromBookCall { marketId: MARKET_ID }.abi_encode();
        advance_block_to(&mut ctx, 15);
        let out = run_perp_dex_call(&input, ROLE_GAS, ADMIN, U256::ZERO, false, &mut ctx).unwrap();
        assert!(out.reverted, "[global {global}] a normal market with no index refuses");
        assert_eq!(revert_reason(&out), "updateIndexPriceFromBook: market has no index price yet");

        // A silent success: no write, no log, nothing moved.
        let silent = |ctx: &mut TestCtx, at: &str| {
            let _ = JournalTr::take_logs(ctx.journal_mut());
            let w0 = writes(ctx);
            let before = (
                index_state(ctx),
                storage::load_index_mode_state(ctx, MARKET_ID).unwrap(),
                storage::load_market(ctx, MARKET_ID).unwrap().unwrap(),
            );
            let out = run_perp_dex_call(&input, ROLE_GAS, ADMIN, U256::ZERO, false, ctx).unwrap();
            assert!(!out.reverted, "[global {global}, {at}] {}", revert_reason(&out));
            assert_eq!(writes(ctx), w0, "[global {global}, {at}] wrote");
            assert!(JournalTr::take_logs(ctx.journal_mut()).is_empty(), "[global {global}, {at}]");
            let after = (
                index_state(ctx),
                storage::load_index_mode_state(ctx, MARKET_ID).unwrap(),
                storage::load_market(ctx, MARKET_ID).unwrap().unwrap(),
            );
            assert_eq!(after, before, "[global {global}, {at}]");
        };
        set_status(&mut ctx, global, TRADING_STATUS_HALTED);
        silent(&mut ctx, "no index yet");
        set_status(&mut ctx, global, TRADING_STATUS_NORMAL);

        // A normal tick at $100 (window 30) sets the mark's window; MAKER's bid at $105 then sits
        // above the index, so the book would pull a normal book push up.
        push(&mut ctx, ENTRY_PRICE, 30);
        advance_block_to(&mut ctx, 35);
        place_maker_order(&mut ctx, 0, 10_500, 1);
        set_status(&mut ctx, global, TRADING_STATUS_HALTED);
        let mut twin = ctx.clone();
        let frozen = mark(&mut ctx);
        let mode_before = storage::load_index_mode_state(&mut ctx, MARKET_ID).unwrap();
        let market_before = storage::load_market(&mut ctx, MARKET_ID).unwrap().unwrap();

        let logs = book_push(&mut ctx, 60);
        assert_eq!(logs.len(), 1, "[global {global}] the price event and nothing else");
        let e = mark_event(&logs);
        assert_eq!(
            (e.markPrice, e.indexPrice, e.nextFundingTime, e.priceWindowTs, e.updater),
            (frozen, ENTRY_PRICE, 0, 60, ADMIN),
            "[global {global}] the frozen mark, the STORED index, at the new window"
        );
        let s = storage::load_index_price_state(&mut ctx, MARKET_ID).unwrap();
        assert_eq!((s.index_price, s.timestamp, s.mark_ts()), (ENTRY_PRICE, 60, 30));
        assert_eq!(storage::load_index_mode_state(&mut ctx, MARKET_ID).unwrap(), mode_before);
        assert_eq!(
            storage::load_market(&mut ctx, MARKET_ID).unwrap().unwrap(),
            market_before,
            "[global {global}] the Market blob (the mark) is untouched"
        );

        // The twin: the external feed's halted push of that same index, at the same window.
        let t = mark_event(&push(&mut twin, ENTRY_PRICE, 60));
        let fields = |e: &MarkPriceUpdated| {
            (
                (e.marketId, e.markPrice, e.indexPrice, e.fundingRate, e.estimatedSettlePrice),
                (e.nextFundingTime, e.price1, e.price2, e.priceWindowTs, e.updater),
            )
        };
        assert_eq!(fields(&t), fields(&e), "[global {global}] the same event");
        let t = storage::load_index_price_state(&mut twin, MARKET_ID).unwrap();
        assert_eq!(format!("{t:?}"), format!("{s:?}"), "[global {global}] the index state");
        assert_eq!(
            format!("{:?}", storage::load_index_price_history(&mut twin, MARKET_ID).unwrap()),
            format!("{:?}", storage::load_index_price_history(&mut ctx, MARKET_ID).unwrap()),
            "[global {global}] the index checkpoints"
        );
        assert_eq!(
            storage::load_funding_state(&mut twin, MARKET_ID).unwrap(),
            storage::load_funding_state(&mut ctx, MARKET_ID).unwrap()
        );

        // The staleness gate is the external halted push's: the same window again does nothing.
        silent(&mut ctx, "a stale window");

        let out = run_perp_dex_call(&input, ROLE_GAS, KEEPER, U256::ZERO, false, &mut ctx).unwrap();
        assert!(out.reverted, "[global {global}] an unauthorised caller is still refused");
        assert!(revert_reason(&out).starts_with("not authorised"), "{}", revert_reason(&out));

        // Resumed: the first book push derives from the book again (the index moves up).
        set_status(&mut ctx, global, TRADING_STATUS_NORMAL);
        let e = mark_event(&book_push(&mut ctx, 75));
        assert!(e.indexPrice > ENTRY_PRICE, "[global {global}] {}", e.indexPrice);
        assert_eq!(storage::load_index_price_state(&mut ctx, MARKET_ID).unwrap().mark_ts(), 75);
    }
}

/// **A halt seen ONLY through `updateIndexPriceFromBook` forfeits the funding epoch too** — a
/// US-equity closed session is fed by the book selector alone. The fixture's second epoch (75–135)
/// holds two samples when the market is halted; book pushes at 105 … 150 carry it past its
/// boundary (135) and the first one forfeits it (rule D4: `nextFundingTime` 0, the accumulator
/// deleted, rate and cumulative index kept) — no `FundingRateComputed`, ever, for the interrupted
/// epoch. Resumed, the first push at 165 — from either selector — settles NOTHING (it used to
/// forward-fill the halted slots and settle a whole epoch across the halt, §5.2), leaves the
/// cumulative funding index unchanged and starts a fresh epoch at its own window.
#[test]
fn a_halt_seen_only_by_book_pushes_forfeits_the_epoch_and_settles_nothing_across_it() {
    for first_after in ["updateIndexPrice", "updateIndexPriceFromBook"] {
        for global in [false, true] {
            let case = format!("global {global}, resumed by {first_after}");
            let mut ctx = funding_fixture();
            set_status(&mut ctx, global, TRADING_STATUS_HALTED);

            let logs = book_push(&mut ctx, 105);
            assert!(decode_events::<FundingRateComputed>(&logs).is_empty(), "[{case}]");
            let e = mark_event(&logs);
            assert_eq!(
                (e.markPrice, e.indexPrice, e.fundingRate, e.nextFundingTime),
                (ENTRY_PRICE, ENTRY_PRICE, INTEREST_RATE, 0),
                "[{case}] the halted form"
            );
            let forfeited = storage::load_funding_state(&mut ctx, MARKET_ID).unwrap();
            assert_eq!(
                (
                    forfeited.last_funding_rate,
                    forfeited.cumulative_funding_index,
                    forfeited.next_funding_ts
                ),
                (INTEREST_RATE, 1_000_000, 0),
                "[{case}] D4: rate and index kept, clock cleared"
            );
            assert_eq!(
                storage::load_premium_accumulator(&mut ctx, MARKET_ID).unwrap(),
                PremiumIndexAccumulator::default(),
                "[{case}] the accumulator deleted"
            );
            // Past the forfeited boundary: nothing settles, the clock stays clear.
            for ts in [120, 135, 150] {
                let logs = book_push(&mut ctx, ts);
                assert!(decode_events::<FundingRateComputed>(&logs).is_empty(), "[{case}] {ts}");
                assert_eq!(mark_event(&logs).nextFundingTime, 0, "[{case}] {ts}");
                assert_eq!(storage::load_funding_state(&mut ctx, MARKET_ID).unwrap(), forfeited);
            }
            assert_eq!(index_state(&mut ctx), (ENTRY_PRICE, 150), "[{case}] the stored index");

            set_status(&mut ctx, global, TRADING_STATUS_NORMAL);
            let logs = if first_after == "updateIndexPrice" {
                push(&mut ctx, ENTRY_PRICE, 165)
            } else {
                book_push(&mut ctx, 165)
            };
            assert!(
                decode_events::<FundingRateComputed>(&logs).is_empty(),
                "[{case}] the interrupted epoch was settled across the halt"
            );
            let e = mark_event(&logs);
            assert_eq!((e.markPrice, e.nextFundingTime), (ENTRY_PRICE, 225), "[{case}]");
            let f = storage::load_funding_state(&mut ctx, MARKET_ID).unwrap();
            assert_eq!(
                (f.last_funding_rate, f.cumulative_funding_index, f.next_funding_ts),
                (INTEREST_RATE, 1_000_000, 225),
                "[{case}] the cumulative funding index is unchanged; a fresh epoch runs"
            );
            let acc = storage::load_premium_accumulator(&mut ctx, MARKET_ID).unwrap();
            assert_eq!(
                (acc.epoch_start_ts, acc.sample_count, acc.last_sample_ts),
                (165, 1, 165),
                "[{case}] the fresh epoch starts at the resume"
            );
        }
    }
}

// ── the liquidation freeze ───────────────────────────────────────────────────────────────────

/// ALICE: a 5x long of 10 entered at $118 — position equity `$200 + $1,000 − $1,180 = $20` at the
/// $100 mark, under its $166.67 maintenance — and WHALE's short to ADL the residual against.
fn underwater_alice(ctx: &mut TestCtx) {
    save_position(ctx, QTY, -1_180_000_000);
    seed_absorbing_short(ctx, 1);
}

/// **No liquidation while halted; the first push after the resume liquidates.** ALICE is under
/// maintenance at the $100 mark before any tick. Halted, pushes at $100 and then $80 record their
/// index and liquidate nothing — the sweep does not run, the mark stays $100 — and the drain
/// does nothing. Resumed, the next push ($100) runs the sweep and ALICE is liquidated.
#[test]
fn a_halted_market_liquidates_nothing_until_its_first_push_after_the_resume() {
    for global in [false, true] {
        let mut ctx = make_ctx();
        setup_market(&mut ctx);
        underwater_alice(&mut ctx);
        set_status(&mut ctx, global, TRADING_STATUS_HALTED);

        for (index, ts) in [(ENTRY_PRICE, 15), (8_000, 30)] {
            let logs = push(&mut ctx, index, ts);
            assert!(decode_events::<Liquidation>(&logs).is_empty(), "[global {global}] {index}");
            assert_eq!(position(&mut ctx, ALICE).amount, QTY, "[global {global}] {index}");
            assert_eq!(mark(&mut ctx), ENTRY_PRICE, "[global {global}] {index}");
        }
        let drain = drainDeferredWorkCall { marketId: MARKET_ID }.abi_encode();
        assert!(ok(&mut ctx, KEEPER, &drain).is_empty(), "[global {global}]");
        assert_eq!(position(&mut ctx, ALICE).amount, QTY);

        set_status(&mut ctx, global, TRADING_STATUS_NORMAL);
        let logs = push(&mut ctx, ENTRY_PRICE, 45);
        let liq = decode_events::<Liquidation>(&logs);
        assert_eq!(liq.len(), 1, "[global {global}] the first push after the resume");
        assert_eq!((liq[0].user, liq[0].markPrice), (ALICE, ENTRY_PRICE));
        assert_eq!(position(&mut ctx, ALICE).amount, 0, "[global {global}]");
    }
}

/// **A reduce-only market liquidates as a normal one**: the first push runs the sweep.
#[test]
fn a_reduce_only_market_liquidates_on_its_push() {
    for global in [false, true] {
        let mut ctx = make_ctx();
        setup_market(&mut ctx);
        underwater_alice(&mut ctx);
        set_status(&mut ctx, global, TRADING_STATUS_REDUCE_ONLY);
        let logs = push(&mut ctx, ENTRY_PRICE, 15);
        assert_eq!(decode_events::<Liquidation>(&logs).len(), 1, "[global {global}]");
        assert_eq!(position(&mut ctx, ALICE).amount, 0, "[global {global}]");
    }
}

/// **The drain on a halted market returns `false`, runs nothing and writes nothing — the bit set
/// before the halt included — and the first drain after the resume does the work.** The
/// `deferred_work` bit and a mark under ALICE's maintenance are written directly here, the state an
/// interrupted sweep leaves (a REAL budget overflow held across a halt is pinned in the trailing
/// spec suite, `a_halt_holds_a_budget_overflow_until_the_market_resumes`).
#[test]
fn the_drain_of_a_halted_market_is_false_and_writes_nothing_even_with_work_pending() {
    for global in [false, true] {
        let mut ctx = make_ctx();
        setup_market(&mut ctx);
        save_position(&mut ctx, QTY, -ENTRY_VALUE);
        seed_absorbing_short(&mut ctx, 1);
        push(&mut ctx, ENTRY_PRICE, 15);
        // Fixture: the mark ALICE is liquidatable at, and the bit an interrupted sweep sets.
        storage::save_mark_price(&mut ctx, MARKET_ID, 8_500).unwrap();
        storage::save_deferred_work(&mut ctx, MARKET_ID, true).unwrap();
        set_status(&mut ctx, global, TRADING_STATUS_HALTED);

        let input = drainDeferredWorkCall { marketId: MARKET_ID }.abi_encode();
        let w0 = writes(&mut ctx);
        let _ = JournalTr::take_logs(ctx.journal_mut());
        let out = run_perp_dex_call(&input, ROLE_GAS, KEEPER, U256::ZERO, false, &mut ctx).unwrap();
        assert!(!out.reverted, "{}", revert_reason(&out));
        let more = drainDeferredWorkCall::abi_decode_returns(&out.bytes).unwrap();
        assert!(!more, "[global {global}]");
        assert_eq!(writes(&mut ctx), w0, "[global {global}] the halted drain wrote");
        assert!(JournalTr::take_logs(ctx.journal_mut()).is_empty(), "[global {global}]");
        assert_eq!(position(&mut ctx, ALICE).amount, QTY);
        let m = storage::load_market(&mut ctx, MARKET_ID).unwrap().unwrap();
        assert_eq!(m.deferred_work, 1, "[global {global}] the bit waits for the resume");

        // A halted push neither runs the pending work nor touches the bit.
        let logs = push(&mut ctx, 8_000, 30);
        assert!(decode_events::<Liquidation>(&logs).is_empty(), "[global {global}]");
        let m = storage::load_market(&mut ctx, MARKET_ID).unwrap().unwrap();
        assert_eq!((m.deferred_work, m.mark_price), (1, 8_500), "[global {global}]");

        set_status(&mut ctx, global, TRADING_STATUS_NORMAL);
        let out = run_perp_dex_call(&input, ROLE_GAS, KEEPER, U256::ZERO, false, &mut ctx).unwrap();
        assert!(!out.reverted, "{}", revert_reason(&out));
        let logs = JournalTr::take_logs(ctx.journal_mut());
        assert!(!drainDeferredWorkCall::abi_decode_returns(&out.bytes).unwrap());
        let liq = decode_events::<Liquidation>(&logs);
        assert_eq!(liq.len(), 1, "[global {global}] the resumed drain liquidates");
        assert_eq!((liq[0].user, liq[0].markPrice), (ALICE, 8_500));
        assert_eq!(position(&mut ctx, ALICE).amount, 0);
        assert_eq!(storage::load_market(&mut ctx, MARKET_ID).unwrap().unwrap().deferred_work, 0);
    }
}
