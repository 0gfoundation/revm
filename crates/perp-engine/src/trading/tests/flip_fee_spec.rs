//! **v45 — the isolated-flip fee split** (`docs/perpdex-v45-flip-fee.md`, owner decisions
//! 2026-12-14), through the full call shell.
//!
//! On a TAKER fill that CLOSES an isolated position and OPENS the opposite side, the fee is charged
//! on the full notional `closing_value + opening_value`, and the margin the opening leg funds pays
//! only that leg's pro-rata share of it:
//!
//! ```text
//! from_margin = min(⌊fee × opening_value / (closing_value + opening_value)⌋, opening_margin)
//! from_wallet = fee − from_margin
//! ```
//!
//! — with the wallet paying its part only out of its HEADROOM beyond the new silo and the reserve
//! of the account's resting orders (`settlement::split_fee`, `taker_cash_at_hand`). After the
//! fourth and fifth reviews the headroom is narrowed to an ISOLATED-only taker with no armed
//! conditional order whose order rests nothing; a MAKER, a taker with any cross exposure or any
//! armed conditional, and a taker order that may rest a remainder keep v44's split,
//! `min(fee, opening_margin)`, exactly.
//!
//! The rule before v45 was `from_margin = min(fee, opening_margin)`. The devnet case that exposed
//! it (market 8, base decimals 0, price decimals 4): an ISOLATED long of 3_722 at 2x, taker fee
//! 500 ppm, an IOC SELL of 3_726 @ 0.0803. Closing ≈ $298.88, opening ≈ $0.32, fee ≈ $0.1496: the
//! new 4-unit short's margin ≈ $0.16 fell to ≈ $0.01, under its ≈ $0.05 maintenance, and K9 refused
//! the order ("placeOrder: open would breach maintenance margin") with $2.7M in the wallet.
//!
//! * (a) that taker flip now fills, and the split is the formula, floor included;
//! * (b) the same flip as a MAKER keeps v44's behaviour — it is still cancelled `MakerInsolvent`
//!   (the known limitation), and every maker flip settles at v44's split, sampled;
//! * (c) a pure open and a pure close settle exactly as under the old rule;
//! * (d) a CROSSED flip is unchanged (no silo: the whole fee from the wallet);
//! * the taker's headroom: every bound term and fallback pinned (the reserve and its two-sided
//!   sum, `i64::MAX`, cross exposure by a position or by a resting order, an armed conditional on
//!   another market or on the flipped one, a resting remainder).
//!
//! Every number below is derived here from the market's integers, not read back from the engine.

use alloy_sol_types::{SolCall, SolEvent};
use context::{BlockEnv, CfgEnv, Context, ContextTr, Journal, JournalTr, TxEnv};
use database::InMemoryDB;
use primitives::{address, hardfork::SpecId, Address, FixedBytes, U256};

use crate::call::PerpOutput;
use crate::interface::IPerpDex::{
    placeAlgoOrderCall, placeOrderCall, setLeverageCall, setMarginTypeCall, updateIndexPriceCall,
    AlgoOrderCancelled, AlgoOrderTriggered, OrderCancelled, Trade,
};
use crate::trading::settlement::{split_fee, FeeSplit};
use crate::types::{MarginTier, MarginTiers, Market, PerpPosition, UserFeeRates};
use crate::{run_perp_dex_call, storage, PERP_DEX_ADDRESS};

type TestCtx = Context<BlockEnv, TxEnv, CfgEnv, InMemoryDB, Journal<InMemoryDB>, ()>;

/// The flipper (a taker in (a), the counterparty in (b)).
const ALICE: Address = address!("1111111111111111111111111111111111111111");
/// The flipper's counterparty in (a), the flipping maker in (b).
const BOB: Address = address!("2222222222222222222222222222222222222222");
/// Liquidity for the opening trades.
const LP: Address = address!("7777777777777777777777777777777777777777");
/// Also the fee recipient (no separate recipient is set).
const ADMIN: Address = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");

/// The devnet's market 8 shape: whole units, prices in 1e-4 USDC.
const M8: u64 = 8;
const BASE_DECIMALS: u32 = 0;
const PRICE_DECIMALS: u32 = 4;
/// $0.0803 — the mark, and every fill's price.
const PX: u64 = 803;
/// The long the flip closes.
const CLOSE: u64 = 3_722;
/// The flip order: closes `CLOSE`, opens `FLIP − CLOSE` = 4 short.
const FLIP: u64 = 3_726;
const OPEN: u64 = FLIP - CLOSE;
/// 500 ppm — the devnet's taker rate on market 8.
const RATE: u64 = 500;
const LEVERAGE: u64 = 2;
/// $2.7M, the devnet wallet.
const WALLET: i64 = 2_700_000_000_000;
const GAS: u64 = 30_000_000;

const BUY: u8 = 0;
const SELL: u8 = 1;
const LIMIT: u8 = 0;
const GTC: u8 = 0;
const IOC: u8 = 1;
const CROSSED: u8 = 0;

// ── The numbers, from the integers ───────────────────────────────────────────────────────────

/// `calc_value` on market 8: `price × qty × 10^6 / 10^(0 + 4)`.
const fn value(qty: u64) -> u64 {
    PX * qty * 100
}
const fn fee(notional: u64) -> u64 {
    notional * RATE / 1_000_000
}
/// 298_876_600 — $298.8766.
const CLOSING_VALUE: u64 = value(CLOSE);
/// 321_200 — $0.3212.
const OPENING_VALUE: u64 = value(OPEN);
/// 149_598 — ⌊299_197_800 × 500 / 10^6⌋, on the FULL notional.
const FLIP_FEE: u64 = fee(CLOSING_VALUE + OPENING_VALUE);
/// 160_600 — the new short's margin at 2x.
const OPENING_MARGIN: u64 = OPENING_VALUE / LEVERAGE;
/// 160 — ⌊149_598 × 321_200 / 299_197_800⌋ = ⌊160.599…⌋: the floor is visible here (rounding to
/// nearest would give 161).
const OPENING_SHARE: u64 = FLIP_FEE * OPENING_VALUE / (CLOSING_VALUE + OPENING_VALUE);

#[test]
fn the_m8_numbers() {
    assert_eq!(CLOSING_VALUE, 298_876_600);
    assert_eq!(OPENING_VALUE, 321_200);
    assert_eq!(FLIP_FEE, 149_598);
    assert_eq!(OPENING_MARGIN, 160_600);
    assert_eq!(OPENING_SHARE, 160);
    assert_ne!(
        u128::from(FLIP_FEE) * u128::from(OPENING_VALUE)
            % u128::from(CLOSING_VALUE + OPENING_VALUE),
        0,
        "the case exercises the floor"
    );
    // Under the old rule the new short kept 160_600 − 149_598 = 11_002: under maintenance at the
    // mark (equity = margin here, the short being entered at the mark; MM ≈ 321_200 / 6 ≈ 53_533).
    // Under the new one it keeps 160_440 — comfortably above.
    let healthy = |margin: u64| {
        crate::math::is_above_maintenance_margin(
            &MarginTiers::default(),
            PX,
            -(OPEN as i64),
            OPENING_VALUE as i64,
            margin as i64,
            BASE_DECIMALS,
            PRICE_DECIMALS,
        )
        .unwrap()
    };
    assert!(!healthy(OPENING_MARGIN - FLIP_FEE.min(OPENING_MARGIN)), "the old rule breaches MM");
    assert!(healthy(OPENING_MARGIN - OPENING_SHARE), "the v45 rule leaves the new leg healthy");
}

// ── The split itself ─────────────────────────────────────────────────────────────────────────

/// The pre-v45 rule, kept here as the reference the unchanged cases are held to.
fn split_v44(fee: u64, opening_margin: u64) -> FeeSplit {
    let from_margin = fee.min(opening_margin);
    FeeSplit { from_margin, from_wallet: fee - from_margin }
}

/// [`split_fee`] with unlimited headroom: the plain pro-rata split, `from_margin =
/// min(⌊fee × ov / (cv + ov)⌋, om)` — what every fill with enough wallet cash settles at.
fn pro_rata(fee: u64, cv: u64, ov: u64, om: u64) -> FeeSplit {
    split_fee(fee, cv, ov, om, i128::MAX)
}

/// splitmix64: a fixed, dependency-free stream for the sampled checks.
fn next(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// A sample biased toward the edges: 0, 1, `u64::MAX` and small / mid / full-width values.
fn sample(state: &mut u64) -> u64 {
    let r = next(state);
    match r % 8 {
        0 => 0,
        1 => 1,
        2 => u64::MAX,
        3 => r >> 56,
        4 => r >> 40,
        5 => r >> 20,
        _ => next(state),
    }
}

/// (a) at the unit level: the m8 split, the floor and the cap.
#[test]
fn split_fee_is_the_pro_rata_formula_floored_and_capped() {
    assert_eq!(
        pro_rata(FLIP_FEE, CLOSING_VALUE, OPENING_VALUE, OPENING_MARGIN),
        FeeSplit { from_margin: 160, from_wallet: 149_438 },
        "m8: the opening leg's ⌊160.599…⌋ from the margin, the rest from the wallet"
    );
    // The share is capped at the margin the leg funded (an M1-short maker silo, say).
    assert_eq!(
        pro_rata(FLIP_FEE, CLOSING_VALUE, OPENING_VALUE, 100),
        FeeSplit { from_margin: 100, from_wallet: FLIP_FEE - 100 }
    );
    // Half and half, odd fee: the margin's half is floored, the wallet takes the remainder.
    assert_eq!(pro_rata(7, 50, 50, 1_000), FeeSplit { from_margin: 3, from_wallet: 4 });
    // A crossed fill funds nothing: the whole fee from the wallet, as before v45.
    assert_eq!(pro_rata(FLIP_FEE, CLOSING_VALUE, OPENING_VALUE, 0), split_v44(FLIP_FEE, 0));

    // The formula, sampled, against an independent statement of it: `from_margin` is the largest
    // `m ≤ opening_margin` with `m × notional ≤ fee × opening_value`, and the parts sum to the fee.
    let mut s = 0x5eed_0045;
    for _ in 0..200_000 {
        let (fee, cv, ov, om) = (sample(&mut s), sample(&mut s), sample(&mut s), sample(&mut s));
        let got = pro_rata(fee, cv, ov, om);
        assert_eq!(u128::from(got.from_margin) + u128::from(got.from_wallet), u128::from(fee));
        assert!(got.from_margin <= om && got.from_margin <= fee);
        if cv == 0 {
            continue; // the pure-open branch, held to the old rule below
        }
        let (notional, owed) = (u128::from(cv) + u128::from(ov), u128::from(fee) * u128::from(ov));
        assert!(
            u128::from(got.from_margin) * notional <= owed,
            "{fee} {cv} {ov} {om}: over the share"
        );
        if got.from_margin < om {
            assert!(
                (u128::from(got.from_margin) + 1) * notional > owed,
                "{fee} {cv} {ov} {om}: not the floor"
            );
        }
    }
}

/// (c) at the unit level: a pure open (`closing_value == 0`) and a pure close (`opening_value ==
/// 0`, which funds `opening_margin == 0`) split EXACTLY as the old rule did, at every sampled
/// input — including a pure open whose fee exceeds its margin (the cap), a fill whose value floors
/// to 0, and the extremes.
#[test]
fn split_fee_is_the_old_rule_on_a_pure_open_and_a_pure_close() {
    let mut s = 0x0b5e_0045;
    for _ in 0..200_000 {
        let (fee, v, om) = (sample(&mut s), sample(&mut s), sample(&mut s));
        // At ANY cash at hand: the headroom cap cannot move a pure open or a pure close.
        for cash in [i128::MAX, i128::from(sample(&mut s)) - i128::from(sample(&mut s))] {
            let open = split_fee(fee, 0, v, om, cash);
            assert_eq!(open, split_v44(fee, om), "pure open: {fee} {v} {om} {cash}");
            let close = split_fee(fee, v, 0, 0, cash);
            assert_eq!(close, split_v44(fee, 0), "pure close: {fee} {v} {cash}");
        }
    }
    for fee in [0, 1, u64::MAX] {
        for om in [0, 1, u64::MAX] {
            for cash in [i128::MIN, 0, i128::MAX] {
                assert_eq!(split_fee(fee, 0, 0, om, cash), split_v44(fee, om));
                assert_eq!(split_fee(fee, 0, u64::MAX, om, cash), split_v44(fee, om));
            }
        }
    }
}

/// The headroom cap of [`split_fee`] (v45 review; the taker's — the maker does not call it and
/// keeps v44's split) at the unit level: the wallet pays the v45 part only out of its HEADROOM
/// `max(0, cash_at_hand − opening_margin)`, the margin the rest up to the opening margin, and any
/// residue falls to the wallet as before v45.
///
/// * no headroom ⇒ v44's split exactly; headroom for the whole v45 wallet part ⇒ [`split_fee`]'s
///   exactly;
/// * the wallet the fill leaves (`cash − opening_margin − from_wallet`) is never more negative than
///   v44 left it — v45 opens no negative-wallet route;
/// * a CROSSED fill or a pure close (`opening_margin == 0`) pays the whole fee from the wallet, and
///   a pure open is v44's whatever the headroom.
#[test]
fn split_fee_pays_from_the_wallet_only_out_of_its_headroom() {
    // The reviewer's case: a flip of 7_444 closing 3_722 into an equal opening leg at 2x, cash at
    // hand exactly the new silo (the close proceeds, with an empty wallet before).
    let (cv, ov) = (value_m8(3_722), value_m8(3_722));
    let fee = (cv + ov) * RATE / 1_000_000; // 298_876
    let om = ov / LEVERAGE; // 149_438_300
    assert_eq!((fee, om), (298_876, 149_438_300));
    let at = |headroom: i128| split_fee(fee, cv, ov, om, i128::from(om) + headroom);
    assert_eq!(at(0), split_v44(fee, om), "no headroom: v44, the silo carries the whole fee");
    assert_eq!(at(0), FeeSplit { from_margin: 298_876, from_wallet: 0 });
    assert_eq!(at(100_000), FeeSplit { from_margin: 198_876, from_wallet: 100_000 });
    assert_eq!(at(149_438), pro_rata(fee, cv, ov, om), "headroom for the whole share: v45");
    assert_eq!(at(149_438), FeeSplit { from_margin: 149_438, from_wallet: 149_438 });
    assert_eq!(at(1_000_000), pro_rata(fee, cv, ov, om));
    // The m8 case has headroom for its whole share, so the cap leaves it alone.
    assert_eq!(
        split_fee(FLIP_FEE, CLOSING_VALUE, OPENING_VALUE, OPENING_MARGIN, 1 << 40),
        pro_rata(FLIP_FEE, CLOSING_VALUE, OPENING_VALUE, OPENING_MARGIN)
    );

    let mut s = 0x0cab_0045;
    for _ in 0..200_000 {
        let (fee, cv, ov, om) = (sample(&mut s), sample(&mut s), sample(&mut s), sample(&mut s));
        // Cash at hand around the opening margin, both sides of it, and the extremes.
        let cash = match next(&mut s) % 6 {
            0 => i128::from(om),
            1 => i128::from(om) - i128::from(sample(&mut s)),
            2 => i128::from(om) + i128::from(sample(&mut s)),
            3 => -i128::from(sample(&mut s)),
            4 => i128::MAX,
            _ => i128::MIN,
        };
        let got = split_fee(fee, cv, ov, om, cash);
        let (old, plain) = (split_v44(fee, om), pro_rata(fee, cv, ov, om));
        let headroom = cash.saturating_sub(i128::from(om)).max(0);
        assert_eq!(u128::from(got.from_margin) + u128::from(got.from_wallet), u128::from(fee));
        assert!(got.from_margin <= om);
        if headroom == 0 {
            assert_eq!(got, old, "{fee} {cv} {ov} {om} {cash}: no headroom is v44");
        }
        if headroom >= i128::from(plain.from_wallet) {
            assert_eq!(got, plain, "{fee} {cv} {ov} {om} {cash}: full headroom is v45");
        }
        if cv == 0 || om == 0 {
            assert_eq!(got, old, "{fee} {cv} {ov} {om} {cash}: pure open / close / cross");
        }
        let left = |w: u64| cash.saturating_sub(i128::from(om)).saturating_sub(i128::from(w));
        assert!(
            left(got.from_wallet).min(0) >= left(old.from_wallet).min(0),
            "{fee} {cv} {ov} {om} {cash}: more negative than v44"
        );
    }
}

/// `calc_value` on market 8 for any quantity.
const fn value_m8(qty: u64) -> u64 {
    PX * qty * 100
}

// ── Fixture ──────────────────────────────────────────────────────────────────────────────────

fn make_ctx() -> TestCtx {
    crate::margin::margin_type::test_gate::isolated_by_default();
    let mut ctx: TestCtx = Context::new(InMemoryDB::default(), SpecId::CANCUN);
    for a in [PERP_DEX_ADDRESS, ALICE, BOB, LP, ADMIN] {
        JournalTr::load_account(ctx.journal_mut(), a).unwrap();
    }
    ctx
}

/// Market 8 at the $0.0803 mark: the default tier (3x, maintenance 1/6), the default ±10% band, no
/// market fee and no minimum notional (the opening legs here are worth cents).
fn m8() -> Market {
    Market {
        market_id: M8,
        base_decimals: BASE_DECIMALS,
        price_decimals: PRICE_DECIMALS,
        tick_size: 1,
        step_size: 1,
        min_quantity: 1,
        max_quantity: 1_000_000,
        max_price: 100_000_000,
        price_update_interval: 15,
        status: 0,
        funding_interval: 0,
        interest_rate: 0,
        liquidation_fee_rate_bps: 0,
        price_band_bps: 0,
        mark_price: PX,
        tiers: MarginTiers::default(),
        basis_mode: 0,
        deferred_work: 0,
        cumulative_funding_index: 0,
        maker_fee_ppm: 0,
        taker_fee_ppm: 0,
        min_notional: 0,
        mark_ts: 0,
    }
}

/// The admin, market 8, $2.7M for ALICE, BOB and LP, ALICE and BOB at 2x — ISOLATED unless
/// `crossed`, in which case both are set CROSSED through the shell. Fees: none yet.
fn fresh(crossed: bool) -> TestCtx {
    let mut ctx = make_ctx();
    storage::save_admin(&mut ctx, ADMIN).unwrap();
    crate::tests::save_live_market(&mut ctx, &m8()).unwrap();
    for u in [ALICE, BOB, LP] {
        storage::mutate_account(&mut ctx, u, |a| a.perp_wallet_balance = i128::from(WALLET))
            .unwrap();
    }
    for u in [ALICE, BOB] {
        ok(&mut ctx, u, &setLeverageCall { marketId: M8, leverage: LEVERAGE }.abi_encode());
        if crossed {
            ok(&mut ctx, u, &setMarginTypeCall { marketId: M8, marginType: CROSSED }.abi_encode());
        }
    }
    ctx
}

fn rates(ctx: &mut TestCtx, user: Address, maker_fee_ppm: i64, taker_fee_ppm: u64) {
    storage::save_user_fee_rates(ctx, user, UserFeeRates { maker_fee_ppm, taker_fee_ppm }).unwrap();
}

fn call(ctx: &mut TestCtx, caller: Address, input: &[u8]) -> PerpOutput {
    run_perp_dex_call(input, GAS, caller, U256::ZERO, false, ctx).expect("no hard failure")
}

/// One SUCCESSFUL shell call; returns exactly its logs.
fn ok(ctx: &mut TestCtx, caller: Address, input: &[u8]) -> Vec<primitives::Log> {
    let _ = JournalTr::take_logs(ctx.journal_mut());
    let out = call(ctx, caller, input);
    assert!(!out.reverted, "unexpected revert: {}", crate::tests::test_vault::reason(&out));
    JournalTr::take_logs(ctx.journal_mut())
}

fn evs<E: SolEvent>(logs: &[primitives::Log]) -> Vec<E> {
    logs.iter()
        .filter(|log| log.data.topics().first() == Some(&E::SIGNATURE_HASH))
        .map(|log| E::decode_raw_log(log.data.topics(), &log.data.data).unwrap())
        .collect()
}

fn order(side: u8, qty: u64, tif: u8) -> Vec<u8> {
    order_on(M8, side, qty, tif)
}

fn order_on(market: u64, side: u8, qty: u64, tif: u8) -> Vec<u8> {
    order_at(market, side, PX, qty, tif)
}

fn order_at(market: u64, side: u8, price: u64, qty: u64, tif: u8) -> Vec<u8> {
    placeOrderCall {
        marketId: market,
        side,
        price,
        quantity: qty,
        orderType: LIMIT,
        tif,
        clientOrderId: FixedBytes::default(),
        flags: 0,
    }
    .abi_encode()
}

/// `maker` rests `qty` on `1 − side`; `taker` takes all of it with an IOC on `side`. Returns the
/// taker call's logs, which must hold exactly one `Trade` of `qty`.
fn trade(
    ctx: &mut TestCtx,
    taker: Address,
    maker: Address,
    side: u8,
    qty: u64,
) -> Vec<primitives::Log> {
    let rested = ok(ctx, maker, &order(1 - side, qty, GTC));
    assert!(evs::<Trade>(&rested).is_empty(), "the maker's order crossed");
    let logs = ok(ctx, taker, &order(side, qty, IOC));
    let t = evs::<Trade>(&logs);
    assert_eq!(t.len(), 1, "one fill");
    assert_eq!((t[0].taker, t[0].maker, t[0].quantity, t[0].price), (taker, maker, qty, PX));
    logs
}

fn position(ctx: &mut TestCtx, user: Address) -> PerpPosition {
    storage::load_position(ctx, user, M8).unwrap()
}

fn wallet(ctx: &mut TestCtx, user: Address) -> i128 {
    storage::load_account(ctx, user).unwrap().perp_wallet_balance
}

/// `(wallet, margin)`.
fn money(ctx: &mut TestCtx, user: Address) -> (i128, i128) {
    (wallet(ctx, user), i128::from(position(ctx, user).margin))
}

/// Sets `user`'s stored wallet.
fn set_wallet(ctx: &mut TestCtx, user: Address, w: i128) {
    storage::mutate_account(ctx, user, |a| a.perp_wallet_balance = w).unwrap();
}

/// Another market of market 8's shape, `id`.
fn add_m8_like(ctx: &mut TestCtx, id: u64) {
    crate::tests::save_live_market(ctx, &Market { market_id: id, ..m8() }).unwrap();
}

/// `user` CROSSED at 3x on `m`, long `qty` from LP's ask at the mark.
fn cross_long(ctx: &mut TestCtx, user: Address, m: u64, qty: u64) {
    ok(ctx, user, &setMarginTypeCall { marketId: m, marginType: CROSSED }.abi_encode());
    ok(ctx, user, &setLeverageCall { marketId: m, leverage: 3 }.abi_encode());
    ok(ctx, LP, &order_on(m, SELL, qty, GTC));
    assert_eq!(evs::<Trade>(&ok(ctx, user, &order_on(m, BUY, qty, IOC))).len(), 1);
}

/// The reviewer's flip: an ISOLATED long of 3_722 at 2x whose silo is exactly its requirement
/// (opened fee-free: 149_438_300), reversed by 7_444 at 500 ppm into an equal short. The fee is
/// 298_876 on 597_753_200, the opening leg's half-share 149_438.
const REVIEW_QTY: u64 = 2 * CLOSE;
const REVIEW_FEE: u64 = 298_876;
const REVIEW_SILO: u64 = 149_438_300;
const REVIEW_SHARE: u64 = 149_438;
/// v44's silo after that flip: the whole fee out of the new silo.
const V44_SILO: i64 = (REVIEW_SILO - REVIEW_FEE) as i64; // 149_139_424

// ── (a) the taker flip ────────────────────────────────────────────────────────────────────────

/// (a) THE DEVNET CASE. ALICE, ISOLATED long 3_722 at 2x with a 500 ppm taker rate, sells 3_726 IOC
/// into BOB's bid: closes the long, opens a 4-unit short. Under the old rule this was refused by
/// K9 ("placeOrder: open would breach maintenance margin"); it fills now, and the margin / wallet
/// split is the formula's to the unit.
#[test]
fn an_isolated_taker_flip_with_a_tiny_opening_leg_pays_only_its_share_from_the_new_margin() {
    let mut ctx = fresh(false);
    rates(&mut ctx, ALICE, 0, RATE);
    trade(&mut ctx, ALICE, LP, BUY, CLOSE); // ALICE long 3_722 @ the mark
    let (w0, m0) = money(&mut ctx, ALICE);
    let admin0 = wallet(&mut ctx, ADMIN);

    let logs = trade(&mut ctx, ALICE, BOB, SELL, FLIP);
    assert_eq!(evs::<Trade>(&logs)[0].takerFee, FLIP_FEE, "the fee is on the FULL notional");

    let p = position(&mut ctx, ALICE);
    assert_eq!(p.amount, -(OPEN as i64), "flipped to a 4-unit short");
    assert_eq!(p.v_quote_balance, OPENING_VALUE as i64);
    assert_eq!(
        p.margin,
        (OPENING_MARGIN - OPENING_SHARE) as i64,
        "the new margin pays ⌊fee × ov / (cv + ov)⌋ = 160 of the fee, not min(fee, om) = 149_598"
    );
    let from_wallet = FLIP_FEE - OPENING_SHARE;
    assert_eq!(from_wallet, 149_438);
    assert_eq!(
        wallet(&mut ctx, ALICE),
        w0 + m0 - i128::from(OPENING_MARGIN) - i128::from(from_wallet)
    );
    let (w1, m1) = money(&mut ctx, ALICE);
    assert_eq!((w1 + m1) - (w0 + m0), -i128::from(FLIP_FEE));
    assert_eq!(wallet(&mut ctx, ADMIN) - admin0, i128::from(FLIP_FEE), "BOB pays no maker fee");
}

/// The taker's headroom at every wallet size (no resting order, no cross exposure: `R = 0`):
/// ALICE reverses a fee-free 3_722 (silo 149_438_300) by selling 7_444 at 500 ppm with `headroom`
/// in her wallet beyond the new silo. Every row FILLS — v44 did too, at silo 149_139_424 with the
/// wallet untouched; 101dbf8b (uncapped) refused the first two.
///
/// | headroom | v45 wallet / silo |
/// |---|---|
/// | 0 | 0 / 149_139_424 (v44's split) |
/// | 100_000 | 0 / 149_239_424 |
/// | 149_438 | 0 / 149_288_862 |
/// | 1_000_000 | 850_562 / 149_288_862 |
#[test]
fn a_taker_flip_pays_the_closing_share_only_out_of_the_wallets_headroom() {
    for (headroom, wallet_after, silo_after) in [
        (0, 0, 149_139_424),
        (100_000, 0, 149_239_424),
        (REVIEW_SHARE, 0, 149_288_862),
        (1_000_000, 850_562, 149_288_862),
    ] {
        let mut ctx = fresh(false);
        trade(&mut ctx, ALICE, LP, BUY, CLOSE); // ALICE long 3_722, fee-free
        rates(&mut ctx, ALICE, 0, RATE);
        set_wallet(&mut ctx, ALICE, i128::from(headroom));
        let logs = trade(&mut ctx, ALICE, BOB, SELL, REVIEW_QTY);
        assert_eq!(evs::<Trade>(&logs)[0].takerFee, REVIEW_FEE);
        let p = position(&mut ctx, ALICE);
        assert_eq!(p.amount, -(CLOSE as i64), "headroom {headroom}");
        assert_eq!((wallet(&mut ctx, ALICE), p.margin), (wallet_after, silo_after), "{headroom}");
    }
}

/// The reserve's aggregate bound, exactly (`taker_reserve`): ALICE also rests a BUY of 1 on
/// another market (value 80_300 at 2x): `R = ⌈80_300 / 2⌉ + ⌊80_300 × 10%⌋ = 40_150 + 8_030 =
/// 48_180` (the fee at the setter's ceiling rate). With 149_438 of headroom the wallet pays
/// `149_438 − 48_180 = 101_258` of the closing share and keeps 48_180; then LP sells into the bid,
/// whose 40_150 silo is funded in full. Without the reserve the wallet would have paid all 149_438.
#[test]
fn a_taker_flip_keeps_the_reserve_of_a_bid_on_another_market() {
    const M10: u64 = 10;
    let mut ctx = fresh(false);
    add_m8_like(&mut ctx, M10);
    ok(&mut ctx, ALICE, &setLeverageCall { marketId: M10, leverage: LEVERAGE }.abi_encode());
    trade(&mut ctx, ALICE, LP, BUY, CLOSE); // market 8, fee-free
    rates(&mut ctx, ALICE, 0, RATE);
    assert!(evs::<Trade>(&ok(&mut ctx, ALICE, &order_on(M10, BUY, 1, GTC))).is_empty());
    set_wallet(&mut ctx, ALICE, i128::from(REVIEW_SHARE));

    trade(&mut ctx, ALICE, BOB, SELL, REVIEW_QTY);
    assert_eq!(wallet(&mut ctx, ALICE), 48_180, "the reserve kept back");
    assert_eq!(position(&mut ctx, ALICE).margin, (REVIEW_SILO - (REVIEW_FEE - 101_258)) as i64);
    assert_eq!(evs::<Trade>(&ok(&mut ctx, LP, &order_on(M10, SELL, 1, IOC))).len(), 1);
    let p10 = storage::load_position(&mut ctx, ALICE, M10).unwrap();
    assert_eq!((p10.amount, p10.margin), (1, 40_150), "funded in full");
    assert_eq!(wallet(&mut ctx, ALICE), 48_180 - 40_150);
}

/// The reserve binding in full: ALICE rests a BUY of 11_166 @ 0.0730 on market 8 itself — reserve
/// `⌈815_118_000 / 2⌉ + ⌊815_118_000 × 10%⌋` — and holds its lien (108_682_400) plus 50_000. The
/// reserve exceeds the whole wallet: no headroom, v44's split — silo 149_139_424, the wallet
/// untouched, `A` still 50_000. (Bounded by `A` alone the wallet would have paid 50_000 of it from
/// cash the resting bid may yet need.)
#[test]
fn a_taker_flip_keeps_the_reserve_of_its_own_resting_orders() {
    const LIEN: i128 = 108_682_400;
    const SLACK: i128 = 50_000;
    let mut ctx = fresh(false);
    trade(&mut ctx, ALICE, LP, BUY, CLOSE);
    rates(&mut ctx, ALICE, 0, RATE);
    assert!(evs::<Trade>(&ok(&mut ctx, ALICE, &order_at(M8, BUY, 730, 3 * CLOSE, GTC))).is_empty());
    set_wallet(&mut ctx, ALICE, LIEN + SLACK);

    trade(&mut ctx, ALICE, BOB, SELL, REVIEW_QTY);
    let p = position(&mut ctx, ALICE);
    assert_eq!((p.amount, p.margin), (-(CLOSE as i64), V44_SILO), "v44's split");
    assert_eq!(wallet(&mut ctx, ALICE), LIEN + SLACK, "the wallet paid nothing");
    let fold = crate::margin::view::cross_fold_checked(&mut ctx, ALICE, None, None, None).unwrap();
    assert_eq!((fold.oo_im_all, fold.a), (LIEN, SLACK));
}

/// ANY cross exposure — a CROSSED position — keeps the taker on v44's split (fourth review): a
/// cross close's realized loss and cross funding settle into the wallet, so no cheap bound holds.
/// The fourth review's repro 1 as a taker: ALICE (market 8 ISOLATED long 3_722) also holds a
/// CROSSED long of 100 on market 9 marked to double (+8_030_000), a CROSSED long of 100 on market
/// 11 marked down to 0.0592 (−2_110_000) with a resting CROSSED SELL of 100 at 0.0592, and an
/// ISOLATED BUY of 3 on market 10; her wallet is 2_500_000. Her flip takes v44's split (silo
/// 149_139_424, the wallet untouched); BOB then lifts her market-11 sell (the cross loss settles
/// into the wallet), and LP sells into her market-10 bid, which fills with its silo funded in full.
#[test]
fn a_taker_flip_with_cross_exposure_takes_v44s_split() {
    const M9: u64 = 9;
    const M10: u64 = 10;
    const M11: u64 = 11;
    let mut ctx = fresh(false);
    for m in [M9, M10, M11] {
        add_m8_like(&mut ctx, m);
    }
    cross_long(&mut ctx, ALICE, M9, 100);
    cross_long(&mut ctx, ALICE, M11, 100);
    storage::save_mark_price(&mut ctx, M9, 2 * PX).unwrap();
    storage::save_mark_price(&mut ctx, M11, 592).unwrap();
    ok(&mut ctx, ALICE, &setLeverageCall { marketId: M10, leverage: LEVERAGE }.abi_encode());
    assert!(evs::<Trade>(&ok(&mut ctx, ALICE, &order_at(M11, SELL, 592, 100, GTC))).is_empty());
    assert!(evs::<Trade>(&ok(&mut ctx, ALICE, &order_on(M10, BUY, 3, GTC))).is_empty());
    trade(&mut ctx, ALICE, LP, BUY, CLOSE); // market 8, fee-free
    rates(&mut ctx, ALICE, 0, RATE);
    set_wallet(&mut ctx, ALICE, 2_500_000);

    trade(&mut ctx, ALICE, BOB, SELL, REVIEW_QTY);
    assert_eq!(position(&mut ctx, ALICE).margin, V44_SILO, "v44's split");
    assert_eq!(wallet(&mut ctx, ALICE), 2_500_000, "the wallet paid no closing share");
    assert_eq!(evs::<Trade>(&ok(&mut ctx, BOB, &order_at(M11, BUY, 592, 100, IOC))).len(), 1);
    assert_eq!(wallet(&mut ctx, ALICE), 2_500_000 - 2_110_000, "the cross loss, into the wallet");
    let logs = ok(&mut ctx, LP, &order_on(M10, SELL, 3, IOC));
    assert!(evs::<OrderCancelled>(&logs).is_empty(), "the bid is not cancelled");
    let p10 = storage::load_position(&mut ctx, ALICE, M10).unwrap();
    assert_eq!((p10.amount, p10.margin), (3, 120_450), "funded in full, as under v44");
    assert_eq!(wallet(&mut ctx, ALICE), 390_000 - 120_450);
}

/// Cross exposure through a RESTING order alone (no cross position, so the fold's `has_cross` is
/// false): ALICE rests a BUY on a CROSSED market. `taker_reserve` sees it and the flip takes v44's
/// split — the cross order's fill could later realize cross losses into the wallet.
#[test]
fn a_taker_flip_with_only_a_cross_order_takes_v44s_split() {
    const M9: u64 = 9;
    let mut ctx = fresh(false);
    add_m8_like(&mut ctx, M9);
    ok(&mut ctx, ALICE, &setMarginTypeCall { marketId: M9, marginType: CROSSED }.abi_encode());
    assert!(evs::<Trade>(&ok(&mut ctx, ALICE, &order_on(M9, BUY, 1, GTC))).is_empty());
    trade(&mut ctx, ALICE, LP, BUY, CLOSE);
    rates(&mut ctx, ALICE, 0, RATE);
    set_wallet(&mut ctx, ALICE, 10_000_000);
    let f = crate::margin::view::cross_fold_checked(&mut ctx, ALICE, None, None, None).unwrap();
    assert!(!f.has_cross, "no cross POSITION");

    trade(&mut ctx, ALICE, BOB, SELL, REVIEW_QTY);
    assert_eq!(position(&mut ctx, ALICE).margin, V44_SILO, "v44's split");
    assert_eq!(wallet(&mut ctx, ALICE), 10_000_000);
}

/// With a CROSSED position whose maintenance exceeds its initial margin (a tier move) the taker
/// also keeps v44's split, and J1 is v44's: the wallet holds `Σ_C MM + 50_000`, so the flip's
/// `E − total_required` is 50_000 above maintenance.
#[test]
fn a_taker_flip_next_to_a_cross_leg_above_its_initial_margin_takes_v44s_split() {
    const M9: u64 = 9;
    let mut ctx = fresh(false);
    add_m8_like(&mut ctx, M9);
    cross_long(&mut ctx, ALICE, M9, 100);
    let tiers = MarginTiers::from_tiers(&[
        MarginTier { lower_bound_notional: 0, max_leverage: 3, maint_margin_rate_ppm: 0 },
        MarginTier {
            lower_bound_notional: 1_000_000,
            max_leverage: 1,
            maint_margin_rate_ppm: 499_999,
        },
    ])
    .unwrap();
    let m9 = Market { market_id: M9, tiers, ..m8() };
    crate::tests::save_live_market(&mut ctx, &m9).unwrap();
    trade(&mut ctx, ALICE, LP, BUY, CLOSE);
    rates(&mut ctx, ALICE, 0, RATE);
    let f = crate::margin::view::cross_fold_checked(&mut ctx, ALICE, None, None, None).unwrap();
    assert!(f.cross_mm > f.cross_pim + 1_000_000, "MM above IM: {f:?}");
    set_wallet(&mut ctx, ALICE, f.cross_mm + 50_000);

    trade(&mut ctx, ALICE, BOB, SELL, REVIEW_QTY);
    assert_eq!(position(&mut ctx, ALICE).margin, V44_SILO, "v44's split");
    let f = crate::margin::view::cross_fold_checked(&mut ctx, ALICE, None, None, None).unwrap();
    assert_eq!(f.e - f.cross_mm, 50_000);
}

/// An ARMED CONDITIONAL order anywhere keeps the taker on v44's split (fifth review, MAJOR): a stop
/// that fires later is gated on the available balance, which must still cover its fee, and `R`
/// does not price it. The reviewer's repro: ALICE is ISOLATED at 2x on market 8 (long 3_722) and
/// on market 9 (a 1% maintenance tier; long 1_000 @ 0.0803, margin 40_150_000, both opened
/// fee-free), with a reduce-only STOP_MARKET SELL of 1_000 on market 9 at 0.0450, no book order, a
/// 5_000 ppm taker rate and 1_494_383 in her wallet. She flips market 8 with an IOC SELL of 7_444
/// (fee 2_988_766): v44's split, silo 146_449_534, the wallet untouched — at 8e551797 the wallet
/// paid its 1_494_383 share (silo 147_943_917, wallet 0). Then market 9's mark falls to 0.0420,
/// BOB bids 1_000 @ 0.0402 and the oracle tick fires the stop: its close returns 50_000 and its
/// fee is 201_000. It FILLS (wallet 1_343_383, flat); at 8e551797 `A = 50_000 < 201_000`
/// cancelled it `TriggerRejected` (10) and deleted it.
#[test]
fn a_taker_flip_with_an_armed_stop_takes_v44s_split_and_the_stop_still_fires() {
    const M9: u64 = 9;
    const ORACLE: Address = address!("0000000000000000000000000000000000000c1e");
    const TAKER: u64 = 5_000;
    let mut ctx = fresh(false);
    let tiers = MarginTiers::from_tiers(&[MarginTier {
        lower_bound_notional: 0,
        max_leverage: 3,
        maint_margin_rate_ppm: 10_000,
    }])
    .unwrap();
    let m9 = Market { market_id: M9, tiers, ..m8() };
    crate::tests::save_live_market(&mut ctx, &m9).unwrap();
    storage::save_oracle(&mut ctx, ORACLE).unwrap();
    ok(&mut ctx, ALICE, &setLeverageCall { marketId: M9, leverage: LEVERAGE }.abi_encode());
    trade(&mut ctx, ALICE, LP, BUY, CLOSE); // market 8, fee-free
    ok(&mut ctx, LP, &order_on(M9, SELL, 1_000, GTC));
    assert_eq!(evs::<Trade>(&ok(&mut ctx, ALICE, &order_on(M9, BUY, 1_000, IOC))).len(), 1);
    assert_eq!(storage::load_position(&mut ctx, ALICE, M9).unwrap().margin, 40_150_000);
    rates(&mut ctx, ALICE, 0, TAKER);
    let stop = placeAlgoOrderCall {
        algoType: 0,
        marketId: M9,
        side: SELL,
        orderType: crate::types::AlgoOrderType::StopMarket as u8,
        triggerPrice: 450,
        price: 0,
        quantity: 1_000,
        tif: 0,
        workingType: 0,
        clientAlgoId: FixedBytes::default(),
        flags: 1, // reduce-only
    };
    ok(&mut ctx, ALICE, &stop.abi_encode());
    set_wallet(&mut ctx, ALICE, 1_494_383);

    let logs = trade(&mut ctx, ALICE, BOB, SELL, REVIEW_QTY);
    assert_eq!(evs::<Trade>(&logs)[0].takerFee, 2_988_766);
    let p = position(&mut ctx, ALICE);
    assert_eq!((p.amount, p.margin), (-(CLOSE as i64), 146_449_534), "v44's split");
    assert_eq!(wallet(&mut ctx, ALICE), 1_494_383, "the wallet paid no closing share");

    storage::save_mark_price(&mut ctx, M9, 420).unwrap();
    assert!(evs::<Trade>(&ok(&mut ctx, BOB, &order_at(M9, BUY, 402, 1_000, GTC))).is_empty());
    let tick = updateIndexPriceCall { marketId: M9, indexPrice: 420, timestamp: 30 };
    let logs = ok(&mut ctx, ORACLE, &tick.abi_encode());
    assert_eq!(evs::<AlgoOrderTriggered>(&logs).len(), 1, "the stop fires");
    assert!(evs::<AlgoOrderCancelled>(&logs).is_empty(), "and is not cancelled (reason 10)");
    let t = evs::<Trade>(&logs);
    assert_eq!((t.len(), t[0].taker, t[0].price, t[0].takerFee), (1, ALICE, 402, 201_000));
    assert_eq!(storage::load_position(&mut ctx, ALICE, M9).unwrap().amount, 0, "flat");
    assert_eq!(wallet(&mut ctx, ALICE), 1_494_383 + 50_000 - 201_000);
}

/// The same fallback for a conditional on the FLIPPED market itself: ALICE, long 3_722, has a
/// reduce-only STOP_MARKET BUY of 3_722 at 0.0900 armed on market 8 — after the flip it protects
/// the new short, and when it fires it is gated on the available balance like any stop. The flip
/// takes v44's split (silo 149_139_424, the wallet untouched) although its wallet has the whole
/// 149_438 share of headroom.
#[test]
fn a_taker_flip_with_an_armed_stop_on_its_own_market_takes_v44s_split() {
    let mut ctx = fresh(false);
    trade(&mut ctx, ALICE, LP, BUY, CLOSE); // fee-free
    rates(&mut ctx, ALICE, 0, RATE);
    let stop = placeAlgoOrderCall {
        algoType: 0,
        marketId: M8,
        side: BUY,
        orderType: crate::types::AlgoOrderType::StopMarket as u8,
        triggerPrice: 900,
        price: 0,
        quantity: CLOSE,
        tif: 0,
        workingType: 0,
        clientAlgoId: FixedBytes::default(),
        flags: 1, // reduce-only
    };
    ok(&mut ctx, ALICE, &stop.abi_encode());
    set_wallet(&mut ctx, ALICE, i128::from(REVIEW_SHARE));

    trade(&mut ctx, ALICE, BOB, SELL, REVIEW_QTY);
    let p = position(&mut ctx, ALICE);
    assert_eq!((p.amount, p.margin), (-(CLOSE as i64), V44_SILO), "v44's split");
    assert_eq!(wallet(&mut ctx, ALICE), i128::from(REVIEW_SHARE));
}

/// TP/SL on an entry count like an armed conditional (v47): any later fill of the entry can arm it.
/// ALICE's flip takes v44's split when the flip order itself carries TP/SL, when a resting entry
/// of hers does on the flipped market, and when one does on another market. The same resting
/// orders without TP/SL leave headroom, so it is the flag that decides.
#[test]
fn a_taker_flip_next_to_an_entry_with_tpsl_takes_v44s_split() {
    use crate::interface::IPerpDex::placeOrderWithTpslCall;
    const M10: u64 = 10;
    let entry = |market_id: u64, side: u8, price: u64, quantity: u64, tif: u8, tp: u64, sl: u64| {
        placeOrderWithTpslCall {
            marketId: market_id,
            side,
            price,
            quantity,
            orderType: LIMIT,
            tif,
            clientOrderId: FixedBytes::default(),
            flags: 0,
            tpTriggerPrice: tp,
            slTriggerPrice: sl,
        }
        .abi_encode()
    };
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Where {
        ThisMarket,
        OtherMarket,
        TheFlip,
    }
    for at in [Where::ThisMarket, Where::OtherMarket, Where::TheFlip] {
        for tpsl in [false, true] {
            let mut ctx = fresh(false);
            add_m8_like(&mut ctx, M10);
            ok(&mut ctx, ALICE, &setLeverageCall { marketId: M10, leverage: 2 }.abi_encode());
            trade(&mut ctx, ALICE, LP, BUY, CLOSE); // fee-free
            rates(&mut ctx, ALICE, 0, RATE);
            let resting = match (at, tpsl) {
                (Where::ThisMarket, false) => Some(order_at(M8, SELL, 860, 1, GTC)),
                (Where::ThisMarket, true) => Some(entry(M8, SELL, 860, 1, GTC, 700, 0)),
                (Where::OtherMarket, false) => Some(order_at(M10, BUY, 780, 1, GTC)),
                (Where::OtherMarket, true) => Some(entry(M10, BUY, 780, 1, GTC, 0, 700)),
                (Where::TheFlip, _) => None,
            };
            if let Some(input) = resting {
                assert!(evs::<Trade>(&ok(&mut ctx, ALICE, &input)).is_empty());
            }
            set_wallet(&mut ctx, ALICE, 10 * i128::from(REVIEW_SHARE));
            if at == Where::TheFlip && tpsl {
                ok(&mut ctx, BOB, &order(BUY, REVIEW_QTY, GTC));
                let flip = entry(M8, SELL, PX, REVIEW_QTY, IOC, 700, 900);
                assert_eq!(evs::<Trade>(&ok(&mut ctx, ALICE, &flip)).len(), 1);
            } else {
                trade(&mut ctx, ALICE, BOB, SELL, REVIEW_QTY);
            }
            let p = position(&mut ctx, ALICE);
            assert_eq!(p.amount, -(CLOSE as i64));
            // With headroom to spare the wallet pays its whole share.
            let v45_silo = (REVIEW_SILO - (REVIEW_FEE - REVIEW_SHARE)) as i64;
            assert_eq!(p.margin, if tpsl { V44_SILO } else { v45_silo }, "{at:?}, TP/SL {tpsl}");
        }
    }
}

/// `R`'s margin term is over the SUM of both sides, `⌈(Bid + Ask) / L⌉`, not the larger side (fifth
/// review, nit): the sum is what falls on every fill, either side, which the reserve's proof
/// needs. ALICE rests a BID of 1 @ 0.0780 and an ASK of 1 @ 0.0830 on another market (flat
/// there): `Bid + Ask = 78_000 + 83_000`, so `R = ⌈161_000 / 2⌉ + ⌊161_000 × 10%⌋ = 80_500 +
/// 16_100 = 96_600` (with the larger side, 41_500 + 16_100 = 57_600). With 149_438 of headroom
/// the wallet pays `149_438 − 96_600 = 52_838` of the closing share and keeps 96_600.
#[test]
fn a_taker_flip_reserves_both_sides_of_a_two_sided_book() {
    const M10: u64 = 10;
    let mut ctx = fresh(false);
    add_m8_like(&mut ctx, M10);
    ok(&mut ctx, ALICE, &setLeverageCall { marketId: M10, leverage: LEVERAGE }.abi_encode());
    trade(&mut ctx, ALICE, LP, BUY, CLOSE); // market 8, fee-free
    rates(&mut ctx, ALICE, 0, RATE);
    assert!(evs::<Trade>(&ok(&mut ctx, ALICE, &order_at(M10, BUY, 780, 1, GTC))).is_empty());
    assert!(evs::<Trade>(&ok(&mut ctx, ALICE, &order_at(M10, SELL, 830, 1, GTC))).is_empty());
    let p10 = storage::load_position(&mut ctx, ALICE, M10).unwrap();
    assert_eq!((p10.total_buy_notional, p10.total_sell_notional), (78_000, 83_000));
    set_wallet(&mut ctx, ALICE, i128::from(REVIEW_SHARE));

    trade(&mut ctx, ALICE, BOB, SELL, REVIEW_QTY);
    assert_eq!(wallet(&mut ctx, ALICE), 96_600, "both sides' reserve kept back");
    assert_eq!(position(&mut ctx, ALICE).margin, (REVIEW_SILO - (REVIEW_FEE - 52_838)) as i64);
}

/// A CROSSING GTC flip whose remainder RESTS takes no wallet headroom (F1, second review): the rest
/// is decided after the fills gate, on `wallet − total_required`, and needs the remainder's own
/// lien (and open loss). ALICE sells 7_444 + `rest` GTC with `wallet` in her wallet: the split is
/// v44's — silo 149_139_424, wallet unchanged — and the remainder rests. cf7c65a3 refused it.
#[test]
fn a_crossing_gtc_flip_whose_remainder_rests_takes_v44s_split() {
    for (wallet_before, rest) in [(149_438, 1), (149_438, 3), (100_000, 1)] {
        let mut ctx = fresh(false);
        trade(&mut ctx, ALICE, LP, BUY, CLOSE);
        rates(&mut ctx, ALICE, 0, RATE);
        set_wallet(&mut ctx, ALICE, wallet_before);
        assert!(evs::<Trade>(&ok(&mut ctx, BOB, &order(BUY, REVIEW_QTY, GTC))).is_empty());

        let logs = ok(&mut ctx, ALICE, &order(SELL, REVIEW_QTY + rest, GTC));
        let t = evs::<Trade>(&logs);
        assert_eq!((t.len(), t[0].quantity, t[0].takerFee), (1, REVIEW_QTY, REVIEW_FEE));
        let p = position(&mut ctx, ALICE);
        let case = format!("{wallet_before}/{rest}");
        assert_eq!((p.amount, p.margin), (-(CLOSE as i64), V44_SILO), "{case}");
        assert_eq!(wallet(&mut ctx, ALICE), wallet_before, "{case}: the wallet paid nothing");
        assert_eq!(p.total_sell_qty, rest, "{case}: the remainder rests");
    }
}

/// The taker's `i64::MAX` bound: `finalize_apply` debits `total_required` through `debit_perp`,
/// which refuses past `i64::MAX`, so the pre-write check does too. On a market priced at
/// 4_611_686_018_427 (0 / 0 decimals) ALICE, at leverage 1 with a wallet of 10^20, reverses a long
/// of 1 by selling 3 at 1_000 ppm: the new short's silo is 9_223_372_036_854_000_000, 775_807 short
/// of `i64::MAX`. The wallet pays only the 775_807 that keeps `total_required` at exactly
/// `i64::MAX`; the silo pays the rest. Without the bound the order would be refused, which v44
/// (the whole fee from the silo) filled.
#[test]
fn a_taker_flip_at_the_i64_edge_keeps_the_debit_representable() {
    const M7: u64 = 7;
    const P: u64 = 4_611_686_018_427;
    let mut ctx = fresh(false);
    let market = Market {
        market_id: M7,
        base_decimals: 0,
        price_decimals: 0,
        max_quantity: 10,
        max_price: P,
        mark_price: P,
        ..m8()
    };
    crate::tests::save_live_market(&mut ctx, &market).unwrap();
    for u in [ALICE, BOB, LP] {
        set_wallet(&mut ctx, u, 100_000_000_000_000_000_000);
    }
    let at = |side: u8, qty: u64, tif: u8| {
        placeOrderCall {
            marketId: M7,
            side,
            price: P,
            quantity: qty,
            orderType: LIMIT,
            tif,
            clientOrderId: FixedBytes::default(),
            flags: 0,
        }
        .abi_encode()
    };
    ok(&mut ctx, LP, &at(SELL, 1, GTC));
    assert_eq!(evs::<Trade>(&ok(&mut ctx, ALICE, &at(BUY, 1, IOC))).len(), 1);
    rates(&mut ctx, ALICE, 0, 1_000);
    ok(&mut ctx, BOB, &at(BUY, 1, GTC));
    ok(&mut ctx, LP, &at(BUY, 2, GTC));
    let om: u64 = 2 * P * 1_000_000;
    let fee: u64 = 3 * P * 1_000_000 / 1_000;
    assert_eq!((om, i64::MAX as u64 - om), (9_223_372_036_854_000_000, 775_807));
    let wallet_before = wallet(&mut ctx, ALICE);
    let silo_before = storage::load_position(&mut ctx, ALICE, M7).unwrap().margin;

    let logs = ok(&mut ctx, ALICE, &at(SELL, 3, IOC));
    assert_eq!(evs::<Trade>(&logs).len(), 2);
    let p = storage::load_position(&mut ctx, ALICE, M7).unwrap();
    assert_eq!(p.amount, -2);
    let wallet_part = i64::MAX as u64 - om;
    assert_eq!(p.margin, (om - (fee - wallet_part)) as i64, "the silo pays all but 775_807");
    assert_eq!(
        wallet(&mut ctx, ALICE),
        wallet_before + i128::from(silo_before) - i128::from(i64::MAX),
        "total_required = i64::MAX exactly"
    );
}

// ── (b) the maker flip: v44's split, exactly ──────────────────────────────────────────────────

/// (b) THE DEVNET CASE AS A MAKER — the known limitation (fourth review: a maker keeps v44's).
/// BOB, ISOLATED long 3_722 at 2x with a 500 ppm maker rate, rests a SELL of 3_726 and ALICE takes
/// it: the new 4-unit short's margin would pay the whole 149_598 fee (11_002 left, under its
/// maintenance), so K9 refuses the fill — the order is cancelled `MakerInsolvent` (reason 2) and
/// ALICE's IOC fills nothing, exactly as under v44.
#[test]
fn an_isolated_maker_flip_with_a_tiny_opening_leg_is_still_cancelled_as_in_v44() {
    let mut ctx = fresh(false);
    rates(&mut ctx, BOB, RATE as i64, 0);
    trade(&mut ctx, BOB, LP, BUY, CLOSE);
    let before = (position(&mut ctx, BOB), wallet(&mut ctx, BOB));
    assert!(evs::<Trade>(&ok(&mut ctx, BOB, &order(SELL, FLIP, GTC))).is_empty());

    let logs = ok(&mut ctx, ALICE, &order(BUY, FLIP, IOC));
    assert!(evs::<Trade>(&logs).is_empty(), "nothing fills");
    let c = evs::<OrderCancelled>(&logs);
    assert_eq!((c.len(), c[0].user, c[0].reason), (1, BOB, 2), "cancelled MakerInsolvent");
    assert_eq!((position(&mut ctx, BOB), wallet(&mut ctx, BOB)), before);
}

/// A taker flip against a maker flip, each by its own rule: ALICE (taker, long 3_722) sells 7_444
/// into BOB's (maker, short 3_722) bid — a big new leg on both sides, so neither is starved. ALICE
/// pays only the opening half-share from her new silo (149_288_862); BOB keeps v44's split, the
/// whole fee from his (149_139_424).
#[test]
fn a_fill_that_flips_both_sides_splits_the_takers_fee_and_keeps_the_makers_v44() {
    let mut ctx = fresh(false);
    trade(&mut ctx, ALICE, BOB, BUY, CLOSE); // ALICE long 3_722, BOB short 3_722, fee-free
    rates(&mut ctx, ALICE, 0, RATE);
    rates(&mut ctx, BOB, RATE as i64, 0);
    let (a0, b0) = (money(&mut ctx, ALICE), money(&mut ctx, BOB));

    let logs = trade(&mut ctx, ALICE, BOB, SELL, REVIEW_QTY);
    let t = &evs::<Trade>(&logs)[0];
    assert_eq!((t.takerFee, t.makerFee), (REVIEW_FEE, REVIEW_FEE as i64));
    let (pa, pb) = (position(&mut ctx, ALICE), position(&mut ctx, BOB));
    assert_eq!((pa.amount, pb.amount), (-(CLOSE as i64), CLOSE as i64));
    assert_eq!(pa.margin, (REVIEW_SILO - REVIEW_SHARE) as i64, "taker: the pro-rata split");
    assert_eq!(pb.margin, V44_SILO, "maker: v44's split");
    for (u, before) in [(ALICE, a0), (BOB, b0)] {
        let (w1, m1) = money(&mut ctx, u);
        assert_eq!((w1 + m1) - (before.0 + before.1), -i128::from(REVIEW_FEE), "{u}");
    }
}

/// Every maker flip settles at v44's split, sampled through the shell: BOB, ISOLATED long `c` at 2x
/// (fee-free, silo `c × 40_150`), rests a SELL of `c + o` at maker rate `r` with `h` in his wallet;
/// ALICE (rate 0) takes it. Expected, from v44's formulas alone: cash at hand `h + silo`, M1
/// `om = min(o × 40_150, cash)`, fee `⌊(c + o) × 80_300 × r / 10^6⌋`, `from_margin = min(fee, om)`;
/// the fill if K9 passes on `om − from_margin`, else the order cancelled (reason 2), nothing moved.
#[test]
fn every_maker_flip_settles_at_v44s_split() {
    let mut s = 0x0044_0045;
    let (mut filled, mut cancelled) = (0, 0);
    for _ in 0..60 {
        let c = 1 + next(&mut s) % 5_000;
        let o = 1 + next(&mut s) % 5_000;
        let h: i128 = match next(&mut s) % 3 {
            0 => 0,
            1 => i128::from(next(&mut s) % 300_000),
            _ => 1_000_000_000,
        };
        let r = [0u64, 100, 500, 2_000, 5_000][(next(&mut s) % 5) as usize];
        let mut ctx = fresh(false);
        trade(&mut ctx, BOB, LP, BUY, c);
        rates(&mut ctx, BOB, r as i64, 0);
        let silo = c * 40_150;
        assert_eq!(position(&mut ctx, BOB).margin, silo as i64);
        assert!(evs::<Trade>(&ok(&mut ctx, BOB, &order(SELL, c + o, GTC))).is_empty());
        set_wallet(&mut ctx, BOB, h);

        let cash = h + i128::from(silo);
        let om = u64::try_from(i128::from(o * 40_150).min(cash)).unwrap();
        let fee = (c + o) * 80_300 * r / 1_000_000;
        let from_margin = fee.min(om);
        let silo_after = om - from_margin;
        let k9 = crate::math::is_above_maintenance_margin(
            &MarginTiers::default(),
            PX,
            -(o as i64),
            (o * 80_300) as i64,
            silo_after as i64,
            BASE_DECIMALS,
            PRICE_DECIMALS,
        )
        .unwrap();
        let case = format!("c {c} o {o} h {h} r {r}");
        let logs = ok(&mut ctx, ALICE, &order(BUY, c + o, IOC));
        if k9 {
            filled += 1;
            assert_eq!(evs::<Trade>(&logs).len(), 1, "{case}");
            let p = position(&mut ctx, BOB);
            assert_eq!((p.amount, p.margin), (-(o as i64), silo_after as i64), "{case}");
            let w = cash - i128::from(om) - i128::from(fee - from_margin);
            assert_eq!(wallet(&mut ctx, BOB), w, "{case}");
        } else {
            cancelled += 1;
            assert!(evs::<Trade>(&logs).is_empty(), "{case}");
            assert_eq!(evs::<OrderCancelled>(&logs)[0].reason, 2, "{case}");
            assert_eq!(position(&mut ctx, BOB).margin, silo as i64, "{case}");
        }
    }
    assert!(filled > 0 && cancelled > 0, "both outcomes sampled: {filled} / {cancelled}");
}

/// The reviewers' maker repros, each at v44's outcome. BOB is ISOLATED long 3_722 (fee-free, silo
/// 149_438_300) at 500 ppm, and his flip SELL of 7_444 is taken by ALICE:
///
/// * headroom 0 / 100_000 / 149_438 / 1_000_000: silo 149_139_424, the wallet untouched;
/// * a second SELL of 1 at the same price, wallet 149_438, ALICE buys 7_445: wallet 109_288, silo
///   149_179_534 (never −40);
/// * one SELL of 7_445, filled 7_444 then 1: wallet 149_438, then 109_288.
#[test]
fn the_reviewers_maker_repros_settle_as_in_v44() {
    for headroom in [0, 100_000, REVIEW_SHARE as i128, 1_000_000] {
        let mut ctx = fresh(false);
        trade(&mut ctx, BOB, LP, BUY, CLOSE);
        rates(&mut ctx, BOB, RATE as i64, 0);
        assert!(evs::<Trade>(&ok(&mut ctx, BOB, &order(SELL, REVIEW_QTY, GTC))).is_empty());
        set_wallet(&mut ctx, BOB, headroom);
        assert_eq!(evs::<Trade>(&ok(&mut ctx, ALICE, &order(BUY, REVIEW_QTY, IOC))).len(), 1);
        let p = position(&mut ctx, BOB);
        assert_eq!((p.amount, p.margin), (-(CLOSE as i64), V44_SILO), "{headroom}");
        assert_eq!(wallet(&mut ctx, BOB), headroom, "{headroom}");
    }

    let mut ctx = fresh(false);
    trade(&mut ctx, BOB, LP, BUY, CLOSE);
    rates(&mut ctx, BOB, RATE as i64, 0);
    assert!(evs::<Trade>(&ok(&mut ctx, BOB, &order(SELL, REVIEW_QTY, GTC))).is_empty());
    assert!(evs::<Trade>(&ok(&mut ctx, BOB, &order(SELL, 1, GTC))).is_empty());
    set_wallet(&mut ctx, BOB, 149_438);
    assert_eq!(evs::<Trade>(&ok(&mut ctx, ALICE, &order(BUY, REVIEW_QTY + 1, IOC))).len(), 2);
    assert_eq!(position(&mut ctx, BOB).margin, V44_SILO + 40_150 - 40);
    assert_eq!(wallet(&mut ctx, BOB), 109_288);

    let mut ctx = fresh(false);
    trade(&mut ctx, BOB, LP, BUY, CLOSE);
    rates(&mut ctx, BOB, RATE as i64, 0);
    assert!(evs::<Trade>(&ok(&mut ctx, BOB, &order(SELL, REVIEW_QTY + 1, GTC))).is_empty());
    set_wallet(&mut ctx, BOB, 149_438);
    assert_eq!(evs::<Trade>(&ok(&mut ctx, ALICE, &order(BUY, REVIEW_QTY, IOC))).len(), 1);
    assert_eq!(wallet(&mut ctx, BOB), 149_438);
    assert_eq!(evs::<Trade>(&ok(&mut ctx, ALICE, &order(BUY, 1, IOC))).len(), 1);
    assert_eq!(wallet(&mut ctx, BOB), 109_288);
}

/// The third review's maker repros with orders on ANOTHER market, at v44's outcome: (A) an
/// ISOLATED short of 1_000 with a SELL of 1 on market 9 — the flip leaves the wallet at 149_438,
/// the market-9 fill at 109_288; (B) a BUY of 3 on market 9 and no position there — the flip leaves
/// 149_438 and the bid fills (silo 120_330, wallet 28_988). And the market maker's m8 flip with a
/// far second bid: still cancelled reason 2 (the known limitation).
#[test]
fn maker_flips_next_to_other_orders_settle_as_in_v44() {
    const M9: u64 = 9;
    // (A)
    let mut ctx = fresh(false);
    add_m8_like(&mut ctx, M9);
    ok(&mut ctx, BOB, &setLeverageCall { marketId: M9, leverage: LEVERAGE }.abi_encode());
    ok(&mut ctx, LP, &order_on(M9, BUY, 1_000, GTC));
    assert_eq!(evs::<Trade>(&ok(&mut ctx, BOB, &order_on(M9, SELL, 1_000, IOC))).len(), 1);
    trade(&mut ctx, BOB, LP, BUY, CLOSE);
    rates(&mut ctx, BOB, RATE as i64, 0);
    assert!(evs::<Trade>(&ok(&mut ctx, BOB, &order_on(M9, SELL, 1, GTC))).is_empty());
    assert!(evs::<Trade>(&ok(&mut ctx, BOB, &order(SELL, REVIEW_QTY, GTC))).is_empty());
    set_wallet(&mut ctx, BOB, 149_438);
    assert_eq!(evs::<Trade>(&ok(&mut ctx, ALICE, &order(BUY, REVIEW_QTY, IOC))).len(), 1);
    assert_eq!((wallet(&mut ctx, BOB), position(&mut ctx, BOB).margin), (149_438, V44_SILO));
    assert_eq!(evs::<Trade>(&ok(&mut ctx, ALICE, &order_on(M9, BUY, 1, IOC))).len(), 1);
    assert_eq!(wallet(&mut ctx, BOB), 109_288);
    // (B)
    let mut ctx = fresh(false);
    add_m8_like(&mut ctx, M9);
    ok(&mut ctx, BOB, &setLeverageCall { marketId: M9, leverage: LEVERAGE }.abi_encode());
    trade(&mut ctx, BOB, LP, BUY, CLOSE);
    rates(&mut ctx, BOB, RATE as i64, 0);
    assert!(evs::<Trade>(&ok(&mut ctx, BOB, &order_on(M9, BUY, 3, GTC))).is_empty());
    assert!(evs::<Trade>(&ok(&mut ctx, BOB, &order(SELL, REVIEW_QTY, GTC))).is_empty());
    set_wallet(&mut ctx, BOB, 149_438);
    assert_eq!(evs::<Trade>(&ok(&mut ctx, ALICE, &order(BUY, REVIEW_QTY, IOC))).len(), 1);
    assert_eq!(wallet(&mut ctx, BOB), 149_438);
    assert_eq!(evs::<Trade>(&ok(&mut ctx, LP, &order_on(M9, SELL, 3, IOC))).len(), 1);
    let p9 = storage::load_position(&mut ctx, BOB, M9).unwrap();
    assert_eq!((p9.amount, p9.margin, wallet(&mut ctx, BOB)), (3, 120_330, 28_988));
    // The market maker's m8 flip with a far 1-unit bid.
    let mut ctx = fresh(false);
    rates(&mut ctx, BOB, RATE as i64, 0);
    trade(&mut ctx, BOB, LP, BUY, CLOSE);
    assert!(evs::<Trade>(&ok(&mut ctx, BOB, &order_at(M8, BUY, 700, 1, GTC))).is_empty());
    assert!(evs::<Trade>(&ok(&mut ctx, BOB, &order(SELL, FLIP, GTC))).is_empty());
    let logs = ok(&mut ctx, ALICE, &order(BUY, FLIP, IOC));
    assert!(evs::<Trade>(&logs).is_empty());
    assert_eq!(evs::<OrderCancelled>(&logs)[0].reason, 2, "cancelled MakerInsolvent, as in v44");
}

/// The second and third reviews' maker repros on accounts with CROSS exposure, at v44's outcome:
/// a CROSSED long of 100 at 3x with `E − Σ_C MM = 100_000` (the account stays 100_000 above
/// maintenance), and one in a band whose maintenance exceeds its initial margin with the wallet at
/// `Σ_C MM + 50_000` (it stays 50_000 above). The silo pays the whole fee both times.
#[test]
fn maker_flips_with_cross_exposure_settle_as_in_v44() {
    const M9: u64 = 9;
    for tier_move in [false, true] {
        let mut ctx = fresh(false);
        add_m8_like(&mut ctx, M9);
        cross_long(&mut ctx, BOB, M9, 100);
        if tier_move {
            let tiers = MarginTiers::from_tiers(&[
                MarginTier { lower_bound_notional: 0, max_leverage: 3, maint_margin_rate_ppm: 0 },
                MarginTier {
                    lower_bound_notional: 1_000_000,
                    max_leverage: 1,
                    maint_margin_rate_ppm: 499_999,
                },
            ])
            .unwrap();
            let m9 = Market { market_id: M9, tiers, ..m8() };
            crate::tests::save_live_market(&mut ctx, &m9).unwrap();
        }
        trade(&mut ctx, BOB, LP, BUY, CLOSE);
        rates(&mut ctx, BOB, RATE as i64, 0);
        assert!(evs::<Trade>(&ok(&mut ctx, BOB, &order(SELL, REVIEW_QTY, GTC))).is_empty());
        let mm = crate::margin::view::cross_fold_checked(&mut ctx, BOB, None, None, None)
            .unwrap()
            .cross_mm;
        let slack = if tier_move { 50_000 } else { 100_000 };
        set_wallet(&mut ctx, BOB, mm + slack);

        assert_eq!(evs::<Trade>(&ok(&mut ctx, ALICE, &order(BUY, REVIEW_QTY, IOC))).len(), 1);
        assert_eq!(position(&mut ctx, BOB).margin, V44_SILO, "{tier_move}: v44's split");
        assert_eq!(wallet(&mut ctx, BOB), mm + slack);
        let f = crate::margin::view::cross_fold_checked(&mut ctx, BOB, None, None, None).unwrap();
        assert_eq!(f.e - f.cross_mm, slack, "{tier_move}");
    }
}

/// The fourth review's repro 1, as the maker it was written for, at v44's outcome: BOB (maker
/// 500 ppm) is ISOLATED long 3_722 on market 8 with a resting flip SELL of 7_444; CROSSED long 100
/// on market 9 marked to double (+8_030_000) and long 100 on market 11 marked down to 0.0592
/// (−2_110_000) with a resting CROSSED SELL of 100 at 0.0592; and an ISOLATED BUY of 3 on market
/// 10. His wallet is 2_246_302 (the third review's reserve, 2_096_864, plus the 149_438 share).
/// ALICE takes the flip: v44's split, the wallet untouched. She lifts the market-11 sell: the cross
/// loss and its 2_960 fee leave 133_342 (at 75c811a5 the flip had paid the share out of the wallet
/// and this left −16_096). LP sells 3 into the market-10 bid: it fills, silo 120_330, wallet
/// 12_892 (at 75c811a5 it was cancelled reason 2).
#[test]
fn the_fourth_reviews_maker_repro_settles_as_in_v44() {
    const M9: u64 = 9;
    const M10: u64 = 10;
    const M11: u64 = 11;
    let mut ctx = fresh(false);
    for m in [M9, M10, M11] {
        add_m8_like(&mut ctx, m);
    }
    cross_long(&mut ctx, BOB, M9, 100);
    cross_long(&mut ctx, BOB, M11, 100);
    storage::save_mark_price(&mut ctx, M9, 2 * PX).unwrap();
    storage::save_mark_price(&mut ctx, M11, 592).unwrap();
    ok(&mut ctx, BOB, &setLeverageCall { marketId: M10, leverage: LEVERAGE }.abi_encode());
    trade(&mut ctx, BOB, LP, BUY, CLOSE); // market 8, fee-free
    rates(&mut ctx, BOB, RATE as i64, 0);
    assert!(evs::<Trade>(&ok(&mut ctx, BOB, &order_at(M11, SELL, 592, 100, GTC))).is_empty());
    assert!(evs::<Trade>(&ok(&mut ctx, BOB, &order_on(M10, BUY, 3, GTC))).is_empty());
    assert!(evs::<Trade>(&ok(&mut ctx, BOB, &order(SELL, REVIEW_QTY, GTC))).is_empty());
    set_wallet(&mut ctx, BOB, 2_246_302);

    assert_eq!(evs::<Trade>(&ok(&mut ctx, ALICE, &order(BUY, REVIEW_QTY, IOC))).len(), 1);
    assert_eq!(position(&mut ctx, BOB).margin, V44_SILO, "v44's split");
    assert_eq!(wallet(&mut ctx, BOB), 2_246_302);
    let t = evs::<Trade>(&ok(&mut ctx, ALICE, &order_at(M11, BUY, 592, 100, IOC)));
    assert_eq!((t.len(), t[0].makerFee), (1, 2_960));
    assert_eq!(wallet(&mut ctx, BOB), 133_342);
    let logs = ok(&mut ctx, LP, &order_on(M10, SELL, 3, IOC));
    assert!(evs::<OrderCancelled>(&logs).is_empty(), "the bid is not cancelled");
    let p10 = storage::load_position(&mut ctx, BOB, M10).unwrap();
    assert_eq!((p10.amount, p10.margin, wallet(&mut ctx, BOB)), (3, 120_330, 12_892));
}

// ── (c) a pure open and a pure close: the old rule's numbers ─────────────────────────────────

/// (c) End to end on market 8 with both rates at 500 ppm: a pure taker open and a pure maker open
/// (the fee out of the new margin, the wallet funding only the margin), then a pure taker close
/// and a pure maker close (the whole fee from the wallet) — every balance exactly what the old
/// `min(fee, opening_margin)` rule produced.
#[test]
fn a_pure_open_and_a_pure_close_settle_exactly_as_before() {
    let mut ctx = fresh(false);
    rates(&mut ctx, ALICE, RATE as i64, RATE);
    rates(&mut ctx, BOB, RATE as i64, RATE);
    let open_fee = fee(CLOSING_VALUE); // 149_438
    let open_margin = CLOSING_VALUE / LEVERAGE; // 149_438_300
    let old = split_v44(open_fee, open_margin);
    assert_eq!(old, FeeSplit { from_margin: open_fee, from_wallet: 0 });

    // Pure opens: ALICE takes BOB's ask — ALICE long (taker), BOB short (maker).
    let (a0, b0) = (wallet(&mut ctx, ALICE), wallet(&mut ctx, BOB));
    trade(&mut ctx, ALICE, BOB, BUY, CLOSE);
    for (u, w) in [(ALICE, a0), (BOB, b0)] {
        assert_eq!(position(&mut ctx, u).margin, (open_margin - old.from_margin) as i64, "{u}");
        assert_eq!(wallet(&mut ctx, u), w - i128::from(open_margin + old.from_wallet), "{u}");
    }

    // Pure closes: ALICE sells into BOB's bid — both flat again, at the entry price (no PnL).
    let (a1, b1) = (money(&mut ctx, ALICE), money(&mut ctx, BOB));
    trade(&mut ctx, ALICE, BOB, SELL, CLOSE);
    let close = split_v44(open_fee, 0);
    assert_eq!(close, FeeSplit { from_margin: 0, from_wallet: open_fee });
    for (u, (w, m)) in [(ALICE, a1), (BOB, b1)] {
        let p = position(&mut ctx, u);
        assert_eq!((p.amount, p.margin), (0, 0), "{u}");
        assert_eq!(wallet(&mut ctx, u), w + m - i128::from(close.from_wallet), "{u}");
    }
}

// ── (d) a crossed flip: unchanged, and the isolated one next to it ───────────────────────────

/// (d) The two-sided 7_444 reversal with both positions CROSSED: there is no silo, so
/// `opening_margin` is 0 and each WHOLE fee comes out of its wallet — exactly as under v44
/// (`min(fee, 0)`). Next to it the same reversal ISOLATED: the taker pays its opening half-share
/// from the new silo and the closing half from the wallet; the maker keeps v44's split.
#[test]
fn a_crossed_flip_is_unchanged_and_differs_from_the_isolated_one() {
    let flip = |crossed: bool| {
        let mut ctx = fresh(crossed);
        trade(&mut ctx, ALICE, BOB, BUY, CLOSE);
        rates(&mut ctx, ALICE, 0, RATE);
        rates(&mut ctx, BOB, RATE as i64, 0);
        let (a0, b0) = (money(&mut ctx, ALICE), money(&mut ctx, BOB));
        trade(&mut ctx, ALICE, BOB, SELL, REVIEW_QTY);
        let (a1, b1) = (money(&mut ctx, ALICE), money(&mut ctx, BOB));
        let (pa, pb) = (position(&mut ctx, ALICE), position(&mut ctx, BOB));
        assert_eq!((pa.amount, pb.amount), (-(CLOSE as i64), CLOSE as i64));
        (a0, a1, b0, b1)
    };

    let (a0, a1, b0, b1) = flip(true);
    for (u, (w0, m0), (w1, m1)) in [(ALICE, a0, a1), (BOB, b0, b1)] {
        assert_eq!((m0, m1), (0, 0), "{u}: a crossed position holds no margin");
        assert_eq!(w1 - w0, -i128::from(REVIEW_FEE), "{u}: the whole fee from the wallet");
    }

    let (a0, a1, _, b1) = flip(false);
    assert_eq!(a1.1, i128::from(REVIEW_SILO - REVIEW_SHARE), "the isolated taker's split");
    assert_eq!(a1.0 - a0.0, a0.1 - i128::from(REVIEW_SILO) - i128::from(REVIEW_FEE - REVIEW_SHARE));
    assert_eq!(b1.1, i128::from(V44_SILO), "the isolated maker: v44's split");
}
