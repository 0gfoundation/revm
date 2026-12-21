//! A market's `baseDecimals + priceDecimals` is at most `math::MAX_MARKET_DECIMALS_SUM` = 18
//! (owner decision 2026-11-20, replacing the 32 of the same day), on top of the `<= 18` on each
//! field. At 18 every `10^sum`-scaled product the engine forms fits its integer or overflows only
//! where the result is refused anyway (the table on the constant); past it the bankruptcy price's
//! numerator can overflow, and from 20 the entry price and the valuations overflow on positions the
//! Q7 bound admits — inside `PositionChanged`, after the emitting path's perp writes. Pinned from
//! both sides: past 18 is refused write-free by `addMarket` (and by `updateMarket`, which
//! re-checks the stored pair: decimals are immutable, so only a market stored before the rule can
//! fail it), and 18 is accepted. Then the review's three probes of the 32 bound, ported to markets
//! at 18 at the largest sizes the Q7 bound admits: funding settles, fills emit their rows, and the
//! liquidation sweep completes.

use super::*;
use crate::interface::IPerpDex::{
    addMarketCall, liquidateCall, setMarginTypeCall, updateMarketCall, Adl, FundingSettled,
    InsuranceFundChanged, InsuranceFundDepleted, Liquidation, OrderCancelled, PositionChanged,
    Trade,
};
use crate::InMemoryHost;
use crate::math::MAX_MARKET_DECIMALS_SUM;
use crate::types::Market;
use alloy_sol_types::SolError;

const GAS: u64 = 30_000_000;
/// A market at the bound, `(9, 9)`.
const M18: u64 = 18;
/// A market one decimal past it, `(10, 9)` — stored directly, as only a pre-rule chain could hold.
const M19: u64 = 19;

/// The new refusal, under `prefix` (`addMarket` / `updateMarket`).
fn decimals_sum_reject(prefix: &str) -> String {
    format!("{prefix}: baseDecimals + priceDecimals must be <= {MAX_MARKET_DECIMALS_SUM}")
}

fn reason(out: &crate::PerpOutput) -> String {
    alloy_sol_types::Revert::abi_decode(&out.bytes).map(|r| r.reason).unwrap()
}

/// `addMarket(id, bd, pd)` through the call shell: a $1 mark at a $2 `maxPrice` and one base unit
/// of `maxQuantity` at the market's own decimals — the largest order is $2. A field past 18
/// saturates `maxPrice`; that call is refused before it is read.
fn add_market(ctx: &mut TestCtx, id: u64, bd: u32, pd: u32) -> crate::PerpOutput {
    let usd = 10u64.pow(pd);
    let input = addMarketCall {
        marketId: id,
        baseDecimals: bd,
        priceDecimals: pd,
        tickSize: 1,
        stepSize: 1,
        minQuantity: 1,
        maxQuantity: 10u64.pow(bd),
        maxPrice: usd.saturating_mul(2),
        priceUpdateInterval: 15,
        fundingInterval: 0,
        interestRate: 0,
        liquidationFeeRateBps: 0,
        initialMarkPrice: usd,
        priceBandBps: 0,
    }
    .abi_encode();
    run_perp_dex_call(&input, GAS, ADMIN, U256::ZERO, false, ctx).unwrap()
}

/// `updateMarket(id)` through the call shell, leaving every field as `store_market` wrote it.
fn update_market(ctx: &mut TestCtx, id: u64) -> crate::PerpOutput {
    let input = updateMarketCall {
        marketId: id,
        tickSize: 1,
        stepSize: 1,
        minQuantity: 1,
        maxQuantity: 1_000_000,
        maxPrice: 1_000_000,
        priceUpdateInterval: 15,
        fundingInterval: 0,
        interestRate: 0,
        liquidationFeeRateBps: 0,
        priceBandBps: 0,
    }
    .abi_encode();
    run_perp_dex_call(&input, GAS, ADMIN, U256::ZERO, false, ctx).unwrap()
}

/// A market written straight to storage, bypassing `addMarket`'s checks — the only way a sum past
/// 18 can exist.
fn store_market(ctx: &mut TestCtx, id: u64, bd: u32, pd: u32, mark: u64) {
    crate::tests::save_live_market(
        ctx,
        &Market {
            market_id: id,
            base_decimals: bd,
            price_decimals: pd,
            tick_size: 1,
            step_size: 1,
            min_quantity: 1,
            max_quantity: 1_000_000,
            max_price: 2 * mark,
            price_update_interval: 15,
            status: 0,
            funding_interval: 0,
            interest_rate: 0,
            liquidation_fee_rate_bps: 0,
            price_band_bps: 0,
            mark_price: mark,
            tiers: MarginTiers::default(),
            basis_mode: 0,
            deferred_work: 0,
            cumulative_funding_index: 0,
            maker_fee_ppm: 0,
            taker_fee_ppm: 0,
            min_notional: 0,
            mark_ts: 0,
        },
    )
    .unwrap();
    storage::save_mark_price(ctx, id, mark).unwrap();
}

#[test]
fn add_market_refuses_a_decimals_sum_past_18_and_writes_nothing() {
    let mut ctx = make_ctx();
    storage::save_admin(&mut ctx, ADMIN).unwrap();
    // Oracle-only price pushes (v44 V2b): the admin is this fixture's oracle too.
    storage::save_oracle(&mut ctx, ADMIN).unwrap();
    let past =
        [(10, 9), (9, 10), (18, 1), (1, 18), (18, 15), (15, 18), (17, 16), (16, 17), (18, 18)];
    for (id, (bd, pd)) in past.into_iter().enumerate() {
        assert!(bd + pd > MAX_MARKET_DECIMALS_SUM);
        let id = 100 + id as u64;
        let _ = JournalTr::take_logs(ctx.journal_mut());
        let writes = ctx.perp_write_count();
        let out = add_market(&mut ctx, id, bd, pd);
        assert!(out.reverted, "({bd}, {pd}) accepted");
        assert_eq!(reason(&out), decimals_sum_reject("addMarket"), "({bd}, {pd})");
        assert_eq!(ctx.perp_write_count(), writes, "({bd}, {pd}): a refused addMarket wrote");
        assert!(JournalTr::take_logs(ctx.journal_mut()).is_empty(), "({bd}, {pd}) logged");
        assert!(storage::load_market(&mut ctx, id).unwrap().is_none(), "({bd}, {pd}) stored");
    }
    // A field past 18 keeps its own refusal, ahead of the sum.
    for (bd, pd, field) in [(19, 0, "baseDecimals"), (0, 19, "priceDecimals"), (19, 18, "baseDecimals")] {
        let out = add_market(&mut ctx, 200, bd, pd);
        assert!(out.reverted, "({bd}, {pd}) accepted");
        assert_eq!(reason(&out), format!("addMarket: {field} must be <= 18"), "({bd}, {pd})");
    }
    assert!(storage::load_market(&mut ctx, 200).unwrap().is_none());
}

#[test]
fn add_market_accepts_a_decimals_sum_of_18_and_below() {
    let mut ctx = make_ctx();
    storage::save_admin(&mut ctx, ADMIN).unwrap();
    // Oracle-only price pushes (v44 V2b): the admin is this fixture's oracle too.
    storage::save_oracle(&mut ctx, ADMIN).unwrap();
    assert_eq!(MAX_MARKET_DECIMALS_SUM, 18);
    // At the bound, then the pairs the repo's markets use (provisioning, golden, fixtures,
    // benches).
    let pairs =
        [(9, 9), (18, 0), (0, 18), (10, 8), (8, 10), (8, 9), (5, 2), (3, 2), (0, 2), (0, 0)];
    for (id, (bd, pd)) in pairs.into_iter().enumerate() {
        assert!(bd + pd <= MAX_MARKET_DECIMALS_SUM);
        let id = 100 + id as u64;
        let out = add_market(&mut ctx, id, bd, pd);
        assert!(!out.reverted, "({bd}, {pd}) refused: {}", reason(&out));
        let m = storage::load_market(&mut ctx, id).unwrap().unwrap();
        assert_eq!((m.base_decimals, m.price_decimals), (bd, pd));
    }
}

/// `updateMarket` takes no decimals (they are immutable after `addMarket`), but it shares
/// `validate_market_bounds`, so it re-checks the STORED pair: a market at 18 updates, one stored at
/// 19 — which only a chain from before the rule could hold — is refused write-free with the
/// `updateMarket` prefix.
#[test]
fn update_market_rechecks_the_stored_decimals_sum() {
    let mut ctx = make_ctx();
    storage::save_admin(&mut ctx, ADMIN).unwrap();
    // Oracle-only price pushes (v44 V2b): the admin is this fixture's oracle too.
    storage::save_oracle(&mut ctx, ADMIN).unwrap();
    store_market(&mut ctx, M18, 9, 9, 500_000);
    store_market(&mut ctx, M19, 10, 9, 500_000);

    let out = update_market(&mut ctx, M18);
    assert!(!out.reverted, "an 18 market must update: {}", reason(&out));

    let writes = ctx.perp_write_count();
    let before = storage::load_market(&mut ctx, M19).unwrap().unwrap();
    let out = update_market(&mut ctx, M19);
    assert!(out.reverted, "a stored 19 market updated");
    assert_eq!(reason(&out), decimals_sum_reject("updateMarket"));
    assert_eq!(ctx.perp_write_count(), writes, "a refused updateMarket wrote");
    assert_eq!(storage::load_market(&mut ctx, M19).unwrap().unwrap(), before);
}

// ── The review's probes, at a sum of 18 ─────────────────────────────────────────────────────────
//
// The independent review of the 32 bound reproduced three failures on an accepted `(18, 8)` market,
// a sum of 26: A — one default 100 ppm funding epoch left a $20k long and short unable to settle
// (`math: funding payment numerator overflow`); B — a fill's maker `PositionChanged` overflowed the
// entry-price numerator AFTER the fill's perp writes (a write-then-revert, then a commit-only
// leak); C — the oracle's liquidation sweep filled a maker into that window and panicked mid-apply.
// Here are the same three scenarios on markets AT the bound, at the largest position the Q7 bound
// admits at the market's `maxPrice`, on three splits of 18 — and they all go through. These are the
// regression pins for "no window is reachable at 18". In a test build a write-then-revert is itself
// a panic (`run_perp_dex_call`'s strict backstop check), as is the sweep's mid-apply branch in any
// build.
//
// They run on `InMemoryHost`, as the review's probes did, with positions CROSSED unless a test sets
// ISOLATED through `setMarginType`.

const BOB: Address = address!("4000000000000000000000000000000000000002");
const CAROL: Address = address!("4000000000000000000000000000000000000003");
const DAVE: Address = address!("4000000000000000000000000000000000000004");
const EVE: Address = address!("4000000000000000000000000000000000000005");
/// The market the probes list.
const PROBE: u64 = 7;
const T0: u64 = 1_700_000_000;

/// A market at the bound: `maxPrice` is the ceiling, `a_max` the largest `|amount|` the Q7 bound
/// admits there (worth at most `i64::MAX` µUSDC at `maxPrice`).
#[derive(Clone, Copy, Debug)]
struct AtTheBound {
    bd: u32,
    pd: u32,
    max_price: u64,
    a_max: i64,
}

/// Three splits of 18, each at its extreme. `(18, 0)`, an ERC-20-style base: `i64::MAX` base units
/// (9.22 tokens) at $10^12, worth EXACTLY `i64::MAX` µUSDC — the largest amount there is, at the
/// largest price the bound admits for it. `(9, 9)`: 9,223.372036854 units at $10^9. `(0, 18)`:
/// 1,024,819,115,206 units at $9, a raw price of `9·10^18` (`maxPrice` itself is held to
/// `i64::MAX`).
const AT_THE_BOUND: [AtTheBound; 3] = [
    AtTheBound { bd: 18, pd: 0, max_price: 1_000_000_000_000, a_max: i64::MAX },
    AtTheBound { bd: 9, pd: 9, max_price: 1_000_000_000_000_000_000, a_max: 9_223_372_036_854 },
    AtTheBound { bd: 0, pd: 18, max_price: 9_000_000_000_000_000_000, a_max: 1_024_819_115_206 },
];

impl AtTheBound {
    /// `price · qty` in µUSDC, floored — `calc_value`, recomputed in plain `i128` (the products
    /// here stay below `10^37`).
    fn value(&self, price: u64, qty: i64) -> i128 {
        assert_eq!(self.bd + self.pd, 18);
        price as i128 * qty.unsigned_abs() as i128 * 1_000_000 / 1_000_000_000_000_000_000
    }

    /// The entry price `|vQuote| · 10^18 / (|amount| · 10^6)`, floored.
    fn entry(&self, v_quote: i128, amount: i64) -> u64 {
        u64::try_from(v_quote.abs() * 1_000_000_000_000 / amount.unsigned_abs() as i128).unwrap()
    }

    /// Lists the market through `addMarket` (`maxQuantity` = `a_max`, the largest single order the
    /// listing check admits at `maxPrice`), and checks `a_max` is the Q7 edge on the stored market.
    fn list(&self, h: &mut InMemoryHost, mark: u64) {
        storage::save_admin(h, ADMIN).unwrap();
        // Oracle-only price pushes (v44 V2b): the admin is this fixture's oracle too.
        storage::save_oracle(h, ADMIN).unwrap();
        let input = addMarketCall {
            marketId: PROBE,
            baseDecimals: self.bd,
            priceDecimals: self.pd,
            tickSize: 1,
            stepSize: 1,
            minQuantity: 1,
            maxQuantity: self.a_max as u64,
            maxPrice: self.max_price,
            priceUpdateInterval: 15,
            fundingInterval: 0,
            interestRate: 0,
            liquidationFeeRateBps: 0,
            initialMarkPrice: mark,
            priceBandBps: 0,
        }
        .abi_encode();
        let out = run_perp_dex_call(&input, GAS, ADMIN, U256::ZERO, false, h).unwrap();
        assert!(!out.reverted, "{self:?}: {}", reason(&out));
        // v46 C: `addMarket`'s initial mark is not a price (stale until the first push, Q44); the
        // fixture stamps it fresh as of the listing block instead of pushing.
        storage::save_mark_price(h, PROBE, mark).unwrap();
        let market = storage::load_market(h, PROBE).unwrap().unwrap();
        assert!(crate::math::position_fits_market(&market, mark, self.a_max), "{self:?}");
        if self.a_max < i64::MAX {
            assert!(!crate::math::position_fits_market(&market, mark, self.a_max + 1), "{self:?}");
        }
    }
}

fn fund(h: &mut InMemoryHost, user: Address, amount: u64) {
    let mut acc = storage::load_account(h, user).unwrap();
    acc.credit_perp(amount).unwrap();
    storage::save_account(h, user, acc, AccountUpdateReason::Adjustment).unwrap();
}

/// One public call that must go through; returns the logs it emitted.
fn ok_call(h: &mut InMemoryHost, who: Address, input: Vec<u8>, what: &str) -> Vec<primitives::Log> {
    h.logs.clear();
    let out = run_perp_dex_call(&input, GAS, who, U256::ZERO, false, h).unwrap();
    assert!(!out.reverted, "{what}: {}", reason(&out));
    core::mem::take(&mut h.logs)
}

fn leverage_3(h: &mut InMemoryHost, who: Address) {
    ok_call(h, who, setLeverageCall { marketId: PROBE, leverage: 3 }.abi_encode(), "setLeverage");
}

/// A GTC limit order (`side` 0 buy, 1 sell).
fn limit(
    h: &mut InMemoryHost,
    who: Address,
    side: u8,
    price: u64,
    qty: i64,
    what: &str,
) -> Vec<primitives::Log> {
    let input = placeOrderCall {
        marketId: PROBE,
        side,
        price,
        quantity: qty as u64,
        orderType: 0,
        tif: 0,
        clientOrderId: Default::default(),
        flags: 0,
    }
    .abi_encode();
    ok_call(h, who, input, what)
}

/// The `PositionChanged` rows of `user` in `logs`.
fn rows_of(logs: &[primitives::Log], user: Address) -> Vec<PositionChanged> {
    decode_events::<PositionChanged>(logs).into_iter().filter(|r| r.user == user).collect()
}

/// Probe A at 18. Both sides open the largest position the Q7 bound admits, at `maxPrice`; ONE
/// default funding epoch (100 ppm, premium 0: `Δindex = mark · 100`) passes. The old formula's
/// numerator `a_max · Δ · 10^6` is past `i128` on every split (≈ 9.2·10^38) — the review's stuck
/// state, at a payment near $922M rather than its $2. Now the ISOLATED long settles through
/// `addPositionMargin` (`FundingSettled` −922,337,203,685,478 at `(18, 0)`: it owes …477.58 and
/// pays the ceiling, Q5) and the CROSSED short through the closing fill as a maker (+…477), and
/// both close flat.
#[test]
fn probe_a_at_18_the_largest_positions_settle_a_funding_epoch() {
    for m in AT_THE_BOUND {
        let mut h = InMemoryHost::new(T0);
        m.list(&mut h, m.max_price);
        for u in [ALICE, BOB] {
            fund(&mut h, u, 4_000_000_000_000_000_000);
            leverage_3(&mut h, u);
        }
        let isolated = setMarginTypeCall { marketId: PROBE, marginType: 1 }.abi_encode();
        ok_call(&mut h, ALICE, isolated, "ALICE goes isolated");
        limit(&mut h, BOB, 1, m.max_price, m.a_max, "BOB rests the short");
        limit(&mut h, ALICE, 0, m.max_price, m.a_max, "ALICE takes the long");
        let long = storage::load_position(&mut h, ALICE, PROBE).unwrap();
        let cost = m.value(m.max_price, m.a_max);
        assert_eq!((long.amount, long.v_quote_balance as i128), (m.a_max, -cost), "{m:?}");

        let delta = m.max_price as i128 * 100;
        let a_delta = m.a_max as i128 * delta;
        assert!(a_delta.checked_mul(1_000_000).is_none(), "{m:?}: the old numerator fits");
        storage::save_funding_state(
            &mut h,
            PROBE,
            &FundingState {
                last_funding_rate: 100,
                next_funding_ts: 0,
                cumulative_funding_index: delta,
            },
        )
        .unwrap();
        // floor(∓a·Δ / 10^18): the long pays the ceiling of what it owes, the short gets the floor.
        let owed = a_delta / 1_000_000_000_000_000_000;
        let exact = a_delta % 1_000_000_000_000_000_000 == 0;
        let (pays, gets) = (-(owed + !exact as i128), owed);

        let add = addPositionMarginCall { marketId: PROBE, amount: 1_000_000 }.abi_encode();
        let logs = ok_call(&mut h, ALICE, add, "ALICE settles through addPositionMargin");
        let settled = decode_events::<FundingSettled>(&logs);
        assert_eq!(settled.len(), 1, "{m:?}");
        assert_eq!((settled[0].user, settled[0].amount as i128), (ALICE, pays), "{m:?}");
        let after = storage::load_position(&mut h, ALICE, PROBE).unwrap();
        assert_eq!(after.margin as i128, long.margin as i128 + pays + 1_000_000, "{m:?}");
        assert_eq!(after.last_funding_index, delta);

        limit(&mut h, BOB, 0, m.max_price, m.a_max, "BOB rests the close");
        let logs = limit(&mut h, ALICE, 1, m.max_price, m.a_max, "ALICE closes into it");
        let settled = decode_events::<FundingSettled>(&logs);
        assert_eq!(settled.len(), 1, "{m:?}: only BOB still had funding to settle");
        assert_eq!((settled[0].user, settled[0].amount as i128), (BOB, gets), "{m:?}");
        for u in [ALICE, BOB] {
            assert_eq!(storage::load_position(&mut h, u, PROBE).unwrap().amount, 0, "{m:?}");
        }
        if m.bd == 18 {
            assert_eq!((pays, gets), (-922_337_203_685_478, 922_337_203_685_477));
        }
    }
}

/// Probe B at 18. The mark sits 8% under `maxPrice`; ALICE buys `a_max` AT `maxPrice` in two fills
/// against two resting sells of BOB — the second takes both to the Q7 edge, `|vQuote|` the largest
/// the bound admits (`i64::MAX` at `(18, 0)`). Every fill emits both `PositionChanged` rows, with
/// the entry price at `maxPrice` and the uPnL at the mark: the entry-price numerator
/// `|vQuote| · 10^18` tops out at ≈ 9.2·10^36, and the mark valuation `mark · a_max · 10^6` below
/// it.
#[test]
fn probe_b_at_18_fills_to_the_q7_edge_emit_their_position_rows() {
    for m in AT_THE_BOUND {
        let mut h = InMemoryHost::new(T0);
        let mark = m.max_price / 100 * 92;
        m.list(&mut h, mark);
        for u in [ALICE, BOB] {
            fund(&mut h, u, 5_000_000_000_000_000_000);
            leverage_3(&mut h, u);
        }
        let (h1, h2) = (m.a_max / 2, m.a_max - m.a_max / 2);
        limit(&mut h, BOB, 1, m.max_price, h1, "BOB rests the first sell");
        limit(&mut h, BOB, 1, m.max_price, h2, "BOB rests the second sell");
        let mut filled = 0i64;
        let mut cost = 0i128;
        for (i, q) in [h1, h2].into_iter().enumerate() {
            let logs = limit(&mut h, ALICE, 0, m.max_price, q, "ALICE takes");
            assert_eq!(decode_events::<Trade>(&logs).len(), 1, "{m:?} fill {i}");
            filled += q;
            cost += m.value(m.max_price, q);
            for (user, sign) in [(ALICE, 1i64), (BOB, -1)] {
                let rows = rows_of(&logs, user);
                assert_eq!(rows.len(), 1, "{m:?} fill {i} {user}");
                let r = &rows[0];
                let want = (sign * filled, -(sign as i128) * cost);
                assert_eq!((r.amount, r.vQuoteBalance as i128), want, "{m:?} fill {i}");
                assert_eq!(r.entryPrice, m.entry(cost, filled), "{m:?} fill {i}");
                assert_eq!(r.entryPrice, m.max_price, "{m:?} fill {i}: entry = the fill price");
                let upnl = sign as i128 * (m.value(mark, filled) - cost);
                assert_eq!(r.unrealizedProfit as i128, upnl, "{m:?} fill {i}");
            }
        }
        assert_eq!(filled, m.a_max);
        let pos = storage::load_position(&mut h, BOB, PROBE).unwrap();
        assert_eq!((pos.amount, pos.v_quote_balance as i128), (-m.a_max, cost));
        if m.bd == 18 {
            assert_eq!(cost, i64::MAX as i128, "(18, 0): the largest vQuote there is");
        }
    }
}

/// Probe C at 18 — the review's sweep panic, at the largest sizes. BOB holds a CROSSED long of
/// `a_max − a` bought at `maxPrice` (8.7% over the mark); ALICE a CROSSED 3x long of `a` (≈ 43% of
/// `a_max`) at the mark, wallet 33.75% of its notional. The oracle drops 10% (ALICE stays healthy),
/// BOB bids `a` 10% under the new mark, and the next tick (−12.2%) liquidates ALICE in the
/// sweep: her close fills BOB's bid, taking BOB to EXACTLY the Q7 edge — `i64::MAX` base units at
/// `(18, 0)` — with `|vQuote|` ≈ 8.2·10^18 (the review's `(18, 8)` sweep panicked at 1.74·10^12).
/// The sweep completes: a `Liquidation` for ALICE, a `PositionChanged` for BOB with his averaged
/// entry, ALICE flat.
#[test]
fn probe_c_at_18_the_sweep_fills_a_maker_to_the_q7_edge_and_completes() {
    for m in AT_THE_BOUND {
        let mut h = InMemoryHost::new(T0);
        let mark0 = m.max_price / 100 * 92;
        m.list(&mut h, mark0);
        let a = m.a_max / 100 * 43;
        let bob_first = m.a_max - a;
        let alice_wallet = (m.value(mark0, a) * 3375 / 10_000) as u64;
        fund(&mut h, ALICE, alice_wallet);
        fund(&mut h, BOB, 6_000_000_000_000_000_000);
        fund(&mut h, CAROL, 4_000_000_000_000_000_000);
        fund(&mut h, DAVE, 4_000_000_000_000_000_000);
        for u in [ALICE, BOB, CAROL, DAVE] {
            leverage_3(&mut h, u);
        }
        limit(&mut h, CAROL, 1, m.max_price, bob_first, "CAROL rests");
        limit(&mut h, BOB, 0, m.max_price, bob_first, "BOB takes the long");
        limit(&mut h, DAVE, 1, mark0, a, "DAVE rests");
        limit(&mut h, ALICE, 0, mark0, a, "ALICE takes the long");

        let p1 = mark0 / 10 * 9;
        h.now = T0 + 30;
        let tick = updateIndexPriceCall { marketId: PROBE, indexPrice: p1, timestamp: T0 + 30 };
        let input = tick.abi_encode();
        let logs = ok_call(&mut h, ADMIN, input, "oracle −10%");
        assert!(decode_events::<Liquidation>(&logs).is_empty(), "{m:?}: liquidated too early");
        assert_eq!(storage::load_mark_price(&mut h, PROBE).unwrap(), p1, "{m:?}");
        let bid = p1 / 10 * 9;
        limit(&mut h, BOB, 0, bid, a, "BOB bids under the mark");

        let p2 = p1 / 180 * 158;
        h.now = T0 + 60;
        let tick = updateIndexPriceCall { marketId: PROBE, indexPrice: p2, timestamp: T0 + 60 };
        let input = tick.abi_encode();
        let logs = ok_call(&mut h, ADMIN, input, "oracle −12.2%: the sweep");
        let liq = decode_events::<Liquidation>(&logs);
        assert_eq!(liq.len(), 1, "{m:?}");
        assert_eq!((liq[0].user, liq[0].amount), (ALICE, a), "{m:?}");
        assert_eq!(storage::load_position(&mut h, ALICE, PROBE).unwrap().amount, 0, "{m:?}");

        let v_quote = m.value(m.max_price, bob_first) + m.value(bid, a);
        let rows = rows_of(&logs, BOB);
        let r = rows.last().unwrap_or_else(|| panic!("{m:?}: no BOB row"));
        assert_eq!((r.amount, r.vQuoteBalance as i128), (m.a_max, -v_quote), "{m:?}");
        assert_eq!(r.entryPrice, m.entry(v_quote, m.a_max), "{m:?}");
        assert_eq!(r.unrealizedProfit as i128, m.value(p2, m.a_max) - v_quote, "{m:?}");
        let pos = storage::load_position(&mut h, BOB, PROBE).unwrap();
        assert_eq!((pos.amount, pos.v_quote_balance as i128), (m.a_max, -v_quote), "{m:?}");
        if m.bd == 18 {
            assert_eq!(v_quote, 8_212_822_503_008_819_151, "{m:?}");
        }
    }
}

// ── Review 2026-11-21: an ISOLATED long whose credit is past `i64` ───────────────────────────────
//
// Not a `10^sum` window: the same at every decimals sum (the sum-6 market below is the control). A
// long bought at `maxPrice` to the Q7 edge has `|vQuote| ≈ i64::MAX`; a funding DEBT then takes its
// margin below zero, so `|vQuote + margin| > i64::MAX` while every valuation of the position (at
// most its value at `maxPrice`) stays inside `i64`. Its bankruptcy price is therefore past every
// price whose value `i64` holds, and `calc_bankruptcy_price` used to refuse it at its equity
// re-check ("math: signed value exceeds i64") — after the liquidation's funding settlement had been
// written: in the oracle's sweep the isolated-liquidation `panic!`, in `liquidate()` a
// write-then-revert (then a commit-only leak). Now it answers `u64::MAX` for such a long, and ADL
// holds that at `maxPrice` under `LoserOnly` (`risk::adl::isolated_adl_price`), the shortfall
// booked as bad debt like any capped long's.

/// Markets at the Q7 edge whose `(bd, pd)` need not sum to 18: `(6, 0)`, 9.223372 tokens at
/// $10^12 (9,223,372·10^12 µUSDC, the largest amount whose value `i64` holds), then the three
/// splits of 18.
const CREDIT_PAST_I64: [AtTheBound; 4] = [
    AtTheBound { bd: 6, pd: 0, max_price: 1_000_000_000_000, a_max: 9_223_372 },
    AT_THE_BOUND[0],
    AT_THE_BOUND[1],
    AT_THE_BOUND[2],
];

/// `calc_value` at any decimals sum, in plain `i128`.
fn value_at(m: &AtTheBound, price: u64, qty: i64) -> i128 {
    price as i128 * qty.unsigned_abs() as i128 * 1_000_000 / 10i128.pow(m.bd + m.pd)
}

/// One run of the review's `E100-1`, on `m`. ALICE (ISOLATED, 3x) buys `a_max` at `maxPrice` from
/// BOB (3x, ISOLATED or CROSSED per `bob_isolated`), on an empty book otherwise. A funding index
/// that makes her owe her whole silo plus 1% of the cost is stored; then `trigger` liquidates her —
/// the oracle's sweep (an update at `maxPrice`) or a keeper's `liquidate()`. Returns nothing: every
/// check is an assertion.
fn credit_past_i64_is_adld_at_max_price(m: AtTheBound, bob_isolated: bool, sweep: bool) {
    let what = format!("{m:?} bob_isolated {bob_isolated} sweep {sweep}");
    let mut h = InMemoryHost::new(T0);
    m.list(&mut h, m.max_price);
    let cost = value_at(&m, m.max_price, m.a_max);
    fund(&mut h, ALICE, (cost / 3 + 1) as u64);
    fund(&mut h, BOB, 5_000_000_000_000_000_000);
    for u in [ALICE, BOB] {
        leverage_3(&mut h, u);
    }
    let isolated = setMarginTypeCall { marketId: PROBE, marginType: 1 }.abi_encode();
    ok_call(&mut h, ALICE, isolated.clone(), "ALICE goes isolated");
    if bob_isolated {
        ok_call(&mut h, BOB, isolated, "BOB goes isolated");
    }
    limit(&mut h, BOB, 1, m.max_price, m.a_max, "BOB rests the short");
    limit(&mut h, ALICE, 0, m.max_price, m.a_max, "ALICE takes the long");
    let opened = storage::load_position(&mut h, ALICE, PROBE).unwrap();
    assert_eq!((opened.amount, opened.v_quote_balance as i128), (m.a_max, -cost), "{what}");
    let m0 = opened.margin as i128;
    let sum = |h: &mut InMemoryHost| -> i128 {
        let mut s = storage::load_insurance_fund(h).unwrap();
        for u in [ALICE, BOB] {
            let a = storage::load_account(h, u).unwrap();
            let p = storage::load_position(h, u, PROBE).unwrap();
            s += a.perp_wallet_balance as i128 + p.margin as i128 + p.v_quote_balance as i128;
        }
        s
    };
    let before = sum(&mut h);

    // `Δ = ⌈(m0 + cost/100) · 10^sum / a_max⌉`: ALICE owes at least her silo plus 1% of the cost.
    let owe = m0 + cost / 100;
    let scale = 10i128.pow(m.bd + m.pd);
    let delta = (owe * scale + m.a_max as i128 - 1) / m.a_max as i128;
    let state = FundingState {
        last_funding_rate: 100,
        next_funding_ts: 0,
        cumulative_funding_index: delta,
    };
    storage::save_funding_state(&mut h, PROBE, &state).unwrap();

    let logs = if sweep {
        h.now = T0 + 30;
        let tick =
            updateIndexPriceCall { marketId: PROBE, indexPrice: m.max_price, timestamp: T0 + 30 };
        ok_call(&mut h, ADMIN, tick.abi_encode(), "the oracle's sweep")
    } else {
        let liquidate = liquidateCall { user: ALICE, marketId: PROBE }.abi_encode();
        ok_call(&mut h, CAROL, liquidate, "a keeper's liquidate()")
    };
    let settled = decode_events::<FundingSettled>(&logs);
    let paid = |u: Address| -> i128 {
        let rows: Vec<_> = settled.iter().filter(|e| e.user == u).collect();
        assert_eq!(rows.len(), 1, "{what}: {u}'s funding settles once");
        rows[0].amount as i128
    };
    let (pay, gets) = (paid(ALICE), paid(BOB));
    assert!(pay <= -owe, "{what}: ALICE owes her silo and 1% more");
    // The state that used to fail: valued inside `i64`, credit past it.
    let credit = -cost + m0 + pay;
    assert!(credit < -(i64::MAX as i128), "{what}: credit {credit}");
    assert!(cost <= i64::MAX as i128, "{what}");

    let liq = decode_events::<Liquidation>(&logs);
    assert_eq!(liq.len(), 1, "{what}");
    assert_eq!((liq[0].user, liq[0].amount), (ALICE, m.a_max), "{what}");
    let adls: Vec<_> =
        decode_events::<Adl>(&logs).iter().map(|a| (a.adlUser, a.qty, a.price)).collect();
    assert_eq!(adls, vec![(BOB, m.a_max as u64, m.max_price)], "{what}: ADL held at maxPrice");
    for u in [ALICE, BOB] {
        assert_eq!(storage::load_position(&mut h, u, PROBE).unwrap().amount, 0, "{what}: {u}");
    }
    // Sold at her own entry: no PnL, so her shortfall is exactly the debt past her silo — bad debt,
    // with no fund to cover it: the empty fund takes it all and goes below zero by it (O15),
    // `InsuranceFundDepleted` reporting all of it. BOB is paid in full.
    let shortfall = -(m0 + pay);
    let depleted: Vec<i128> =
        decode_events::<InsuranceFundDepleted>(&logs).iter().map(|e| e.badDebt as i128).collect();
    assert_eq!(depleted, vec![shortfall], "{what}");
    assert_eq!(storage::load_insurance_fund(&mut h).unwrap(), -shortfall, "{what}");
    // Nothing socialised: only the funding moves the custody sum.
    let moved = pay + gets;
    assert_eq!(sum(&mut h), before + moved, "{what}: only the funding moves it");
}

/// **The oracle's sweep** used to `panic!` here ("an isolated liquidation failed … signed value
/// exceeds i64"). Every market, with BOB's position ISOLATED and CROSSED.
#[test]
fn an_isolated_long_whose_credit_is_past_i64_is_adld_at_max_price_in_the_sweep() {
    for m in CREDIT_PAST_I64 {
        for bob_isolated in [true, false] {
            credit_past_i64_is_adld_at_max_price(m, bob_isolated, true);
        }
    }
}

/// **A keeper's `liquidate()`** used to revert after the funding settlement's perp writes (commit-
/// only #23; in a debug build the call shell's tripwire panics). Same cases.
#[test]
fn an_isolated_long_whose_credit_is_past_i64_is_adld_at_max_price_on_liquidate() {
    for m in CREDIT_PAST_I64 {
        for bob_isolated in [true, false] {
            credit_past_i64_is_adld_at_max_price(m, bob_isolated, false);
        }
    }
}

// ── Review 2026-11-21, round 2: the same long, closed through the BOOK just above the gate ───────
//
// The maintenance verdict values the position in `i64` (`isolated_maintenance_verdict`'s
// `calc_position_equity`), so the long above is `Faulted` at a mark under `gate`, the first at
// which `value(mark) + credit` fits. Just above `gate` the verdict passes, and a bid inside the
// band but below `gate` takes the close: worth less than `|credit| − 2^63`, so the close credit
// `credit + value(fill)` is below `i64::MIN`. `apply_position_fill` summed it in `i64` and refused
// it ("settlement: close credit overflow") after the liquidation's funding settlement and cancels
// were written — the sweep's `panic!`, a `liquidate()` write-then-revert. An ISOLATED insolvent
// close now sums it in `i128`: the whole deficit is bad debt.

/// The smallest mark at which `value(mark, a_max) + credit` is inside `i64` — the verdict's gate.
fn equity_gate(m: &AtTheBound, credit: i128) -> u64 {
    let need = i64::MIN as i128 - credit;
    assert!(need > 0, "{m:?}: credit {credit} is inside i64");
    let mut p = (need * 10i128.pow(m.bd + m.pd) / (m.a_max as i128 * 1_000_000)) as u64;
    while value_at(m, p, m.a_max) < need {
        p += 1;
    }
    while value_at(m, p - 1, m.a_max) >= need {
        p -= 1;
    }
    p
}

/// The rows `absorb_bad_debt_into_insurance_fund` publishes for `bad_debt` (one absorption, at
/// most `u64::MAX`) against a fund of `fund`: the WHOLE amount (O15 — the signed fund goes below
/// zero by what it cannot cover) as `InsuranceFundChanged` `(delta, newBalance)` in pieces of at
/// most `2^63` (an `int64` delta holds `−2^63` and no less), each with the balance after it, then
/// `InsuranceFundDepleted` for the part the fund's positive balance did not cover (Q22).
fn absorbed_rows(fund: i128, bad_debt: i128) -> (Vec<(i64, i128)>, Vec<i128>) {
    let mut changed = vec![];
    let mut left = bad_debt;
    while left > 0 {
        let piece = left.min(1 << 63);
        left -= piece;
        changed.push((i64::try_from(-piece).unwrap(), fund - bad_debt + left));
    }
    let covered = bad_debt.min(fund.max(0));
    let uncovered = if bad_debt > covered { vec![bad_debt - covered] } else { vec![] };
    (changed, uncovered)
}

/// `(InsuranceFundChanged (delta, newBalance), InsuranceFundDepleted badDebt)` rows in `logs`.
fn fund_rows(logs: &[primitives::Log]) -> (Vec<(i64, i128)>, Vec<i128>) {
    let changed = decode_events::<InsuranceFundChanged>(logs);
    let depleted = decode_events::<InsuranceFundDepleted>(logs);
    (
        changed.iter().map(|e| (e.delta, e.newBalance)).collect(),
        depleted.iter().map(|e| e.badDebt as i128).collect(),
    )
}

/// The review's probe, on `m`: ALICE (ISOLATED, 3x) buys `a_max` at `maxPrice` from BOB (ISOLATED
/// or CROSSED per `bob_isolated`) and owes her silo plus 1% of the cost in funding, as in
/// [`credit_past_i64_is_adld_at_max_price`]. CAROL rests a bid of `a_max` at 95% of the gate; the
/// mark goes to 102% of it — through the oracle (`sweep`) or stored for a keeper's `liquidate()`.
/// The liquidation sells the whole position to CAROL's bid, and everything past ALICE's silo is bad
/// debt — more than `i64::MAX` of it, absorbed by a fund of `fund_if` ([`absorbed_rows`]).
fn credit_past_i64_closes_through_the_book(
    m: AtTheBound,
    bob_isolated: bool,
    sweep: bool,
    fund_if: u64,
) {
    let what = format!("{m:?} bob_isolated {bob_isolated} sweep {sweep} fund {fund_if}");
    let mut h = InMemoryHost::new(T0);
    m.list(&mut h, m.max_price);
    let cost = value_at(&m, m.max_price, m.a_max);
    fund(&mut h, ALICE, (cost / 3 + 1) as u64);
    fund(&mut h, BOB, 5_000_000_000_000_000_000);
    fund(&mut h, CAROL, 1_000_000_000_000_000_000);
    for u in [ALICE, BOB, CAROL] {
        leverage_3(&mut h, u);
    }
    let isolated = setMarginTypeCall { marketId: PROBE, marginType: 1 }.abi_encode();
    ok_call(&mut h, ALICE, isolated.clone(), "ALICE goes isolated");
    if bob_isolated {
        ok_call(&mut h, BOB, isolated, "BOB goes isolated");
    }
    limit(&mut h, BOB, 1, m.max_price, m.a_max, "BOB rests the short");
    limit(&mut h, ALICE, 0, m.max_price, m.a_max, "ALICE takes the long");
    let opened = storage::load_position(&mut h, ALICE, PROBE).unwrap();
    assert_eq!((opened.amount, opened.v_quote_balance as i128), (m.a_max, -cost), "{what}");
    let m0 = opened.margin as i128;

    // ALICE owes at least her silo plus 1% of the cost, and pays the ceiling (Q5).
    let owe = m0 + cost / 100;
    let scale = 10i128.pow(m.bd + m.pd);
    let delta = (owe * scale + m.a_max as i128 - 1) / m.a_max as i128;
    let pay = -((m.a_max as i128 * delta + scale - 1) / scale);
    let credit = -cost + m0 + pay;
    let gate = equity_gate(&m, credit);
    let (mark, bid) = (gate / 100 * 102, gate / 100 * 95);
    let fill = value_at(&m, bid, m.a_max);
    assert!(credit + fill < i64::MIN as i128, "{what}: the close credit is past i64");
    limit(&mut h, CAROL, 0, bid, m.a_max, "CAROL rests the bid");

    let sum = |h: &mut InMemoryHost| -> i128 {
        let mut s = storage::load_insurance_fund(h).unwrap();
        for u in [ALICE, BOB, CAROL, ADMIN] {
            let a = storage::load_account(h, u).unwrap();
            let p = storage::load_position(h, u, PROBE).unwrap();
            s += a.perp_wallet_balance as i128 + p.margin as i128 + p.v_quote_balance as i128;
        }
        s
    };
    storage::save_insurance_fund(&mut h, i128::from(fund_if)).unwrap();
    let before = sum(&mut h);
    let alice_wallet = storage::load_account(&mut h, ALICE).unwrap().perp_wallet_balance;
    let state = FundingState {
        last_funding_rate: 100,
        next_funding_ts: 0,
        cumulative_funding_index: delta,
    };
    storage::save_funding_state(&mut h, PROBE, &state).unwrap();

    let logs = if sweep {
        h.now = T0 + 30;
        let tick = updateIndexPriceCall { marketId: PROBE, indexPrice: mark, timestamp: T0 + 30 };
        ok_call(&mut h, ADMIN, tick.abi_encode(), "the oracle's sweep")
    } else {
        storage::save_mark_price(&mut h, PROBE, mark).unwrap();
        let liquidate = liquidateCall { user: ALICE, marketId: PROBE }.abi_encode();
        ok_call(&mut h, DAVE, liquidate, "a keeper's liquidate()")
    };
    assert_eq!(storage::load_mark_price(&mut h, PROBE).unwrap(), mark, "{what}");
    let settled = decode_events::<FundingSettled>(&logs);
    let alice_paid: Vec<i128> =
        settled.iter().filter(|e| e.user == ALICE).map(|e| e.amount).collect();
    assert_eq!(alice_paid, vec![pay], "{what}");
    let gets: i128 = settled.iter().filter(|e| e.user != ALICE).map(|e| e.amount).sum();

    let liq = decode_events::<Liquidation>(&logs);
    assert_eq!(liq.len(), 1, "{what}");
    assert_eq!((liq[0].user, liq[0].amount, liq[0].reward), (ALICE, m.a_max, 0), "{what}");
    assert!(decode_events::<Adl>(&logs).is_empty(), "{what}: the book took all of it");
    let trades: Vec<_> =
        decode_events::<Trade>(&logs).iter().map(|t| (t.maker, t.price, t.quantity)).collect();
    assert_eq!(trades, vec![(CAROL, bid, m.a_max as u64)], "{what}");
    let alice = storage::load_position(&mut h, ALICE, PROBE).unwrap();
    assert_eq!((alice.amount, alice.margin, alice.v_quote_balance), (0, 0, 0), "{what}");
    let after_wallet = storage::load_account(&mut h, ALICE).unwrap().perp_wallet_balance;
    assert_eq!(after_wallet, alice_wallet, "{what}: an isolated loss never reaches the wallet");
    let carol = storage::load_position(&mut h, CAROL, PROBE).unwrap();
    assert_eq!((carol.amount, carol.v_quote_balance as i128), (m.a_max, -fill), "{what}");

    // The close credit, negated: past `i64::MAX`, and all of it bad debt — ALL of it the fund's
    // (O15: what it cannot cover takes it below zero; an empty fund: all of it
    // `InsuranceFundDepleted`, and the fund ends at minus the debt).
    let bad_debt = -(credit + fill);
    assert!(bad_debt > i64::MAX as i128, "{what}");
    assert_eq!(fund_rows(&logs), absorbed_rows(fund_if as i128, bad_debt), "{what}");
    let fund_after = storage::load_insurance_fund(&mut h).unwrap();
    assert_eq!(fund_after, fund_if as i128 - bad_debt, "{what}");
    // Nothing is socialised any more: the fund carries the whole debt, so only the funding moves
    // the custody sum.
    let moved = pay + gets;
    assert_eq!(sum(&mut h), before + moved, "{what}: only the funding moves it");
}

/// **The oracle's sweep** `panic!`ked here ("an isolated liquidation failed … settlement: close
/// credit overflow"). Every market, with BOB's position ISOLATED and CROSSED.
#[test]
fn an_isolated_long_whose_credit_is_past_i64_closes_through_the_book_in_the_sweep() {
    for m in CREDIT_PAST_I64 {
        for bob_isolated in [true, false] {
            credit_past_i64_closes_through_the_book(m, bob_isolated, true, 0);
        }
    }
}

/// **A keeper's `liquidate()`** reverted after the funding settlement's and the cancels' perp
/// writes (then a commit-only leak; in a test build the call shell's strict backstop check panics).
/// Same cases.
#[test]
fn an_isolated_long_whose_credit_is_past_i64_closes_through_the_book_on_liquidate() {
    for m in CREDIT_PAST_I64 {
        for bob_isolated in [true, false] {
            credit_past_i64_closes_through_the_book(m, bob_isolated, false, 0);
        }
    }
}

// ── Review 2026-11-21, round 3: that bad debt against a fund of `2^63` or more ───────────────────
//
// More than `2^63` of bad debt meets a fund that can absorb more than `2^63` of it. The amount was
// narrowed to `i64` for `InsuranceFundChanged.delta` AFTER the fund write ("settlement: bad-debt
// IF absorption: value exceeds i64::MAX"): the sweep's `panic!`, a `liquidate()` write-then-revert
// (13 perp writes). It is published in two rows now (`absorb_bad_debt_into_insurance_fund`). A
// fund that large takes admin deposits (`depositInsuranceFund` adds in `u64`); it is stored
// directly here.

/// **The liquidation's book leg**, through the oracle's sweep and a keeper's `liquidate()`, into a
/// fund of exactly `2^63` (one row at `i64::MIN`, the rest `InsuranceFundDepleted`), of `2^63` and
/// $1 (two rows, the rest depleted) and of `u64::MAX` (two rows, nothing depleted).
#[test]
fn an_isolated_long_whose_credit_is_past_i64_closes_through_the_book_into_a_fund_past_i64() {
    for m in CREDIT_PAST_I64 {
        for bob_isolated in [true, false] {
            for sweep in [true, false] {
                for fund_if in [1 << 63, (1 << 63) + 1_000_000, u64::MAX] {
                    credit_past_i64_closes_through_the_book(m, bob_isolated, sweep, fund_if);
                }
            }
        }
    }
}

/// How the long of [`credit_past_i64_closes_through_the_book`] is closed through the book outside a
/// liquidation of her own — the routes on which `apply_position_fill` (4e784e7a) turned a refusal
/// into a fill with bad debt past `i64`.
#[derive(Clone, Copy, Debug)]
enum OrdinaryClose {
    /// Her own reduce-only IOC sell into CAROL's bid at 95% of the gate, the mark at `pct`% of it.
    /// Before 4e784e7a a clean revert ("settlement: close credit overflow").
    Own { pct: u64 },
    /// Her reduce-only ask at 95% of the gate, rested while she was healthy, taken by DAVE's IOC
    /// buy at a mark of 97%. Before: the maker trial's reason-2 cancel.
    Taker,
    /// The same ask taken by the liquidation of EVE's ISOLATED short (sold to CAROL at half the
    /// gate), a keeper's `liquidate(EVE)` at a mark of 97% (the oracle's sweep until T2, which since
    /// liquidates ALICE first). Before: reason 2, and EVE ADL'd.
    Liquidation,
}

/// ALICE as in [`credit_past_i64_closes_through_the_book`] (BOB ISOLATED), on a market with the
/// band disabled (her ask rests at 1% of the `maxPrice` mark), closed by `how` into a fund of
/// `fund_if`. She fills whole at 95% of the gate and goes flat with her wallet untouched; her
/// deficit — past `i64::MAX` — and, on a liquidation, EVE's are bad debt, absorbed in that order.
fn credit_past_i64_closes_outside_her_liquidation(m: AtTheBound, how: OrdinaryClose, fund_if: u64) {
    let what = format!("{m:?} {how:?} fund {fund_if}");
    let mut h = InMemoryHost::new(T0);
    m.list(&mut h, m.max_price);
    let mut market = storage::load_market(&mut h, PROBE).unwrap().unwrap();
    market.price_band_bps = 10_000;
    storage::save_market(&mut h, &market).unwrap();
    let cost = value_at(&m, m.max_price, m.a_max);
    fund(&mut h, ALICE, (cost / 3 + 1) as u64);
    fund(&mut h, BOB, 5_000_000_000_000_000_000);
    for u in [CAROL, DAVE, EVE] {
        fund(&mut h, u, 4_000_000_000_000_000_000);
    }
    for u in [ALICE, BOB, CAROL, DAVE, EVE] {
        leverage_3(&mut h, u);
    }
    let isolated = setMarginTypeCall { marketId: PROBE, marginType: 1 }.abi_encode();
    for u in [ALICE, BOB, EVE] {
        ok_call(&mut h, u, isolated.clone(), "isolated");
    }
    limit(&mut h, BOB, 1, m.max_price, m.a_max, "BOB rests the short");
    limit(&mut h, ALICE, 0, m.max_price, m.a_max, "ALICE takes the long");
    let m0 = storage::load_position(&mut h, ALICE, PROBE).unwrap().margin as i128;
    let owe = m0 + cost / 100;
    let scale = 10i128.pow(m.bd + m.pd);
    let delta = (owe * scale + m.a_max as i128 - 1) / m.a_max as i128;
    let pay = -((m.a_max as i128 * delta + scale - 1) / scale);
    let credit = -cost + m0 + pay;
    let gate = equity_gate(&m, credit);
    let price = gate / 100 * 95;
    let fill = value_at(&m, price, m.a_max);
    assert!(credit + fill < i64::MIN as i128, "{what}: the close credit is past i64");
    // `placeOrder` flags bit 0: reduce-only.
    let order = |side: u8, tif: u8, reduce_only: bool| {
        placeOrderCall {
            marketId: PROBE,
            side,
            price,
            quantity: m.a_max as u64,
            orderType: 0,
            tif,
            clientOrderId: Default::default(),
            flags: reduce_only as u8,
        }
        .abi_encode()
    };
    match how {
        OrdinaryClose::Own { .. } => {
            limit(&mut h, CAROL, 0, price, m.a_max, "CAROL rests the bid");
        }
        _ => {
            ok_call(&mut h, ALICE, order(1, 0, true), "ALICE rests a reduce-only ask, healthy");
        }
    }
    let state = FundingState {
        last_funding_rate: 100,
        next_funding_ts: 0,
        cumulative_funding_index: delta,
    };
    storage::save_funding_state(&mut h, PROBE, &state).unwrap();
    // EVE's short, opened at the funding index ALICE owes at (nothing pending for her).
    let eve_bad_debt = if let OrdinaryClose::Liquidation = how {
        let half = gate / 2;
        storage::save_mark_price(&mut h, PROBE, half).unwrap();
        limit(&mut h, CAROL, 0, half, m.a_max, "CAROL bids half the gate");
        let sell = placeOrderCall {
            marketId: PROBE,
            side: 1,
            price: half,
            quantity: m.a_max as u64,
            orderType: 0,
            tif: 1,
            clientOrderId: Default::default(),
            flags: 0,
        };
        ok_call(&mut h, EVE, sell.abi_encode(), "EVE sells to CAROL");
        let eve = storage::load_position(&mut h, EVE, PROBE).unwrap();
        assert_eq!(eve.amount, -m.a_max, "{what}");
        // Her close buys ALICE's ask: everything past her silo is hers to owe.
        -(eve.margin as i128 + eve.v_quote_balance as i128 - fill)
    } else {
        0
    };
    storage::save_insurance_fund(&mut h, i128::from(fund_if)).unwrap();
    let users = [ALICE, BOB, CAROL, DAVE, EVE, ADMIN];
    let sum = |h: &mut InMemoryHost| -> i128 {
        let mut s = storage::load_insurance_fund(h).unwrap();
        for u in users {
            let a = storage::load_account(h, u).unwrap();
            let p = storage::load_position(h, u, PROBE).unwrap();
            s += a.perp_wallet_balance as i128 + p.margin as i128 + p.v_quote_balance as i128;
        }
        s
    };
    let before = sum(&mut h);
    let alice_wallet = storage::load_account(&mut h, ALICE).unwrap().perp_wallet_balance;

    let (logs, maker) = match how {
        OrdinaryClose::Own { pct } => {
            storage::save_mark_price(&mut h, PROBE, gate / 100 * pct).unwrap();
            (ok_call(&mut h, ALICE, order(1, 1, true), "ALICE's own close"), CAROL)
        }
        OrdinaryClose::Taker => {
            storage::save_mark_price(&mut h, PROBE, gate / 100 * 97).unwrap();
            (ok_call(&mut h, DAVE, order(0, 1, false), "DAVE takes ALICE's ask"), ALICE)
        }
        OrdinaryClose::Liquidation => {
            // A keeper's `liquidate(EVE)` at a mark of 97%, not the oracle's sweep: since T2 the
            // sweep would reach ALICE first — her verdict is taken in `i128` (D5-c), and at that
            // mark she is past bankruptcy, so it liquidates her (it used to find her unvaluable and
            // skip her). This route is about her ask as a MAKER in someone else's liquidation.
            storage::save_mark_price(&mut h, PROBE, gate / 100 * 97).unwrap();
            let liquidate = liquidateCall { user: EVE, marketId: PROBE }.abi_encode();
            (ok_call(&mut h, DAVE, liquidate, "a keeper's liquidate(EVE)"), ALICE)
        }
    };
    let settled = decode_events::<FundingSettled>(&logs);
    let alice_paid: Vec<i128> =
        settled.iter().filter(|e| e.user == ALICE).map(|e| e.amount).collect();
    assert_eq!(alice_paid, vec![pay], "{what}");
    let gets: i128 = settled.iter().filter(|e| e.user != ALICE).map(|e| e.amount).sum();
    let trades: Vec<_> =
        decode_events::<Trade>(&logs).iter().map(|t| (t.maker, t.price, t.quantity)).collect();
    assert_eq!(trades, vec![(maker, price, m.a_max as u64)], "{what}");
    let cancels: Vec<_> =
        decode_events::<OrderCancelled>(&logs).iter().map(|c| (c.user, c.reason)).collect();
    assert_eq!(cancels, vec![], "{what}: no reason-2 cancel");
    let liquidated: Vec<_> = decode_events::<Liquidation>(&logs).iter().map(|l| l.user).collect();
    let want = if let OrdinaryClose::Liquidation = how { vec![EVE] } else { vec![] };
    assert_eq!(liquidated, want, "{what}");
    assert!(decode_events::<Adl>(&logs).is_empty(), "{what}");
    let alice = storage::load_position(&mut h, ALICE, PROBE).unwrap();
    assert_eq!((alice.amount, alice.margin, alice.v_quote_balance), (0, 0, 0), "{what}");
    let after_wallet = storage::load_account(&mut h, ALICE).unwrap().perp_wallet_balance;
    assert_eq!(after_wallet, alice_wallet, "{what}: an isolated loss never reaches the wallet");

    let bad_debt = -(credit + fill);
    assert!(bad_debt > i64::MAX as i128, "{what}");
    let (mut changed, mut uncovered) = absorbed_rows(fund_if as i128, bad_debt);
    let rest = fund_if as i128 - bad_debt;
    if eve_bad_debt > 0 {
        let (c, u) = absorbed_rows(rest, eve_bad_debt);
        changed.extend(c);
        uncovered.extend(u);
    }
    assert_eq!(fund_rows(&logs), (changed, uncovered), "{what}");
    let fund_after = storage::load_insurance_fund(&mut h).unwrap();
    assert_eq!(fund_after, rest - eve_bad_debt.max(0), "{what}");
    // The fund carries every debt in full (O15): only the funding moves the custody sum.
    let moved = pay + gets;
    assert_eq!(sum(&mut h), before + moved, "{what}: only the funding moves it");
}

/// **Her own reduce-only close** (mark under and over the gate), **a taker on her resting
/// reduce-only ask**, and **the liquidation of another position through that ask**, against an
/// empty fund and one past `i64::MAX`. With the fund past `i64::MAX` each was a write-then-revert
/// (the close: 6 perp writes; the taker: 1) or the sweep's `panic!` before the absorption was
/// published in pieces.
#[test]
fn an_isolated_long_whose_credit_is_past_i64_closes_outside_her_liquidation() {
    let routes = [
        OrdinaryClose::Own { pct: 90 },
        OrdinaryClose::Own { pct: 102 },
        OrdinaryClose::Taker,
        OrdinaryClose::Liquidation,
    ];
    for m in CREDIT_PAST_I64 {
        for how in routes {
            for fund_if in [0, (1 << 63) + 1_000_000, u64::MAX] {
                credit_past_i64_closes_outside_her_liquidation(m, how, fund_if);
            }
        }
    }
}

// ── Review 2026-11-21, round 3: an ADL whose two shortfalls together pass `u64` ──────────────────
//
// `run_adl` summed the fills' bad debt in a saturating `u64`. Since an ISOLATED insolvent close's
// credit is summed in `i128` (4e784e7a) an ISOLATED fallback-tier winner may bring more than
// `i64::MAX` of its own, and with a loser's near `i64::MAX` the sum passed `u64::MAX`: the excess
// was never recorded (`InsuranceFundDepleted.badDebt = u64::MAX`), the custody sum short of the
// funding plus the published bad debt. It is summed in `u128` and absorbed in `u64` pieces.

/// EVE (ISOLATED 3x) shorts `a_max` to CAROL (ISOLATED) at 1/1000 of `maxPrice`; ALICE holds the
/// review's credit-past-`i64` long. EVE owes `i64::MAX − silo + 10` in funding (her anchor is set
/// above the index), so she has no bankruptcy price and is ADL'd at one price unit, `LoserOnly`;
/// CAROL's funding would take her silo past `i64::MIN` (her anchor far below), so she is passed
/// over; ALICE, under water at the mark, is the fallback tier's winner under `BothSides`. A keeper's
/// `liquidate(EVE)` at that mark liquidates EVE against a fund of `fund_if`. (It was the oracle's
/// sweep until T2: since then ALICE and CAROL are liquidatable themselves — their verdicts are
/// `i128`, D5-c, where ALICE used to be unvaluable and CAROL's funding unjudgeable — and the sweep
/// would liquidate them first.)
fn an_adl_past_u64(m: AtTheBound, fund_if: u64) {
    let what = format!("{m:?} fund {fund_if}");
    let mut h = InMemoryHost::new(T0);
    m.list(&mut h, m.max_price);
    let cost = value_at(&m, m.max_price, m.a_max);
    fund(&mut h, ALICE, (cost / 3 + 1) as u64);
    fund(&mut h, BOB, 5_000_000_000_000_000_000);
    for u in [CAROL, EVE] {
        fund(&mut h, u, 1_000_000_000_000_000_000);
    }
    for u in [ALICE, BOB, CAROL, EVE] {
        leverage_3(&mut h, u);
    }
    let isolated = setMarginTypeCall { marketId: PROBE, marginType: 1 }.abi_encode();
    for u in [ALICE, BOB, CAROL, EVE] {
        ok_call(&mut h, u, isolated.clone(), "isolated");
    }
    limit(&mut h, BOB, 1, m.max_price, m.a_max, "BOB rests the short");
    limit(&mut h, ALICE, 0, m.max_price, m.a_max, "ALICE takes the long");
    let m0 = storage::load_position(&mut h, ALICE, PROBE).unwrap().margin as i128;
    let low = m.max_price / 1_000;
    storage::save_mark_price(&mut h, PROBE, low).unwrap();
    limit(&mut h, CAROL, 0, low, m.a_max, "CAROL bids");
    let sell = placeOrderCall {
        marketId: PROBE,
        side: 1,
        price: low,
        quantity: m.a_max as u64,
        orderType: 0,
        tif: 1,
        clientOrderId: Default::default(),
        flags: 0,
    };
    ok_call(&mut h, EVE, sell.abi_encode(), "EVE sells to CAROL");

    let (a, scale) = (m.a_max as i128, 10i128.pow(m.bd + m.pd));
    let delta = ((m0 + cost / 100) * scale + a - 1) / a;
    let state = FundingState {
        last_funding_rate: 100,
        next_funding_ts: 0,
        cumulative_funding_index: delta,
    };
    storage::save_funding_state(&mut h, PROBE, &state).unwrap();
    let mut eve = storage::load_position(&mut h, EVE, PROBE).unwrap();
    assert_eq!(eve.amount, -m.a_max, "{what}");
    let owes = i64::MAX as i128 - eve.margin as i128 + 10;
    eve.last_funding_index = delta + (owes * scale + a - 1) / a;
    storage::save_position(&mut h, EVE, PROBE, &eve, AccountUpdateReason::Adjustment).unwrap();
    let mut carol = storage::load_position(&mut h, CAROL, PROBE).unwrap();
    let past = i64::MAX as i128 + carol.margin as i128 + 10;
    carol.last_funding_index = delta - (past * scale + a - 1) / a;
    storage::save_position(&mut h, CAROL, PROBE, &carol, AccountUpdateReason::Adjustment).unwrap();
    storage::save_insurance_fund(&mut h, i128::from(fund_if)).unwrap();
    let users = [ALICE, BOB, CAROL, EVE, ADMIN];
    let sum = |h: &mut InMemoryHost| -> i128 {
        let mut s = storage::load_insurance_fund(h).unwrap();
        for u in users {
            let a = storage::load_account(h, u).unwrap();
            let p = storage::load_position(h, u, PROBE).unwrap();
            s += a.perp_wallet_balance as i128 + p.margin as i128 + p.v_quote_balance as i128;
        }
        s
    };
    let before = sum(&mut h);

    let liquidate = liquidateCall { user: EVE, marketId: PROBE }.abi_encode();
    let logs = ok_call(&mut h, BOB, liquidate, "a keeper's liquidate(EVE)");
    let liq: Vec<_> = decode_events::<Liquidation>(&logs).iter().map(|l| l.user).collect();
    assert_eq!(liq, vec![EVE], "{what}");
    let adls: Vec<_> = decode_events::<Adl>(&logs)
        .iter()
        .map(|a| (a.liquidatedUser, a.adlUser, a.qty, a.price))
        .collect();
    assert_eq!(adls, vec![(EVE, ALICE, m.a_max as u64, 1)], "{what}");
    let paid = |u: Address| -> Vec<i128> {
        let settled = decode_events::<FundingSettled>(&logs);
        settled.iter().filter(|e| e.user == u).map(|e| e.amount).collect()
    };
    let (pay_a, pay_e) = (paid(ALICE), paid(EVE));
    assert_eq!(paid(CAROL), vec![], "{what}: CAROL is passed over");
    assert_eq!(storage::load_position(&mut h, CAROL, PROBE).unwrap(), carol, "{what}");
    assert_eq!((pay_a.len(), pay_e.len()), (1, 1), "{what}");
    assert!(pay_e[0] <= -owes, "{what}");
    for u in [ALICE, EVE] {
        assert_eq!(storage::load_position(&mut h, u, PROBE).unwrap().amount, 0, "{what}: {u}");
    }
    // Both legs close at one price unit: each one's credit there, negated, is its shortfall.
    let one = value_at(&m, 1, m.a_max);
    let alice_short = -(m0 + pay_a[0] - cost + one);
    let eve_short = -(eve.margin as i128 + pay_e[0] + eve.v_quote_balance as i128 - one);
    assert!(alice_short > i64::MAX as i128 && eve_short > 0, "{what}");
    let total = alice_short + eve_short;
    assert!(total > u64::MAX as i128, "{what}: past u64 ({total})");
    // `u64::MAX` first, against the fund; the rest against what is left of it — below zero now
    // (O15), so all of the rest is `InsuranceFundDepleted` too.
    let (mut changed, mut depleted) = absorbed_rows(fund_if as i128, u64::MAX as i128);
    let left = fund_if as i128 - u64::MAX as i128;
    let (more_changed, more_depleted) = absorbed_rows(left, total - u64::MAX as i128);
    assert!(!more_changed.is_empty(), "{what}");
    changed.extend(more_changed);
    depleted.extend(more_depleted);
    assert_eq!(fund_rows(&logs), (changed, depleted), "{what}");
    assert_eq!(storage::load_insurance_fund(&mut h).unwrap(), fund_if as i128 - total, "{what}");
    // The fund carries every debt in full (O15): only the funding moves the custody sum.
    let moved = pay_a[0] + pay_e[0];
    assert_eq!(sum(&mut h), before + moved, "{what}: only the funding moves it");
}

/// **The sum is `u128`, absorbed in `u64` pieces**: on every market, against an empty fund (two
/// `InsuranceFundDepleted` — `u64::MAX` and the rest), one of `2^63` and $1 and one of `u64::MAX`.
/// On 23f200d6 the empty fund's run published `u64::MAX` alone and the custody sum moved 76.86e15
/// µUSDC more than the funding and the bad debt on (6, 0).
#[test]
fn an_adl_whose_shortfalls_pass_u64_absorbs_them_in_pieces() {
    for m in CREDIT_PAST_I64 {
        for fund_if in [0, (1 << 63) + 1_000_000, u64::MAX] {
            an_adl_past_u64(m, fund_if);
        }
    }
}

// ── Review 2026-11-21, round 3: an ADL winner whose account header would pass `i64` ──────────────
//
// Not about funding or the credit past `i64`, and older than both: the ADL fill loop publishes the
// winner's `AccountBalanceChanged` after its writes, and `cw + Σ pos.margin` past `i64` refused
// there ("AccountBalanceChanged: total wallet balance exceeds i64") — the sweep's `panic!`, a
// `liquidate()` write-then-revert. `adl_fill` then held both headers on its trial, like the maker
// fill's, and such a winner was passed over. Since the T1 widening the wallet and `Σ pos.margin`
// are `i128` and the header `int128` — TOTAL — so the winner is FILLED and the header published
// past `i64`, exactly.

/// BOB (ISOLATED 3x) shorts `a_max` at `maxPrice` with `4.7·10^18` in his wallet beside the silo;
/// ALICE (ISOLATED 3x) and CAROL (CROSSED 3x) buy half each. At 60% of `maxPrice` ALICE is
/// insolvent with an empty book, and BOB — the only short — would take back his silo for her
/// half plus her loss as profit: his wallet stays inside `i64`, but beside the silo he still holds
/// for CAROL's half the header does not. Through the oracle's sweep or a keeper's `liquidate()`.
fn adl_winner_header_past_i64(m: AtTheBound, sweep: bool) {
    let what = format!("{m:?} sweep {sweep}");
    let mut h = InMemoryHost::new(T0);
    m.list(&mut h, m.max_price);
    let cost = value_at(&m, m.max_price, m.a_max);
    fund(&mut h, ALICE, (cost / 3 + 1) as u64);
    fund(&mut h, CAROL, (cost / 3 + 1) as u64);
    fund(&mut h, BOB, (cost / 3 + 1) as u64 + 4_700_000_000_000_000_000);
    for u in [ALICE, BOB, CAROL] {
        leverage_3(&mut h, u);
    }
    let isolated = setMarginTypeCall { marketId: PROBE, marginType: 1 }.abi_encode();
    for u in [ALICE, BOB] {
        ok_call(&mut h, u, isolated.clone(), "isolated");
    }
    limit(&mut h, BOB, 1, m.max_price, m.a_max, "BOB rests the short");
    let half = m.a_max / 2;
    limit(&mut h, ALICE, 0, m.max_price, half, "ALICE buys half");
    limit(&mut h, CAROL, 0, m.max_price, m.a_max - half, "CAROL buys the rest");
    // Each one's position and balances (her liquidation's internal close order takes ALICE's
    // order nonce, whatever it fills).
    let held = |h: &mut InMemoryHost| {
        [ALICE, BOB, CAROL].map(|u| {
            let a = storage::load_account(h, u).unwrap();
            let balances = (a.perp_wallet_balance, a.total_position_margin);
            (storage::load_position(h, u, PROBE).unwrap(), balances)
        })
    };
    let before = held(&mut h);
    let (bob, (bob_wallet, _)) = &before[1];
    let bob_wallet = *bob_wallet as i128;
    assert!(bob_wallet + bob.margin as i128 <= i64::MAX as i128, "{what}: BOB's header fits");

    let mark = m.max_price / 10 * 6;
    let logs = if sweep {
        h.now = T0 + 30;
        let tick = updateIndexPriceCall { marketId: PROBE, indexPrice: mark, timestamp: T0 + 30 };
        ok_call(&mut h, ADMIN, tick.abi_encode(), "the oracle's sweep")
    } else {
        storage::save_mark_price(&mut h, PROBE, mark).unwrap();
        let liquidate = liquidateCall { user: ALICE, marketId: PROBE }.abi_encode();
        ok_call(&mut h, DAVE, liquidate, "a keeper's liquidate()")
    };
    let liq: Vec<_> =
        decode_events::<Liquidation>(&logs).iter().map(|l| (l.user, l.amount)).collect();
    assert_eq!(liq, vec![(ALICE, half)], "{what}: hers, of her whole position");
    // BOB, the only short, takes her whole half at her bankruptcy price — no header trial any more.
    let adls: Vec<(Address, u64)> =
        decode_events::<Adl>(&logs).iter().map(|a| (a.adlUser, a.qty)).collect();
    assert_eq!(adls, vec![(BOB, half.unsigned_abs())], "{what}: BOB is filled");
    assert!(decode_events::<Trade>(&logs).is_empty(), "{what}: an empty book");
    assert_eq!(storage::load_position(&mut h, ALICE, PROBE).unwrap().amount, 0, "{what}");
    // The header the fill published: his wallet plus her half's credit, beside the silo he still
    // holds for CAROL's half — past `i64`, though the wallet alone is not, and exactly the settled
    // `cw + Σ pos.margin` (the stored aggregates, `i128`).
    let after = storage::load_account(&mut h, BOB).unwrap();
    let header = after.perp_wallet_balance + after.total_position_margin;
    assert!(after.perp_wallet_balance <= i128::from(i64::MAX), "{what}: {after:?}");
    assert!(header > i128::from(i64::MAX), "{what}: header {header}");
    assert!(after.perp_wallet_balance > bob_wallet, "{what}: the close credit landed");
    let rows: Vec<(i128, i128)> = decode_events::<crate::interface::IPerpDex::AccountBalanceChanged>(&logs)
        .iter()
        .filter(|e| e.user == BOB)
        .map(|e| (e.totalWalletBalance, e.totalCrossWalletBalance))
        .collect();
    assert_eq!(
        rows.last(),
        Some(&(header, after.perp_wallet_balance)),
        "{what}: published unclamped, as stored: {rows:?}"
    );
}

/// **The sweep** `panic!`ked ("an isolated liquidation failed … AccountBalanceChanged: total wallet
/// balance exceeds i64") and **`liquidate()`** reverted after its writes; then BOB was passed over
/// (the `i64` header trial) and ALICE's position stayed open. Now the header is total: BOB is
/// filled and ALICE closed. Every market of the family.
#[test]
fn an_adl_winner_whose_account_header_passes_i64_is_filled() {
    for m in CREDIT_PAST_I64 {
        for sweep in [true, false] {
            adl_winner_header_past_i64(m, sweep);
        }
    }
}
