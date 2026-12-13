//! v44 V1 — the WINDOW basis bound (`docs/perpdex-v44-spec.md` §2.1 Q1–Q5, §5.1, §6.1, §7.2 V1;
//! owner decision 2026-12-13 「同意，默认算法不换」).
//!
//! The 30-second window basis that feeds price2 is clamped to ±`MAX_BASIS_BPS` (300 = 3%) of the
//! index the push PUBLISHES, the bound the EWMA basis already had — one clamp site in
//! `compute_mark_inputs`, after the mode branch:
//!
//! ```text
//! price2 = index + clamp(basis, ±⌊index · 300 / 10_000⌋)        (either basis mode)
//! mark   = median(price1, price2, contract price), floored to tickSize
//! ```
//!
//! The median lies between price1 and price2, so a far book AND a far trade together hold the mark
//! at the bound, and the premium sample at ±30_000 ppm. The window samples themselves stay raw.
//! The halted path publishes the same bounded price2 (`trading_status_freeze`'s far-book twin).
//!
//! Every push here is the ORACLE's, through the full shell.

use super::*;
use crate::interface::IPerpDex::{updateIndexPriceFromBookCall, Liquidation, MarkPriceUpdated};
use crate::math::basis_bound;
use crate::types::{BASIS_MODE_EWMA, BASIS_MODE_WINDOW};

/// The widest valid band (v44 V2a's `MAX_PRICE_BAND_BPS`, ±50%): every book and trade below rests
/// or fills inside it, and the band GC expires nothing.
const WIDE_BAND_BPS: u32 = 5_000;

/// The index every scene starts at: $100.00, bound ⌊10_000 · 3%⌋ = 300.
const INDEX: u64 = ENTRY_PRICE;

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

/// The one `MarkPriceUpdated` of an accepted push; no liquidation in any scene here.
fn mark_event(logs: &[primitives::Log]) -> MarkPriceUpdated {
    assert!(decode_events::<Liquidation>(logs).is_empty(), "no scene here liquidates");
    let mut evs = decode_events::<MarkPriceUpdated>(logs);
    assert_eq!(evs.len(), 1, "exactly one price event per accepted push");
    evs.remove(0)
}

/// `updateIndexPrice(MARKET_ID, index, ts)` by the ORACLE, the block clock moved up to `ts` first.
fn push(ctx: &mut TestCtx, index: u64, ts: u64) -> MarkPriceUpdated {
    advance_block_to(ctx, ts);
    let input =
        updateIndexPriceCall { marketId: MARKET_ID, indexPrice: index, timestamp: ts }.abi_encode();
    mark_event(&ok(ctx, ORACLE, &input))
}

/// `updateIndexPriceFromBook(MARKET_ID)` by the ORACLE at block time `ts`.
fn push_from_book(ctx: &mut TestCtx, ts: u64) -> MarkPriceUpdated {
    advance_block_to(ctx, ts);
    let input = updateIndexPriceFromBookCall { marketId: MARKET_ID }.abi_encode();
    mark_event(&ok(ctx, ORACLE, &input))
}

/// `setup_market` with the ORACLE installed, the band at [`WIDE_BAND_BPS`], `basis_mode`,
/// `tick_size` and `funding_interval` set, ALICE funded like MAKER ($2,000) at leverage 1 (so a
/// far fill leaves her healthy at the bounded mark), and a first push at [`INDEX`] (window 15).
/// The block clock is left at 15, so an order placed next records its mid sample at 15 — 30 s
/// before a push at 45.
fn fixture(basis_mode: u8, tick_size: u64, funding_interval: u64) -> TestCtx {
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    JournalTr::load_account(ctx.journal_mut(), ORACLE).unwrap();
    storage::save_oracle(&mut ctx, ORACLE).unwrap();
    let mut m = storage::load_market(&mut ctx, MARKET_ID).unwrap().unwrap();
    m.price_band_bps = WIDE_BAND_BPS;
    m.basis_mode = basis_mode;
    m.tick_size = tick_size;
    m.funding_interval = funding_interval;
    storage::save_market(&mut ctx, &m).unwrap();
    let mut alice = storage::load_account(&mut ctx, ALICE).unwrap();
    alice.perp_wallet_balance = MAKER_WALLET as i128;
    storage::save_account(&mut ctx, ALICE, alice, AccountUpdateReason::Adjustment).unwrap();
    set_leverage(&mut ctx, 1).unwrap();
    let e = push(&mut ctx, INDEX, 15);
    assert_eq!((e.indexPrice, e.price2, e.markPrice), (INDEX, INDEX, INDEX), "an empty book");
    ctx
}

/// The price2 a push publishing `index` may carry at most / at least.
fn bounds(index: u64) -> (u64, u64) {
    (index - basis_bound(index), index + basis_bound(index))
}

// ── §7.2 V1 item 2: the window basis is bounded ──────────────────────────────────────────────

/// **The window basis is clamped to ±3% of the index, inclusive; the samples stay raw.** One
/// MAKER order makes a one-sided book (its mid is that price) at block time 15, and the push at 45
/// averages it over the whole 30 s window against the index 10_000: basis `price − 10_000`, clamped
/// to ±300. A basis of exactly ±300 passes unchanged, ±301 becomes ±300, one inside the bound is
/// untouched. The EWMA basis (seeded at the same push from the same mid) gives the same price2 on
/// every row: one bound for both modes.
#[test]
fn the_window_basis_is_bounded_to_three_percent_of_the_index() {
    // (MAKER side, price, price2)
    let rows: [(u8, u64, u64); 9] = [
        (0, 11_000, 10_300),
        (1, 9_000, 9_700),
        (0, 10_300, 10_300),
        (0, 10_301, 10_300),
        (1, 9_700, 9_700),
        (1, 9_699, 9_700),
        (0, 10_200, 10_200),
        (1, 9_800, 9_800),
        (0, 14_000, 10_300),
    ];
    for basis_mode in [BASIS_MODE_WINDOW, BASIS_MODE_EWMA] {
        for (side, price, want) in rows {
            let case = format!("basis mode {basis_mode}, side {side} @ {price}");
            let mut ctx = fixture(basis_mode, 1, 0);
            place_maker_order(&mut ctx, side, price, 1);
            let e = push(&mut ctx, INDEX, 45);
            assert_eq!((e.indexPrice, e.price1), (INDEX, INDEX), "[{case}]");
            assert_eq!(e.price2, want, "[{case}] price2");
            // No trade: the contract price is the index, so the mark is the index.
            assert_eq!(e.markPrice, INDEX, "[{case}]");
            if basis_mode == BASIS_MODE_WINDOW {
                // The window's sample is the raw mid; only its average is bounded.
                let window = storage::load_price_basis_window(&mut ctx, MARKET_ID).unwrap();
                assert_eq!((window.count, window.last_mid_price), (1, price), "[{case}]");
            }
        }
    }
}

// ── §7.2 V1 item 3: the mark bound ───────────────────────────────────────────────────────────

/// **A far book AND a far trade hold the mark at the bound.** MAKER rests 2 at 1.2× (0.8×) the
/// index and ALICE takes 1 of them at block time 15, so the contract price and the mid both sit
/// 20% off. Before v44 price2 followed the book to 12_000 (8_000) and the median was that price;
/// now price2 is index ± 300, price1 is the index (funding off), and the median is price2: the mark
/// is pinned at the bound, floored to the tick — on a 10-unit tick at index 10_033, ⌊10_333⌋₁₀ =
/// 10_330 (and 9_733 → 9_730), within one tick of the bound.
#[test]
fn a_far_book_and_a_far_trade_hold_the_mark_at_the_bound() {
    // (tick, index, MAKER side, price, mark)
    let rows: [(u64, u64, u8, u64, u64); 4] = [
        (1, 10_000, 1, 12_000, 10_300),
        (1, 10_000, 0, 8_000, 9_700),
        (10, 10_033, 1, 12_000, 10_330),
        (10, 10_033, 0, 8_000, 9_730),
    ];
    for (tick, index, maker_side, price, want_mark) in rows {
        let case = format!("tick {tick}, index {index}, MAKER side {maker_side} @ {price}");
        let mut ctx = fixture(BASIS_MODE_WINDOW, tick, 0);
        if index != INDEX {
            // Re-based first; the orders below then sample at block time 30.
            push(&mut ctx, index, 30);
        }
        place_maker_order(&mut ctx, maker_side, price, 2);
        place_order(&mut ctx, ALICE, 1 - maker_side, price, 1);
        assert_eq!(storage::load_last_traded_price(&mut ctx, MARKET_ID).unwrap(), price);

        let e = push(&mut ctx, index, 75);
        let (low, high) = bounds(index);
        let want_price2 = if maker_side == 1 { high } else { low };
        assert_eq!((e.indexPrice, e.price1, e.price2), (index, index, want_price2), "[{case}]");
        assert_eq!(e.markPrice, want_mark, "[{case}] the mark sits at the bound, floored");
        assert!(e.markPrice.abs_diff(want_price2) < tick, "[{case}] within one tick");
        assert_eq!(storage::load_mark_price(&mut ctx, MARKET_ID).unwrap(), want_mark, "[{case}]");
    }
}

// ── §7.2 V1 item 5: the reference is the index the push publishes ────────────────────────────

/// **The clamp references the index THIS push publishes (Q2) — the book-derived one, then a ramp
/// in flight — not the checkpoints the window average was taken against.**
///
/// MAKER bids 13_000 (one-sided, block time 15) on a WINDOW market whose index is 10_000:
/// 1. `updateIndexPriceFromBook` at 180 walks the index toward the book: α = ⌊165 / 1_800⌋ =
///    91_666 ppm of the 3_000 impact delta → 10_274. The window basis (≈ 3_000 against the 10_000
///    checkpoint) is clamped to ⌊10_274 · 3%⌋ = 308, not the checkpoint's 300: price2 = 10_582.
/// 2. The external feed returns at 195 with 12_000: the ramp anchors at the book's 10_274 and
///    publishes it (elapsed 0): price2 = 10_274 + 308.
/// 3. At 210 the ramp is 15 s in: 10_274 + ⌊1_726 · 15 / 300⌋ = 10_360 is published, and the
///    bound is ⌊10_360 · 3%⌋ = 310 — not the sent 12_000's 360: price2 = 10_670.
#[test]
fn the_bound_references_the_published_index_from_book_and_mid_ramp() {
    let mut ctx = fixture(BASIS_MODE_WINDOW, 1, 0);
    place_maker_order(&mut ctx, 0, 13_000, 1);

    let e = push_from_book(&mut ctx, 180);
    assert_eq!((e.indexPrice, e.priceWindowTs), (10_274, 180), "the book-derived index");
    assert_eq!(basis_bound(10_274), 308);
    assert_eq!(e.price2, 10_582, "bounded by the published index, not the 10_000 checkpoint");
    assert_eq!(e.markPrice, 10_274, "no trade: the contract price is the index");

    let e = push(&mut ctx, 12_000, 195);
    assert_eq!((e.indexPrice, e.price2), (10_274, 10_582), "the ramp publishes its anchor");

    let e = push(&mut ctx, 12_000, 210);
    assert_eq!(e.indexPrice, 10_360, "the ramp in flight");
    assert_eq!(basis_bound(10_360), 310);
    assert_eq!(e.price2, 10_670, "bounded by the blended index, not the sent 12_000");
}

// ── §7.2 V1 item 6: the premium sample ───────────────────────────────────────────────────────

/// **With the book and the last trade 30% away, a premium sample stays within ±30_000 ppm.** Funding
/// on (60 s epochs, first epoch started by the fixture's push at 15, rate 0 so price1 is the index):
/// MAKER rests 2 at 1.3× (0.7×) the index and ALICE takes 1 at block time 15. The pushes at 30 and
/// 45 both compute the mark at index ± 300 (price2, the median), so each premium sample is
/// `±300 · 10⁶ / 10_000 = ±30_000` ppm — before v44 the 30 window was ±150_000 and the 45 one
/// ±300_000.
#[test]
fn a_premium_sample_with_the_book_far_away_stays_within_the_bound() {
    for (maker_side, price, want_pi) in [(1u8, 13_000u64, 30_000i128), (0, 7_000, -30_000)] {
        let case = format!("MAKER side {maker_side} @ {price}");
        let mut ctx = fixture(BASIS_MODE_WINDOW, 1, 60);
        place_maker_order(&mut ctx, maker_side, price, 2);
        place_order(&mut ctx, ALICE, 1 - maker_side, price, 1);
        for ts in [30, 45] {
            let e = push(&mut ctx, INDEX, ts);
            let (low, high) = bounds(INDEX);
            let bound = if maker_side == 1 { high } else { low };
            assert_eq!((e.price2, e.markPrice), (bound, bound), "[{case}] at {ts}");
            let acc = storage::load_premium_accumulator(&mut ctx, MARKET_ID).unwrap();
            assert_eq!(acc.last_sample_ts, ts, "[{case}] sampled at {ts}");
            assert_eq!(acc.last_pi, want_pi, "[{case}] at {ts}");
            assert!(acc.last_pi.abs() <= 30_000, "[{case}] at {ts}");
        }
    }
}
