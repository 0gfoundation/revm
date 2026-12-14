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
//! — with the wallet paying its part only out of its HEADROOM beyond the new silo, the margin
//! the rest (v45 review: one rule, `settlement::split_fee`, for the taker and the maker; the
//! taker's headroom is further bounded by what its gates leave spendable).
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
//!   one for contrast;
//! * the headroom cap: the reviewer's 7_444 reversal at headroom 0 / partial / full, as a maker and
//!   as a taker (both FILL at every headroom — never stricter than v44), a taker whose resting
//!   orders' lien leaves less slack than its wallet, and a taker whose available balance counts
//!   cross profit (its headroom is wallet cash only).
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

/// The headroom cap of [`split_fee`] (v45 review; the ONE rule of the taker and the maker) at the
/// unit level: the wallet pays the v45 part only out of its HEADROOM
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
    order_on(M8, side, qty, tif)
}

fn order_on(market: u64, side: u8, qty: u64, tif: u8) -> Vec<u8> {
    placeOrderCall {
        marketId: market,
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

/// The capped TAKER flip (v45 review, the same `split_fee` cap as the maker's): ALICE, ISOLATED
/// only, with no other order, reverses her fee-free 3_722 long (silo 149_438_300) by selling 7_444
/// at 500 ppm into BOB's bid, with `headroom` in her wallet beyond the new silo. Her
/// `cash_at_hand` is the wallet after the close proceeds (`taker_cash_at_hand`; with no lien and
/// no cross exposure, the gates' bound is the wallet itself). The same table as the maker's, and
/// every row FILLS — the taker is never stricter than v44:
///
/// | headroom | v44 (wallet / silo) | 101dbf8b, uncapped | v45 capped |
/// |---|---|---|---|
/// | 0 | 0 / 149_139_424 | REFUSED | 0 / 149_139_424 |
/// | 100_000 | 100_000 / 149_139_424 | REFUSED | 0 / 149_239_424 |
/// | 149_438 | 149_438 / 149_139_424 | 0 / 149_288_862 | 0 / 149_288_862 |
/// | 1_000_000 | 1_000_000 / 149_139_424 | 850_562 / 149_288_862 | 850_562 / 149_288_862 |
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
        assert_eq!(position(&mut ctx, ALICE).margin, REVIEW_SILO as i64);
        rates(&mut ctx, ALICE, 0, RATE);
        set_wallet(&mut ctx, ALICE, i128::from(headroom));
        let admin0 = wallet(&mut ctx, ADMIN);

        let logs = trade(&mut ctx, ALICE, BOB, SELL, REVIEW_QTY);
        assert_eq!(evs::<Trade>(&logs)[0].takerFee, REVIEW_FEE);
        let p = position(&mut ctx, ALICE);
        assert_eq!(p.amount, -(CLOSE as i64), "headroom {headroom}: flipped to an equal short");
        assert_eq!(
            (wallet(&mut ctx, ALICE), p.margin),
            (wallet_after, silo_after),
            "headroom {headroom}: (wallet, silo)"
        );
        assert_eq!(
            (wallet_after + i128::from(silo_after)) - (i128::from(headroom) + REVIEW_SILO as i128),
            -i128::from(REVIEW_FEE),
            "headroom {headroom}: down exactly the fee"
        );
        assert_eq!(wallet(&mut ctx, ADMIN) - admin0, i128::from(REVIEW_FEE));
    }
}

/// The taker's headroom keeps the RESERVE of its own resting orders (v45 third review): every
/// unit of them may still fill as a maker, at its limit, drawing its opening margin and fee from
/// the wallet. ALICE (isolated only) also rests a BUY of 11_166 @ 0.0730 — reserve
/// `⌈815_118_000 / 2⌉ = 407_559_000` at a maker rate of 0 — and holds its lien (108_682_400, the
/// hedged `ooIM` after the flip) plus 50_000. The available balance would leave 50_000 of
/// headroom, but the reserve exceeds the whole wallet: no headroom, v44's split — silo
/// 149_139_424, the wallet untouched, `A` still 50_000. (cf7c65a3, bounded by `A` alone, paid
/// 50_000 of the closing share from cash the resting bid may yet need.)
#[test]
fn a_taker_flip_keeps_the_reserve_of_its_own_resting_orders() {
    const LIEN: i128 = 108_682_400;
    const SLACK: i128 = 50_000;
    let mut ctx = fresh(false);
    trade(&mut ctx, ALICE, LP, BUY, CLOSE); // ALICE long 3_722, fee-free
    rates(&mut ctx, ALICE, 0, RATE);
    let bid = placeOrderCall {
        marketId: M8,
        side: BUY,
        price: 730,
        quantity: 3 * CLOSE,
        orderType: LIMIT,
        tif: GTC,
        clientOrderId: FixedBytes::default(),
        flags: 0,
    };
    assert!(evs::<Trade>(&ok(&mut ctx, ALICE, &bid.abi_encode())).is_empty());
    set_wallet(&mut ctx, ALICE, LIEN + SLACK);

    trade(&mut ctx, ALICE, BOB, SELL, REVIEW_QTY);
    let p = position(&mut ctx, ALICE);
    assert_eq!(p.amount, -(CLOSE as i64));
    assert_eq!(p.margin, 149_139_424, "v44's split: the silo pays the whole fee");
    assert_eq!(wallet(&mut ctx, ALICE), LIEN + SLACK, "the wallet paid nothing");
    let fold = crate::margin::view::cross_fold_checked(&mut ctx, ALICE, None, None, None).unwrap();
    assert_eq!((fold.oo_im_all, fold.a), (LIEN, SLACK), "the lien, and the slack left alone");
}

/// The taker's `A` bound, on its own (v45 third review): with no resting order (reserve 0) and a
/// CROSSED long of 100 at 3x on a second market (PIM 2_676_667, no profit), ALICE's available
/// balance is her wallet less that PIM. Her wallet holds PIM + 50_000, so after the close proceeds
/// `A − opening_margin = 50_000` while the wallet and `E − Σ_C MM` would allow far more. The wallet
/// pays 50_000, the silo the other 248_876 (149_189_424), and `A` ends at 0. Without the `A` term
/// the split would draw the whole 149_438 and the fills gate would REFUSE the flip, which v44
/// filled.
#[test]
fn a_taker_flip_next_to_a_cross_leg_pays_only_the_available_slack() {
    const M9: u64 = 9;
    let mut ctx = fresh(false);
    storage::save_market(&mut ctx, &Market { market_id: M9, ..m8() }).unwrap();
    ok(&mut ctx, ALICE, &setMarginTypeCall { marketId: M9, marginType: CROSSED }.abi_encode());
    ok(&mut ctx, ALICE, &setLeverageCall { marketId: M9, leverage: 3 }.abi_encode());
    ok(&mut ctx, LP, &order_on(M9, SELL, 100, GTC));
    assert_eq!(evs::<Trade>(&ok(&mut ctx, ALICE, &order_on(M9, BUY, 100, IOC))).len(), 1);
    trade(&mut ctx, ALICE, LP, BUY, CLOSE); // the ISOLATED long on market 8, fee-free
    rates(&mut ctx, ALICE, 0, RATE);
    let pim = crate::margin::view::cross_fold_checked(&mut ctx, ALICE, None, None, None)
        .unwrap()
        .cross_pim;
    assert_eq!(pim, 2_676_667);
    set_wallet(&mut ctx, ALICE, pim + 50_000);

    trade(&mut ctx, ALICE, BOB, SELL, REVIEW_QTY);
    let p = position(&mut ctx, ALICE);
    assert_eq!(p.margin, REVIEW_SILO as i64 - (REVIEW_FEE as i64 - 50_000), "149_189_424");
    assert_eq!(wallet(&mut ctx, ALICE), pim, "the wallet paid exactly the available slack");
    let f = crate::margin::view::cross_fold_checked(&mut ctx, ALICE, None, None, None).unwrap();
    assert_eq!(f.a, 0);
}

/// With cross exposure, the taker's headroom is WALLET CASH, like the maker's — not the available
/// balance, which also counts cross unrealized profit. ALICE holds a CROSSED long of 100 on a
/// second market (entry 0.0803, leverage 3, now marked at 0.1300: uPnL 4_970_000 > PIM 4_333_334,
/// so `A` exceeds the wallet by 636_666) and reverses her ISOLATED 3_722 with a wallet that holds
/// exactly the new silo after the close (headroom 0). The silo pays the whole fee and the wallet
/// ends at 0, v44's result; without the wallet bound the closing share would have been paid out of
/// the cross profit, taking the wallet to −149_438 (as 101dbf8b did).
#[test]
fn a_taker_flip_backed_by_cross_profit_pays_the_closing_share_from_wallet_cash_only() {
    const M9: u64 = 9;
    let mut ctx = fresh(false);
    storage::save_market(&mut ctx, &Market { market_id: M9, ..m8() }).unwrap();
    ok(&mut ctx, ALICE, &setMarginTypeCall { marketId: M9, marginType: CROSSED }.abi_encode());
    ok(&mut ctx, ALICE, &setLeverageCall { marketId: M9, leverage: 3 }.abi_encode());
    ok(&mut ctx, LP, &order_on(M9, SELL, 100, GTC));
    assert_eq!(evs::<Trade>(&ok(&mut ctx, ALICE, &order_on(M9, BUY, 100, IOC))).len(), 1);
    storage::save_mark_price(&mut ctx, M9, 1_300).unwrap();

    trade(&mut ctx, ALICE, LP, BUY, CLOSE); // the ISOLATED long on market 8, fee-free
    rates(&mut ctx, ALICE, 0, RATE);
    set_wallet(&mut ctx, ALICE, 0);
    let fold = crate::margin::view::cross_fold_checked(&mut ctx, ALICE, None, None, None).unwrap();
    assert!(fold.has_cross && fold.a > fold.w, "cross profit lifts A over the wallet: {fold:?}");

    trade(&mut ctx, ALICE, BOB, SELL, REVIEW_QTY);
    let p = position(&mut ctx, ALICE);
    assert_eq!(p.amount, -(CLOSE as i64));
    assert_eq!(p.margin, 149_139_424, "v44's split: the silo carries the whole fee");
    assert_eq!(wallet(&mut ctx, ALICE), 0, "never below zero for the closing share");
}

// ── the fallbacks to zero headroom (exactly v44), second review ─────────────────────────────

/// A CROSSING GTC flip whose remainder RESTS takes no wallet headroom (review 2, MAJOR): the rest
/// is decided after the fills gate, on `wallet − total_required`, and needs the remainder's own
/// lien (and open loss), which the fill-time `A` does not hold. ALICE (isolated long 3_722, silo
/// 149_438_300, taker 500 ppm) sells 7_444 + `rest` GTC into BOB's bid of 7_444 with `wallet` in
/// her wallet: the split is v44's — silo 149_139_424, wallet unchanged — and the remainder rests.
/// cf7c65a3 spent `min(149_438, wallet)` of the wallet on the closing share and then refused the
/// rest ("insufficient perp wallet for margin"), reverting the whole order.
#[test]
fn a_crossing_gtc_flip_whose_remainder_rests_takes_v44s_split() {
    for (wallet_before, rest) in [(149_438, 1), (149_438, 3), (100_000, 1)] {
        let mut ctx = fresh(false);
        trade(&mut ctx, ALICE, LP, BUY, CLOSE); // fee-free: silo 149_438_300
        rates(&mut ctx, ALICE, 0, RATE);
        set_wallet(&mut ctx, ALICE, wallet_before);
        assert!(evs::<Trade>(&ok(&mut ctx, BOB, &order(BUY, REVIEW_QTY, GTC))).is_empty());

        let logs = ok(&mut ctx, ALICE, &order(SELL, REVIEW_QTY + rest, GTC));
        let t = evs::<Trade>(&logs);
        assert_eq!((t.len(), t[0].quantity, t[0].takerFee), (1, REVIEW_QTY, REVIEW_FEE));
        let p = position(&mut ctx, ALICE);
        let case = format!("{wallet_before}/{rest}");
        assert_eq!((p.amount, p.margin), (-(CLOSE as i64), 149_139_424), "{case}");
        assert_eq!(wallet(&mut ctx, ALICE), wallet_before, "{case}: the wallet paid nothing");
        assert_eq!(p.total_sell_qty, rest, "{case}: the remainder rests");
    }
}

/// The second review's F2 repro under the third review's bound: a MAKER flip on an account that
/// holds a CROSSED position (a maker fill runs no account-level check, so a closing share paid from
/// the wallet could push the account under cross maintenance). BOB holds a CROSSED long of 100 on a
/// second market at 3x (PIM 2_676_667, MM 1_338_333) and flips his ISOLATED 3_722 as a maker at
/// 500 ppm with `E − Σ_C MM = 100_000`. His available balance is then below the new silo
/// (`A − opening_margin < 0`): no headroom, v44's split — silo 149_139_424, the wallet untouched,
/// the account still 100_000 above maintenance. cf7c65a3 paid 149_438 from the wallet and left
/// `E = 1_288_895 < Σ_C MM = 1_338_333`.
#[test]
fn a_maker_flip_on_an_account_with_a_cross_position_takes_v44s_split() {
    const M9: u64 = 9;
    let mut ctx = fresh(false);
    storage::save_market(&mut ctx, &Market { market_id: M9, ..m8() }).unwrap();
    ok(&mut ctx, BOB, &setMarginTypeCall { marketId: M9, marginType: CROSSED }.abi_encode());
    ok(&mut ctx, BOB, &setLeverageCall { marketId: M9, leverage: 3 }.abi_encode());
    ok(&mut ctx, LP, &order_on(M9, SELL, 100, GTC));
    assert_eq!(evs::<Trade>(&ok(&mut ctx, BOB, &order_on(M9, BUY, 100, IOC))).len(), 1);
    trade(&mut ctx, BOB, LP, BUY, CLOSE); // the ISOLATED long on market 8, fee-free
    rates(&mut ctx, BOB, RATE as i64, 0);
    assert!(evs::<Trade>(&ok(&mut ctx, BOB, &order(SELL, REVIEW_QTY, GTC))).is_empty());
    let mm = crate::margin::view::cross_fold_checked(&mut ctx, BOB, None, None, None)
        .unwrap()
        .cross_mm;
    assert_eq!(mm, 1_338_333);
    set_wallet(&mut ctx, BOB, mm + 100_000);

    let logs = ok(&mut ctx, ALICE, &order(BUY, REVIEW_QTY, IOC));
    assert_eq!(evs::<Trade>(&logs).len(), 1, "the maker fills");
    assert_eq!(position(&mut ctx, BOB).margin, 149_139_424, "v44's split");
    assert_eq!(wallet(&mut ctx, BOB), mm + 100_000, "the wallet paid nothing");
    let f = crate::margin::view::cross_fold_checked(&mut ctx, BOB, None, None, None).unwrap();
    assert_eq!(f.e - f.cross_mm, 100_000, "still exactly 100_000 above cross maintenance");
}

/// The second review's F3 repro under the third review's bound: BOB (long 3_722, silo 149_438_300)
/// rests a SELL of 7_444 and a SELL of 1 at the same price, maker 500 ppm, wallet 149_438; ALICE
/// buys 7_445 IOC and both fill in one walk. The flip keeps back what the SELL of 1 can still
/// draw — its lien after the flip is 40_250 (`⌈(298_876_600 + 80_500) / 2⌉ − 149_438_300`, at
/// its 0.0805 assuming price; its reserve is 40_190) — so the wallet pays
/// `149_438 − 40_250 = 109_188` of the
/// closing share and keeps 40_250. The second fill then funds its 40_150 silo in full and its 40
/// fee out of it: wallet 100, silo 149_288_722. cf7c65a3 (before F3) spent the whole 149_438,
/// funded the second silo with nothing and took its fee to a wallet of −40; v44 kept the wallet at
/// 109_288 (silo 149_179_534). The user's total is the same as v44's.
#[test]
fn a_maker_flip_with_another_order_in_the_market_keeps_its_reserve() {
    let mut ctx = fresh(false);
    trade(&mut ctx, BOB, LP, BUY, CLOSE); // fee-free: silo 149_438_300
    rates(&mut ctx, BOB, RATE as i64, 0);
    assert!(evs::<Trade>(&ok(&mut ctx, BOB, &order(SELL, REVIEW_QTY, GTC))).is_empty());
    assert!(evs::<Trade>(&ok(&mut ctx, BOB, &order(SELL, 1, GTC))).is_empty());
    set_wallet(&mut ctx, BOB, 149_438);

    let logs = ok(&mut ctx, ALICE, &order(BUY, REVIEW_QTY + 1, IOC));
    let t = evs::<Trade>(&logs);
    assert_eq!(t.len(), 2, "both of BOB's orders fill in one walk");
    assert_eq!((t[0].makerFee, t[1].makerFee), (REVIEW_FEE as i64, 40));
    let p = position(&mut ctx, BOB);
    assert_eq!(p.amount, -(CLOSE as i64) - 1);
    let wallet_part = 149_438 - 40_250;
    assert_eq!(p.margin, (REVIEW_SILO - (REVIEW_FEE - wallet_part)) as i64 + 40_150 - 40);
    assert_eq!(wallet(&mut ctx, BOB), 100, "never below zero");
    assert_eq!(wallet(&mut ctx, BOB) + i128::from(p.margin), 109_288 + 149_179_534, "v44's total");
}

/// The third review's minor 3: the order being filled keeps a REMAINDER. BOB rests one SELL of
/// 7_445 (wallet 149_438); ALICE buys 7_444, then 1, in two calls. The first fill keeps back what
/// the remaining unit can draw (its lien, 40_250): the wallet pays 109_188 and keeps 40_250; the
/// second fill funds its 40_150 silo in full and pays its 40 fee from it. Wallet 149_438 → 40_250 →
/// 100, never −40; v44 left 109_288.
#[test]
fn a_maker_flip_whose_own_order_keeps_a_remainder_keeps_its_reserve() {
    let mut ctx = fresh(false);
    trade(&mut ctx, BOB, LP, BUY, CLOSE); // fee-free: silo 149_438_300
    rates(&mut ctx, BOB, RATE as i64, 0);
    assert!(evs::<Trade>(&ok(&mut ctx, BOB, &order(SELL, REVIEW_QTY + 1, GTC))).is_empty());
    set_wallet(&mut ctx, BOB, 149_438);

    let t = evs::<Trade>(&ok(&mut ctx, ALICE, &order(BUY, REVIEW_QTY, IOC)));
    assert_eq!((t.len(), t[0].makerFee), (1, REVIEW_FEE as i64));
    assert_eq!(wallet(&mut ctx, BOB), 40_250, "the remainder's lien kept back");
    assert_eq!(position(&mut ctx, BOB).margin, (REVIEW_SILO - (REVIEW_FEE - 109_188)) as i64);
    let t = evs::<Trade>(&ok(&mut ctx, ALICE, &order(BUY, 1, IOC)));
    assert_eq!((t.len(), t[0].makerFee), (1, 40));
    assert_eq!(wallet(&mut ctx, BOB), 100, "the second silo funded in full, never negative");
}

/// A maker's orders on ANOTHER market (third review, MAJOR 1, scenario A): BOB holds an ISOLATED
/// short of 1_000 on market 9 (2x) with a SELL of 1 resting there (lien 40_250, reserve 40_190),
/// and flips his 3_722 on market 8 as a maker (wallet 149_438). The flip keeps the 40_250 back
/// (the available-balance bound): the wallet pays 109_188, keeps 40_250. ALICE then buys the 1 on
/// market 9: its 40_150 silo is funded in full and its 40 fee comes out of it — wallet 100. At
/// 54a28839 the flip spent all 149_438 and that fill's fee took the wallet to −40; v44 left
/// 109_288.
#[test]
fn a_maker_flip_keeps_the_reserve_of_its_orders_on_another_market() {
    const M9: u64 = 9;
    let mut ctx = fresh(false);
    storage::save_market(&mut ctx, &Market { market_id: M9, ..m8() }).unwrap();
    ok(&mut ctx, BOB, &setLeverageCall { marketId: M9, leverage: LEVERAGE }.abi_encode());
    ok(&mut ctx, LP, &order_on(M9, BUY, 1_000, GTC));
    assert_eq!(evs::<Trade>(&ok(&mut ctx, BOB, &order_on(M9, SELL, 1_000, IOC))).len(), 1);
    trade(&mut ctx, BOB, LP, BUY, CLOSE); // market 8, fee-free
    rates(&mut ctx, BOB, RATE as i64, 0);
    assert!(evs::<Trade>(&ok(&mut ctx, BOB, &order_on(M9, SELL, 1, GTC))).is_empty());
    assert!(evs::<Trade>(&ok(&mut ctx, BOB, &order(SELL, REVIEW_QTY, GTC))).is_empty());
    set_wallet(&mut ctx, BOB, 149_438);
    let silo9 = storage::load_position(&mut ctx, BOB, M9).unwrap().margin;

    assert_eq!(evs::<Trade>(&ok(&mut ctx, ALICE, &order(BUY, REVIEW_QTY, IOC))).len(), 1);
    assert_eq!(wallet(&mut ctx, BOB), 40_250, "the other market's lien kept back");
    assert_eq!(position(&mut ctx, BOB).margin, (REVIEW_SILO - (REVIEW_FEE - 109_188)) as i64);
    assert_eq!(evs::<Trade>(&ok(&mut ctx, ALICE, &order_on(M9, BUY, 1, IOC))).len(), 1);
    let p9 = storage::load_position(&mut ctx, BOB, M9).unwrap();
    assert_eq!((p9.amount, p9.margin), (-1_001, silo9 + 40_150 - 40), "funded as under v44");
    assert_eq!(wallet(&mut ctx, BOB), 100, "never below zero");
}

/// Scenario B (third review, MAJOR 1): BOB has no position on market 9 but rests a BUY of 3 there
/// (lien 120_450, reserve `120_450 + 120` of fee). The flip on market 8 keeps the reserve back: the
/// wallet pays `149_438 − 120_570 = 28_868` and keeps 120_570. LP then sells 3 into the bid: BOB's
/// silo there is funded in full (120_450, less its 120 fee: 120_330) and the wallet ends at 120.
/// At 54a28839 that bid met an empty wallet and was cancelled `MakerInsolvent` (reason 2); v44
/// filled it (wallet 28_988, silo 120_330).
#[test]
fn a_maker_flip_keeps_the_reserve_of_a_bid_on_another_market() {
    const M9: u64 = 9;
    let mut ctx = fresh(false);
    storage::save_market(&mut ctx, &Market { market_id: M9, ..m8() }).unwrap();
    ok(&mut ctx, BOB, &setLeverageCall { marketId: M9, leverage: LEVERAGE }.abi_encode());
    trade(&mut ctx, BOB, LP, BUY, CLOSE); // market 8, fee-free
    rates(&mut ctx, BOB, RATE as i64, 0);
    assert!(evs::<Trade>(&ok(&mut ctx, BOB, &order_on(M9, BUY, 3, GTC))).is_empty());
    assert!(evs::<Trade>(&ok(&mut ctx, BOB, &order(SELL, REVIEW_QTY, GTC))).is_empty());
    set_wallet(&mut ctx, BOB, 149_438);

    assert_eq!(evs::<Trade>(&ok(&mut ctx, ALICE, &order(BUY, REVIEW_QTY, IOC))).len(), 1);
    assert_eq!(wallet(&mut ctx, BOB), 120_570, "the bid's reserve kept back");
    let logs = ok(&mut ctx, LP, &order_on(M9, SELL, 3, IOC));
    assert!(evs::<OrderCancelled>(&logs).is_empty(), "the bid is not cancelled insolvent");
    assert_eq!(evs::<Trade>(&logs).len(), 1);
    let p9 = storage::load_position(&mut ctx, BOB, M9).unwrap();
    assert_eq!((p9.amount, p9.margin), (3, 120_330), "funded as under v44");
    assert_eq!(wallet(&mut ctx, BOB), 120);
}

/// The original m8 flip by a MARKET MAKER with a second order (third review, MAJOR 2): BOB (long
/// 3_722, ~$2.7M wallet) rests the SELL of 3_726 and a far 1-unit bid at 0.0700. The bid's reserve
/// (35_035) is nothing next to the wallet, so the flip takes the pro-rata split: it FILLS, with the
/// new short's silo at 160_440 and 149_438 of the fee from the wallet. 54a28839 (F3) gave it v44's
/// split and K9 cancelled it (reason 2).
#[test]
fn a_market_maker_with_a_second_order_still_gets_the_m8_fix() {
    let mut ctx = fresh(false);
    rates(&mut ctx, BOB, RATE as i64, 0);
    trade(&mut ctx, BOB, LP, BUY, CLOSE);
    let far_bid = placeOrderCall {
        marketId: M8,
        side: BUY,
        price: 700,
        quantity: 1,
        orderType: LIMIT,
        tif: GTC,
        clientOrderId: FixedBytes::default(),
        flags: 0,
    };
    assert!(evs::<Trade>(&ok(&mut ctx, BOB, &far_bid.abi_encode())).is_empty());
    assert!(evs::<Trade>(&ok(&mut ctx, BOB, &order(SELL, FLIP, GTC))).is_empty());
    let (w0, m0) = money(&mut ctx, BOB);

    let logs = ok(&mut ctx, ALICE, &order(BUY, FLIP, IOC));
    assert!(evs::<OrderCancelled>(&logs).is_empty(), "the flip is not cancelled insolvent");
    assert_eq!(evs::<Trade>(&logs)[0].makerFee, FLIP_FEE as i64);
    let p = position(&mut ctx, BOB);
    assert_eq!((p.amount, p.margin), (-(OPEN as i64), (OPENING_MARGIN - OPENING_SHARE) as i64));
    assert_eq!(
        wallet(&mut ctx, BOB),
        w0 + m0 - i128::from(OPENING_MARGIN) - i128::from(FLIP_FEE - OPENING_SHARE)
    );
}

/// The maker's `A` bound, on its own (third review): BOB holds a CROSSED long of 100 at 3x on a
/// second market (PIM 2_676_667, MM 1_338_333, no profit) and no other order; his wallet is
/// PIM + 50_000. After the close proceeds `A − opening_margin = 50_000`, while the wallet less its
/// (empty) reserve and `E − Σ_C MM` would allow more: the wallet pays 50_000 of the closing share
/// and `A` ends at 0. Without the term it would pay the whole 149_438 and leave `A` at −99_438.
#[test]
fn a_maker_flip_next_to_a_cross_leg_pays_only_the_available_slack() {
    const M9: u64 = 9;
    let mut ctx = fresh(false);
    storage::save_market(&mut ctx, &Market { market_id: M9, ..m8() }).unwrap();
    ok(&mut ctx, BOB, &setMarginTypeCall { marketId: M9, marginType: CROSSED }.abi_encode());
    ok(&mut ctx, BOB, &setLeverageCall { marketId: M9, leverage: 3 }.abi_encode());
    ok(&mut ctx, LP, &order_on(M9, SELL, 100, GTC));
    assert_eq!(evs::<Trade>(&ok(&mut ctx, BOB, &order_on(M9, BUY, 100, IOC))).len(), 1);
    trade(&mut ctx, BOB, LP, BUY, CLOSE); // the ISOLATED long on market 8, fee-free
    rates(&mut ctx, BOB, RATE as i64, 0);
    assert!(evs::<Trade>(&ok(&mut ctx, BOB, &order(SELL, REVIEW_QTY, GTC))).is_empty());
    let pim = crate::margin::view::cross_fold_checked(&mut ctx, BOB, None, None, None)
        .unwrap()
        .cross_pim;
    set_wallet(&mut ctx, BOB, pim + 50_000);

    assert_eq!(evs::<Trade>(&ok(&mut ctx, ALICE, &order(BUY, REVIEW_QTY, IOC))).len(), 1);
    assert_eq!(position(&mut ctx, BOB).margin, REVIEW_SILO as i64 - (REVIEW_FEE as i64 - 50_000));
    assert_eq!(wallet(&mut ctx, BOB), pim, "the wallet paid exactly the available slack");
    let f = crate::margin::view::cross_fold_checked(&mut ctx, BOB, None, None, None).unwrap();
    assert_eq!(f.a, 0);
}

/// The maker's `E − Σ_C MM` bound, on its own (third review): BOB's CROSSED long of 100 on a
/// second market sits in a band whose maintenance exceeds its initial margin (the tier table is
/// replaced after the open, as in the taker's J1 test), and his wallet is `Σ_C MM + 50_000`. The
/// wallet pays 50_000 of the closing share and the account lands exactly on cross maintenance.
/// Without the term the maker fill — which runs no account check — would pay the whole 149_438 and
/// leave the account under maintenance, which v44 (the silo pays) never did.
#[test]
fn a_maker_flip_next_to_a_cross_leg_above_its_initial_margin_stays_healthy() {
    const M9: u64 = 9;
    let mut ctx = fresh(false);
    storage::save_market(&mut ctx, &Market { market_id: M9, ..m8() }).unwrap();
    ok(&mut ctx, BOB, &setMarginTypeCall { marketId: M9, marginType: CROSSED }.abi_encode());
    ok(&mut ctx, BOB, &setLeverageCall { marketId: M9, leverage: 3 }.abi_encode());
    ok(&mut ctx, LP, &order_on(M9, SELL, 100, GTC));
    assert_eq!(evs::<Trade>(&ok(&mut ctx, BOB, &order_on(M9, BUY, 100, IOC))).len(), 1);
    let tiers = MarginTiers::from_tiers(&[
        MarginTier { lower_bound_notional: 0, max_leverage: 3, maint_margin_rate_ppm: 0 },
        MarginTier {
            lower_bound_notional: 1_000_000,
            max_leverage: 1,
            maint_margin_rate_ppm: 499_999,
        },
    ])
    .unwrap();
    storage::save_market(&mut ctx, &Market { market_id: M9, tiers, ..m8() }).unwrap();
    trade(&mut ctx, BOB, LP, BUY, CLOSE); // the ISOLATED long on market 8, fee-free
    rates(&mut ctx, BOB, RATE as i64, 0);
    assert!(evs::<Trade>(&ok(&mut ctx, BOB, &order(SELL, REVIEW_QTY, GTC))).is_empty());
    let f = crate::margin::view::cross_fold_checked(&mut ctx, BOB, None, None, None).unwrap();
    assert!(f.cross_mm > f.cross_pim + 1_000_000, "MM above IM: {f:?}");
    set_wallet(&mut ctx, BOB, f.cross_mm + 50_000);

    assert_eq!(evs::<Trade>(&ok(&mut ctx, ALICE, &order(BUY, REVIEW_QTY, IOC))).len(), 1);
    assert_eq!(position(&mut ctx, BOB).margin, REVIEW_SILO as i64 - (REVIEW_FEE as i64 - 50_000));
    let f = crate::margin::view::cross_fold_checked(&mut ctx, BOB, None, None, None).unwrap();
    assert_eq!(f.e, f.cross_mm, "exactly on cross maintenance (healthy)");
}

/// The taker's `E − Σ_C MM` bound (review 2, test gap): it binds only where a cross leg's
/// maintenance exceeds its initial margin — here a CROSSED long of 100 at 3x on a second market
/// whose tier table is changed after the open so that everything above 1 USDC of notional is in a
/// 1x band at a 49.9999% maintenance rate (`MM > PIM = N / 3`). ALICE's wallet before the flip is
/// `Σ_C MM + 50_000`, so after the close proceeds `E − Σ_C MM − opening_margin = 50_000` while
/// `A − opening_margin` is over a million. The wallet pays 50_000 and the account lands exactly on
/// maintenance. Without the bound the split drew the whole 149_438 and J1 refused the flip
/// (`-2019 … below the cross maintenance margin`), which v44 (silo 149_139_424) filled.
#[test]
fn a_taker_flip_next_to_a_cross_leg_above_its_initial_margin_keeps_j1_v44s() {
    const M9: u64 = 9;
    let mut ctx = fresh(false);
    storage::save_market(&mut ctx, &Market { market_id: M9, ..m8() }).unwrap();
    ok(&mut ctx, ALICE, &setMarginTypeCall { marketId: M9, marginType: CROSSED }.abi_encode());
    ok(&mut ctx, ALICE, &setLeverageCall { marketId: M9, leverage: 3 }.abi_encode());
    ok(&mut ctx, LP, &order_on(M9, SELL, 100, GTC));
    assert_eq!(evs::<Trade>(&ok(&mut ctx, ALICE, &order_on(M9, BUY, 100, IOC))).len(), 1);
    let tiers = MarginTiers::from_tiers(&[
        MarginTier { lower_bound_notional: 0, max_leverage: 3, maint_margin_rate_ppm: 0 },
        MarginTier {
            lower_bound_notional: 1_000_000,
            max_leverage: 1,
            maint_margin_rate_ppm: 499_999,
        },
    ])
    .unwrap();
    storage::save_market(&mut ctx, &Market { market_id: M9, tiers, ..m8() }).unwrap();

    trade(&mut ctx, ALICE, LP, BUY, CLOSE); // the ISOLATED long on market 8, fee-free
    rates(&mut ctx, ALICE, 0, RATE);
    let f = crate::margin::view::cross_fold_checked(&mut ctx, ALICE, None, None, None).unwrap();
    assert!(f.has_cross && f.cross_mm > f.cross_pim + 1_000_000, "MM above IM: {f:?}");
    let wallet_before = f.cross_mm + 50_000;
    set_wallet(&mut ctx, ALICE, wallet_before);

    trade(&mut ctx, ALICE, BOB, SELL, REVIEW_QTY);
    let p = position(&mut ctx, ALICE);
    assert_eq!(p.amount, -(CLOSE as i64));
    assert_eq!(p.margin, REVIEW_SILO as i64 - (REVIEW_FEE as i64 - 50_000), "149_189_424");
    assert_eq!(wallet(&mut ctx, ALICE), wallet_before - 50_000, "the wallet paid the J1 slack");
    let f = crate::margin::view::cross_fold_checked(&mut ctx, ALICE, None, None, None).unwrap();
    assert_eq!(f.e, f.cross_mm, "exactly on cross maintenance (healthy)");
}

/// The taker's `i64::MAX` bound (review 2, test gap): `finalize_apply` debits `total_required`
/// through `debit_perp`, which refuses past `i64::MAX`, so the pre-write check does too. On a
/// market priced at 4_611_686_018_427 (0 / 0 decimals) ALICE, at leverage 1 with a wallet of
/// 10^20, reverses a long of 1 by selling 3 at 1_000 ppm: the new short's silo is
/// 9_223_372_036_854_000_000, 775_807 short of `i64::MAX`, and the closing share is
/// 4_611_686_018_427_000. The wallet pays only the 775_807 that keeps `total_required` at exactly
/// `i64::MAX`; the silo pays the rest. Without the bound the draw would pass `i64::MAX` and the
/// order would be refused, which v44 (the whole fee from the silo) filled.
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
    storage::save_market(&mut ctx, &market).unwrap();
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
    assert_eq!(evs::<Trade>(&ok(&mut ctx, ALICE, &at(BUY, 1, IOC))).len(), 1); // long 1, fee-free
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
