//! **v45 — the isolated-flip fee split** (`docs/perpdex-v45-flip-fee.md`, owner decision
//! 2026-12-14), through the full call shell.
//!
//! On a fill that CLOSES a position and OPENS the opposite side, the fee is charged on the full
//! notional `closing_value + opening_value`, and the margin the opening leg funds pays only that
//! leg's pro-rata share of it:
//!
//! ```text
//! from_margin = min(⌊fee × opening_value / (closing_value + opening_value)⌋, opening_margin)
//! from_wallet = fee − from_margin
//! ```
//!
//! The rule before v45 was `from_margin = min(fee, opening_margin)`. The devnet case that exposed
//! it (market 8, base decimals 0, price decimals 4): an ISOLATED long of 3_722 at 2x, taker fee
//! 500 ppm, an IOC SELL of 3_726 @ 0.0803. Closing ≈ $298.88, opening ≈ $0.32, fee ≈ $0.1496: the
//! new 4-unit short's margin ≈ $0.16 fell to ≈ $0.01, under its ≈ $0.05 maintenance, and K9 refused
//! the order ("placeOrder: open would breach maintenance margin") with $2.7M in the wallet.
//!
//! * (a) that taker flip now fills, and the split is the formula, floor included;
//! * (b) the same flip as a MAKER (its own charge) — it used to be cancelled `MakerInsolvent`;
//! * (c) a pure open and a pure close settle exactly as under the old rule;
//! * (d) a CROSSED flip is unchanged (no silo: the whole fee from the wallet), next to the isolated
//!   one for contrast.
//!
//! Every number below is derived here from the market's integers, not read back from the engine.

use alloy_sol_types::{SolCall, SolEvent};
use context::{BlockEnv, CfgEnv, Context, ContextTr, Journal, JournalTr, TxEnv};
use database::InMemoryDB;
use primitives::{address, hardfork::SpecId, Address, FixedBytes, U256};

use crate::call::PerpOutput;
use crate::interface::IPerpDex::{
    placeOrderCall, setLeverageCall, setMarginTypeCall, OrderCancelled, Trade,
};
use crate::trading::settlement::{split_fee, split_maker_fee, FeeSplit};
use crate::types::{MarginTiers, Market, PerpPosition, UserFeeRates};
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
        split_fee(FLIP_FEE, CLOSING_VALUE, OPENING_VALUE, OPENING_MARGIN),
        FeeSplit { from_margin: 160, from_wallet: 149_438 },
        "m8: the opening leg's ⌊160.599…⌋ from the margin, the rest from the wallet"
    );
    // The share is capped at the margin the leg funded (an M1-short maker silo, say).
    assert_eq!(
        split_fee(FLIP_FEE, CLOSING_VALUE, OPENING_VALUE, 100),
        FeeSplit { from_margin: 100, from_wallet: FLIP_FEE - 100 }
    );
    // Half and half, odd fee: the margin's half is floored, the wallet takes the remainder.
    assert_eq!(split_fee(7, 50, 50, 1_000), FeeSplit { from_margin: 3, from_wallet: 4 });
    // A crossed fill funds nothing: the whole fee from the wallet, as before v45.
    assert_eq!(split_fee(FLIP_FEE, CLOSING_VALUE, OPENING_VALUE, 0), split_v44(FLIP_FEE, 0));

    // The formula, sampled, against an independent statement of it: `from_margin` is the largest
    // `m ≤ opening_margin` with `m × notional ≤ fee × opening_value`, and the parts sum to the fee.
    let mut s = 0x5eed_0045;
    for _ in 0..200_000 {
        let (fee, cv, ov, om) = (sample(&mut s), sample(&mut s), sample(&mut s), sample(&mut s));
        let got = split_fee(fee, cv, ov, om);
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
        assert_eq!(split_fee(fee, 0, v, om), split_v44(fee, om), "pure open: {fee} {v} {om}");
        assert_eq!(split_fee(fee, v, 0, 0), split_v44(fee, 0), "pure close: {fee} {v}");
    }
    for fee in [0, 1, u64::MAX] {
        for om in [0, 1, u64::MAX] {
            assert_eq!(split_fee(fee, 0, 0, om), split_v44(fee, om));
            assert_eq!(split_fee(fee, 0, u64::MAX, om), split_v44(fee, om));
        }
    }
}

/// The MAKER's split ([`split_maker_fee`], v45 review option (b)) at the unit level: the wallet
/// pays the v45 part only out of its HEADROOM `max(0, cash_at_hand − opening_margin)`, the margin
/// the rest up to the opening margin, and any residue falls to the wallet as before v45.
///
/// * no headroom ⇒ v44's split exactly; headroom for the whole v45 wallet part ⇒ [`split_fee`]'s
///   exactly;
/// * the wallet the fill leaves (`cash − opening_margin − from_wallet`) is never more negative than
///   v44 left it — v45 opens no negative-wallet route;
/// * a CROSSED fill or a pure close (`opening_margin == 0`) pays the whole fee from the wallet, and
///   a pure open is v44's whatever the headroom.
#[test]
fn split_maker_fee_pays_from_the_wallet_only_out_of_its_headroom() {
    // The reviewer's case: a flip of 7_444 closing 3_722 into an equal opening leg at 2x, cash at
    // hand exactly the new silo (the close proceeds, with an empty wallet before).
    let (cv, ov) = (value_m8(3_722), value_m8(3_722));
    let fee = (cv + ov) * RATE / 1_000_000; // 298_876
    let om = ov / LEVERAGE; // 149_438_300
    assert_eq!((fee, om), (298_876, 149_438_300));
    let at = |headroom: i128| split_maker_fee(fee, cv, ov, om, i128::from(om) + headroom);
    assert_eq!(at(0), split_v44(fee, om), "no headroom: v44, the silo carries the whole fee");
    assert_eq!(at(0), FeeSplit { from_margin: 298_876, from_wallet: 0 });
    assert_eq!(at(100_000), FeeSplit { from_margin: 198_876, from_wallet: 100_000 });
    assert_eq!(at(149_438), split_fee(fee, cv, ov, om), "headroom for the whole share: v45");
    assert_eq!(at(149_438), FeeSplit { from_margin: 149_438, from_wallet: 149_438 });
    assert_eq!(at(1_000_000), split_fee(fee, cv, ov, om));
    // The m8 case has headroom for its whole share, so the cap leaves it alone.
    assert_eq!(
        split_maker_fee(FLIP_FEE, CLOSING_VALUE, OPENING_VALUE, OPENING_MARGIN, 1 << 40),
        split_fee(FLIP_FEE, CLOSING_VALUE, OPENING_VALUE, OPENING_MARGIN)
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
        let got = split_maker_fee(fee, cv, ov, om, cash);
        let (old, plain) = (split_v44(fee, om), split_fee(fee, cv, ov, om));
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
    }
}

/// The admin, market 8, $2.7M for ALICE, BOB and LP, ALICE and BOB at 2x — ISOLATED unless
/// `crossed`, in which case both are set CROSSED through the shell. Fees: none yet.
fn fresh(crossed: bool) -> TestCtx {
    let mut ctx = make_ctx();
    storage::save_admin(&mut ctx, ADMIN).unwrap();
    storage::save_market(&mut ctx, &m8()).unwrap();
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
    placeOrderCall {
        marketId: M8,
        side,
        price: PX,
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
    // The close is at its entry price: no PnL, the whole old margin comes back, then the wallet
    // funds the new leg and the rest of the fee.
    let from_wallet = FLIP_FEE - OPENING_SHARE;
    assert_eq!(from_wallet, 149_438);
    assert_eq!(
        wallet(&mut ctx, ALICE),
        w0 + m0 - i128::from(OPENING_MARGIN) - i128::from(from_wallet)
    );
    // Conservation: the user is down exactly the fee, and the recipient holds it.
    let (w1, m1) = money(&mut ctx, ALICE);
    assert_eq!((w1 + m1) - (w0 + m0), -i128::from(FLIP_FEE));
    assert_eq!(wallet(&mut ctx, ADMIN) - admin0, i128::from(FLIP_FEE), "BOB pays no maker fee");
}

// ── (b) the maker flip ────────────────────────────────────────────────────────────────────────

/// (b) The same flip by a MAKER: BOB, ISOLATED long 3_722 at 2x with a 500 ppm maker rate, rests
/// a SELL of 3_726 and ALICE takes it. The maker's K9 used to refuse the fill — the order was
/// cancelled `MakerInsolvent` and ALICE's IOC expired with nothing filled. It fills now, and the
/// maker's charge splits by the same formula.
#[test]
fn an_isolated_maker_flip_with_a_tiny_opening_leg_pays_only_its_share_from_the_new_margin() {
    let mut ctx = fresh(false);
    rates(&mut ctx, BOB, RATE as i64, 0);
    trade(&mut ctx, BOB, LP, BUY, CLOSE); // BOB long 3_722 (as a taker, at rate 0)
    let (w0, m0) = money(&mut ctx, BOB);
    let admin0 = wallet(&mut ctx, ADMIN);

    let logs = trade(&mut ctx, ALICE, BOB, BUY, FLIP);
    assert!(evs::<OrderCancelled>(&logs).is_empty(), "the maker is no longer cancelled insolvent");
    assert_eq!(evs::<Trade>(&logs)[0].makerFee, FLIP_FEE as i64, "the maker's whole-order charge");

    let p = position(&mut ctx, BOB);
    assert_eq!((p.amount, p.v_quote_balance), (-(OPEN as i64), OPENING_VALUE as i64));
    assert_eq!(p.margin, (OPENING_MARGIN - OPENING_SHARE) as i64);
    assert_eq!(
        wallet(&mut ctx, BOB),
        w0 + m0 - i128::from(OPENING_MARGIN) - i128::from(FLIP_FEE - OPENING_SHARE)
    );
    let (w1, m1) = money(&mut ctx, BOB);
    assert_eq!((w1 + m1) - (w0 + m0), -i128::from(FLIP_FEE));
    assert_eq!(wallet(&mut ctx, ADMIN) - admin0, i128::from(FLIP_FEE), "ALICE pays no taker fee");
}

/// (a) + (b) in ONE fill: both sides flip at once (ALICE long → short as the taker, BOB short →
/// long as the maker), each paying its own fee by the same split.
#[test]
fn a_fill_that_flips_both_sides_splits_each_fee_by_its_own_legs() {
    let mut ctx = fresh(false);
    rates(&mut ctx, ALICE, 0, RATE);
    rates(&mut ctx, BOB, RATE as i64, 0);
    trade(&mut ctx, ALICE, BOB, BUY, CLOSE); // ALICE long 3_722, BOB short 3_722
    let (a0, b0) = (money(&mut ctx, ALICE), money(&mut ctx, BOB));
    let admin0 = wallet(&mut ctx, ADMIN);

    let logs = trade(&mut ctx, ALICE, BOB, SELL, FLIP);
    let t = &evs::<Trade>(&logs)[0];
    assert_eq!((t.takerFee, t.makerFee), (FLIP_FEE, FLIP_FEE as i64));

    for (u, before, amount) in [(ALICE, a0, -(OPEN as i64)), (BOB, b0, OPEN as i64)] {
        let p = position(&mut ctx, u);
        assert_eq!(p.amount, amount, "{u}");
        assert_eq!(p.margin, (OPENING_MARGIN - OPENING_SHARE) as i64, "{u}");
        let (w1, m1) = money(&mut ctx, u);
        assert_eq!(
            w1,
            before.0 + before.1 - i128::from(OPENING_MARGIN) - i128::from(FLIP_FEE - OPENING_SHARE),
            "{u}"
        );
        assert_eq!((w1 + m1) - (before.0 + before.1), -i128::from(FLIP_FEE), "{u}");
    }
    assert_eq!(wallet(&mut ctx, ADMIN) - admin0, 2 * i128::from(FLIP_FEE));
}

// ── the wallet's headroom: the capped maker flip, and the taker's gate ──────────────────────

/// Sets `user`'s stored wallet.
fn set_wallet(ctx: &mut TestCtx, user: Address, w: i128) {
    storage::mutate_account(ctx, user, |a| a.perp_wallet_balance = w).unwrap();
}

/// The reviewer's flip: an ISOLATED long of 3_722 at 2x whose silo is exactly its requirement
/// (opened fee-free: 149_438_300), reversed by 7_444 at 500 ppm into an equal short. The fee is
/// 298_876 on 597_753_200, the opening leg's half-share 149_438.
const REVIEW_QTY: u64 = 2 * CLOSE;
const REVIEW_FEE: u64 = 298_876;
const REVIEW_SILO: u64 = 149_438_300;
const REVIEW_SHARE: u64 = 149_438;

/// The capped MAKER flip (v45 review, option (b)): BOB's silo holds all his cash, his wallet holds
/// `headroom` more, and his resting SELL of 7_444 is filled. The close proceeds (149_438_300) fund
/// the new silo in full, so the wallet pays the closing leg's share only out of `headroom`; the
/// margin carries the rest.
///
/// | headroom | v44 (wallet / silo) | 65f96a8d, uncapped | v45 capped |
/// |---|---|---|---|
/// | 0 | 0 / 149_139_424 | −149_438 / 149_288_862 | 0 / 149_139_424 |
/// | 100_000 | 100_000 / 149_139_424 | −49_438 / 149_288_862 | 0 / 149_239_424 |
/// | 149_438 | 149_438 / 149_139_424 | 0 / 149_288_862 | 0 / 149_288_862 |
/// | 1_000_000 | 1_000_000 / 149_139_424 | 850_562 / 149_288_862 | 850_562 / 149_288_862 |
///
/// The wallet never goes below zero (v44 left none of these negative either), and the user is down
/// exactly the fee in every row.
#[test]
fn a_maker_flip_pays_the_closing_share_only_out_of_the_wallets_headroom() {
    for (headroom, wallet_after, silo_after) in [
        (0, 0, 149_139_424),
        (100_000, 0, 149_239_424),
        (REVIEW_SHARE, 0, 149_288_862),
        (1_000_000, 850_562, 149_288_862),
    ] {
        let mut ctx = fresh(false);
        trade(&mut ctx, BOB, LP, BUY, CLOSE); // BOB long 3_722, fee-free
        assert_eq!(position(&mut ctx, BOB).margin, REVIEW_SILO as i64);
        rates(&mut ctx, BOB, RATE as i64, 0);
        // Rested while funded (its lien is covered at placement), then the wallet is left with
        // `headroom` only — the under-covered lien a maker fill has to settle anyway.
        assert!(evs::<Trade>(&ok(&mut ctx, BOB, &order(SELL, REVIEW_QTY, GTC))).is_empty());
        set_wallet(&mut ctx, BOB, i128::from(headroom));
        let admin0 = wallet(&mut ctx, ADMIN);

        let logs = ok(&mut ctx, ALICE, &order(BUY, REVIEW_QTY, IOC));
        let t = evs::<Trade>(&logs);
        assert_eq!(t.len(), 1, "headroom {headroom}: the maker fills");
        let fill = (t[0].maker, t[0].quantity, t[0].makerFee);
        assert_eq!(fill, (BOB, REVIEW_QTY, REVIEW_FEE as i64));

        let p = position(&mut ctx, BOB);
        assert_eq!(p.amount, -(CLOSE as i64), "headroom {headroom}: flipped to an equal short");
        assert_eq!(
            (wallet(&mut ctx, BOB), p.margin),
            (wallet_after, silo_after),
            "headroom {headroom}: (wallet, silo)"
        );
        assert!(wallet_after >= 0, "v45 opens no negative-wallet route");
        assert_eq!(
            (wallet_after + i128::from(silo_after)) - (i128::from(headroom) + REVIEW_SILO as i128),
            -i128::from(REVIEW_FEE),
            "headroom {headroom}: down exactly the fee"
        );
        assert_eq!(wallet(&mut ctx, ADMIN) - admin0, i128::from(REVIEW_FEE));
    }
}

/// The TAKER needs no cap: its wallet part is in `total_required`, and the fills gate refuses
/// unless the available balance covers it — for an account with no cross exposure `A ≤ W`, so the
/// wallet cannot go below zero. ALICE (isolated only) reverses the same 3_722 by selling 7_444 at
/// 500 ppm with `headroom` beyond her silo: one unit short of the closing leg's 149_438 she is
/// REFUSED (write-free), with exactly 149_438 she fills and her wallet ends at 0. (v44, which took
/// the whole fee out of the new silo, filled even at headroom 0.)
#[test]
fn a_taker_flip_without_headroom_for_the_closing_share_is_refused_not_capped() {
    for (headroom, fills) in [(0, false), (REVIEW_SHARE - 1, false), (REVIEW_SHARE, true)] {
        let mut ctx = fresh(false);
        trade(&mut ctx, ALICE, LP, BUY, CLOSE); // ALICE long 3_722, fee-free
        rates(&mut ctx, ALICE, 0, RATE);
        set_wallet(&mut ctx, ALICE, i128::from(headroom));
        assert!(evs::<Trade>(&ok(&mut ctx, BOB, &order(BUY, REVIEW_QTY, GTC))).is_empty());
        let before = (position(&mut ctx, ALICE), wallet(&mut ctx, ALICE));

        let out = call(&mut ctx, ALICE, &order(SELL, REVIEW_QTY, IOC));
        if !fills {
            assert!(out.reverted, "headroom {headroom}: refused");
            assert_eq!(
                crate::tests::test_vault::reason(&out),
                crate::trading::resting::INSUFFICIENT_MARGIN_REJECT
            );
            assert_eq!((position(&mut ctx, ALICE), wallet(&mut ctx, ALICE)), before);
            continue;
        }
        assert!(!out.reverted, "{}", crate::tests::test_vault::reason(&out));
        let p = position(&mut ctx, ALICE);
        assert_eq!(p.amount, -(CLOSE as i64));
        assert_eq!(p.margin, (REVIEW_SILO - REVIEW_SHARE) as i64, "the opening leg's half-share");
        assert_eq!(wallet(&mut ctx, ALICE), 0, "the wallet paid the closing half, and is empty");
    }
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

/// (d) The same two-sided flip with both positions CROSSED: there is no silo, so `opening_margin`
/// is 0 and the WHOLE fee comes out of the wallet — exactly as under the old rule (`min(fee, 0)`).
/// Next to it, the isolated flip of (a) + (b): the same fee, but the wallet also funds the new
/// silo and the silo pays its 160 of the fee.
#[test]
fn a_crossed_flip_is_unchanged_and_differs_from_the_isolated_one() {
    let flip = |crossed: bool| {
        let mut ctx = fresh(crossed);
        rates(&mut ctx, ALICE, 0, RATE);
        rates(&mut ctx, BOB, RATE as i64, 0);
        trade(&mut ctx, ALICE, BOB, BUY, CLOSE);
        let (a0, b0) = (money(&mut ctx, ALICE), money(&mut ctx, BOB));
        trade(&mut ctx, ALICE, BOB, SELL, FLIP);
        let (a1, b1) = (money(&mut ctx, ALICE), money(&mut ctx, BOB));
        let (pa, pb) = (position(&mut ctx, ALICE), position(&mut ctx, BOB));
        assert_eq!((pa.amount, pb.amount), (-(OPEN as i64), OPEN as i64));
        (a0, a1, b0, b1)
    };

    let (a0, a1, b0, b1) = flip(true);
    for (u, (w0, m0), (w1, m1)) in [(ALICE, a0, a1), (BOB, b0, b1)] {
        assert_eq!((m0, m1), (0, 0), "{u}: a crossed position holds no margin");
        let old = split_v44(FLIP_FEE, 0);
        assert_eq!(w1 - w0, -i128::from(old.from_wallet), "{u}: the whole fee from the wallet");
        assert_eq!(old.from_wallet, FLIP_FEE);
    }

    let (a0, a1, b0, b1) = flip(false);
    for (u, (w0, m0), (w1, m1)) in [(ALICE, a0, a1), (BOB, b0, b1)] {
        assert_eq!(m1, i128::from(OPENING_MARGIN - OPENING_SHARE), "{u}");
        assert_eq!(
            w1 - w0,
            m0 - i128::from(OPENING_MARGIN) - i128::from(FLIP_FEE - OPENING_SHARE),
            "{u}"
        );
        assert_eq!((w1 + m1) - (w0 + m0), -i128::from(FLIP_FEE), "{u}");
    }
}
