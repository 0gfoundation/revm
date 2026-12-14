//! (l) **v45 scene** — the isolated-flip fee split (`docs/perpdex-v45-flip-fee.md`), a
//! deterministic fixture of its own for perpdex-perf's replay harness:
//!
//! * `flip_fee` — the devnet's market-8 case on two markets of its shape (ids 80 / 81, 0 / 4
//!   decimals, mark $0.0803, 500 ppm maker and taker, 2x). On M80, ISOLATED: A long 3_722 and B
//!   short 3_722 (pure opens), then B rests a BID of 3_726 and A sells 3_726 IOC into it — ONE
//!   fill that flips both, each closing 3_722 and opening 4. The fee is 149_598 on the full
//!   299_197_800 for each side; the new 4-unit leg's margin (160_600) pays only its pro-rata
//!   `⌊149_598 × 321_200 / 299_197_800⌋ = 160` and the wallet the other 149_438 — before v45 the
//!   margin paid all 149_598, the leg fell under maintenance and A's order was refused (B's
//!   cancelled `MakerInsolvent`). On M81, CROSSED, the same trades for contrast: no silo, the
//!   whole fee from the wallet, as before v45.
//!
//!   On M82 (ISOLATED, the widest band), the MAKER headroom cap (`split_fee`, v45 review):
//!   E and F each open long 3_722 at 2x (silo 149_288_862 after the opening fee) and rest a flip
//!   SELL of 7_444 @ 0.0803. The mark is pushed to ~0.09, where the flip asks need no lien, and E
//!   moves its whole wallet out (`transferFromPerp`) while F keeps 200_000; the mark comes back to
//!   0.0803, leaving both liens under-covered. A taker fills each flip (fee 298_876, closing share
//!   149_438): E has ZERO headroom (cash at hand 149_288_862 < the 149_438_300 requirement, so the
//!   silo is M1-capped at it), so the wallet pays nothing and the silo the whole fee — wallet 0,
//!   silo 148_989_986; F has PARTIAL headroom (50_562), which the wallet pays, and the silo pays
//!   the other 248_314 — wallet 0, silo 149_189_986. Without the cap both wallets would have gone
//!   negative (−149_438 and −98_876).
//!
//!   Then the same cap on the TAKER path (one rule, `split_fee`): H and K, also long 3_722 on M82,
//!   keep 149_438 and 199_438 in their wallets and sell 7_444 IOC into G's bid. H has ZERO
//!   headroom (the close proceeds bring the wallet to exactly the 149_438_300 silo): the silo pays
//!   the whole fee — wallet 0, silo 149_139_424, v44's result. K has PARTIAL headroom (50_000):
//!   the wallet pays it, the silo the other 248_876 — wallet 0, silo 149_189_424. The uncapped
//!   split refused both (the closing share did not fit their available balance).
//!
//!   The account bound (third review: `min(W − R, A, E − Σ_C MM, i64::MAX)` on both paths, `R` the
//!   reserve of every resting order): T, a maker whose flip on M82 is bounded by a resting SELL of
//!   1 on ANOTHER market (M83) — the wallet keeps that order's lien (40_250) and pays the other
//!   109_188 of the closing share, and the SELL's later fill is funded in full (wallet 100, never
//!   −40); Q, a maker whose account holds a CROSSED long on M81, and R, a maker with a second order
//!   in the market (both of R's orders fill in one walk), whose ample wallets leave the bound slack
//!   (the pro-rata split); U, the original m8 flip by a market maker with a far second bid, which
//!   FILLS with the 160_440 silo. P, a taker whose crossing GTC SELL of 7_445 leaves one unit to
//!   rest, takes zero headroom (the rest needs its own lien): the silo pays the whole fee.
use super::*;

const CHAIN_ID: u64 = 1;
const ADMIN: Address = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
const ORACLE: Address = address!("0000000000000000000000000000000000000c1e");
const USD: u64 = 1_000_000;
const BUY: u8 = 0;
const SELL: u8 = 1;
const GTC: u8 = 0;
const IOC: u8 = 1;
const ISOLATED: u8 = 1;
const T0: u64 = 3_600;

pub(in crate::tests) mod flip_fee {
    use super::*;

    /// ISOLATED on M80: long 3_722, then the TAKER of the flip.
    const A: Address = address!("8a00000000000000000000000000000000000001");
    /// ISOLATED on M80: short 3_722, then the MAKER of the flip.
    const B: Address = address!("8b00000000000000000000000000000000000002");
    /// CROSSED on M81: A's twin.
    const C: Address = address!("8c00000000000000000000000000000000000003");
    /// CROSSED on M81: B's twin.
    const D: Address = address!("8d00000000000000000000000000000000000004");
    /// ISOLATED on M82: long 3_722, then a MAKER flip with ZERO wallet headroom.
    const E: Address = address!("8e00000000000000000000000000000000000005");
    /// ISOLATED on M82: long 3_722, then a MAKER flip with PARTIAL wallet headroom.
    const F: Address = address!("8f00000000000000000000000000000000000006");
    /// CROSSED on M82: E's and F's counterparty, the opening seller and the flips' taker.
    const G: Address = address!("8f10000000000000000000000000000000000007");
    /// ISOLATED on M82: long 3_722, then a TAKER flip with ZERO wallet headroom.
    const H: Address = address!("8f20000000000000000000000000000000000008");
    /// ISOLATED on M82: long 3_722, then a TAKER flip with PARTIAL wallet headroom.
    const K: Address = address!("8f30000000000000000000000000000000000009");
    /// ISOLATED on M82: long 3_722, then a crossing GTC flip whose remainder RESTS (taker
    /// fallback: zero headroom).
    const P: Address = address!("8f4000000000000000000000000000000000000a");
    /// ISOLATED on M82 and CROSSED long 200 on M81: a maker flip on an account with a cross
    /// position (maker fallback: zero headroom).
    const Q: Address = address!("8f5000000000000000000000000000000000000b");
    /// ISOLATED on M82: a maker flip with another order in the market (maker fallback: zero
    /// headroom), both filled in one walk.
    const R: Address = address!("8f6000000000000000000000000000000000000c");
    /// CROSSED on M82 (10_000 USD): the opening seller and the taker of Q's and R's flips.
    const S: Address = address!("8f7000000000000000000000000000000000000d");
    /// ISOLATED on M82 and M83: a maker flip on M82 whose headroom is bounded by a resting order on
    /// ANOTHER market (M83), whose later fill is then funded in full.
    const T: Address = address!("8f8000000000000000000000000000000000000e");
    /// ISOLATED on M83: the original m8 flip as a MARKET MAKER with a second (far) order.
    const U: Address = address!("8f9000000000000000000000000000000000000f");
    const M80: u64 = 80;
    const M81: u64 = 81;
    const M82: u64 = 82;
    /// Like M82 (the widest band), with no minimum notional: T's and U's 1-unit orders.
    const M83: u64 = 83;
    /// F's wallet after its transfer out: 200_000 (0.2 USDC) — the cash at hand beyond the new silo
    /// is then 200_000 + 149_288_862 − 149_438_300 = 50_562, under the 149_438 closing share.
    const F_KEEPS: i128 = 200_000;
    /// H's wallet before its flip: the opening fee its silo lost (149_438), so the close proceeds
    /// bring it to exactly the new silo's 149_438_300 — zero headroom. K's: 50_000 more.
    const H_KEEPS: i128 = 149_438;
    const K_KEEPS: i128 = 199_438;
    /// P's wallet before its GTC flip: 100_000 beyond the silo after the close proceeds — the
    /// headroom it would have spent without the fallback, and what its rested remainder needs.
    const P_KEEPS: i128 = 249_438;
    /// T's wallet before its flip: the opening fee its silo lost (149_438) plus 149_438, so the
    /// close proceeds leave `W − opening_margin = 149_438`, of which its M83 lien (40_250) is kept.
    const T_KEEPS: i128 = 298_876;
    /// $0.0803 at price decimals 4: the mark and every fill's price.
    const PX: u64 = 803;
    const CLOSE: u64 = 3_722;
    const FLIP: u64 = 3_726;
    const OPEN: u64 = FLIP - CLOSE;
    const RATE: u64 = 500;
    const LEVERAGE: u64 = 2;
    /// `calc_value` on these markets: `price × qty × 10^6 / 10^4`.
    const fn value(qty: u64) -> u64 {
        PX * qty * 100
    }
    /// 149_598: the flip's fee, on the FULL notional, for each side.
    const FEE: u64 = (value(CLOSE) + value(OPEN)) * RATE / 1_000_000;
    /// 160_600: the new leg's margin at 2x.
    const OPENING_MARGIN: u64 = value(OPEN) / LEVERAGE;
    /// 160: the opening leg's pro-rata share of the fee, floored.
    const SHARE: u64 = FEE * value(OPEN) / (value(CLOSE) + value(OPEN));
    /// The m8 flip's fee and the new leg's margin, for U (the same as `FEE` / `OPENING_MARGIN`).
    const M8_FEE: u64 = FEE;
    const M8_OPENING_MARGIN: u64 = OPENING_MARGIN;
    /// KEY calls ([`key_call`]): the two flips on M80 / M81; on M82 the two capped maker flips, the
    /// two capped taker flips, Q's and R's maker flips and P's GTC flip; T's flip and its M83 fill;
    /// U's flip on M83.
    pub(in crate::tests) const KEY_CALLS: u64 = 12;

    /// Marks the next call a KEY call: a fault sweep sweeps it whatever its stride (amendment T3).
    fn key_call(marked: &mut u64) {
        *marked += 1;
        #[cfg(feature = "fault-inject")]
        crate::tests::fault_sweep::sweep_next_call();
    }

    fn order(m: u64, side: u8, qty: u64, tif: u8) -> Vec<u8> {
        placeOrderCall {
            marketId: m,
            side,
            price: PX,
            quantity: qty,
            orderType: 0,
            tif,
            clientOrderId: FixedBytes::default(),
            flags: 0,
        }
        .abi_encode()
    }

    fn trades(logs: &[Log]) -> Vec<I::Trade> {
        logs.iter()
            .filter(|l| l.data.topics()[0] == I::Trade::SIGNATURE_HASH)
            .map(|l| I::Trade::decode_raw_log(l.data.topics(), &l.data.data).unwrap())
            .collect()
    }

    /// `(amount, vQuoteBalance, margin)`.
    fn position(r: &mut Recorder, u: Address, m: u64) -> (i64, i64, i64) {
        let p = r.view(&getPositionCall { user: u, marketId: m });
        (p.amount, p.vQuoteBalance, p.margin)
    }

    /// The STORED wallet (`getAccountMargin` over no market).
    fn wallet(r: &mut Recorder, u: Address) -> i128 {
        r.view(&getAccountMarginCall { user: u, marketIds: Vec::new() }).totalCrossWalletBalance
    }

    /// `u`'s open-order lien (`Σ ooIM`) on M82.
    fn lien(r: &mut Recorder, u: Address) -> u64 {
        r.view(&getAccountMarginCall { user: u, marketIds: vec![M82] }).totalOpenOrderInitialMargin
    }

    /// `maker` rests `qty` on `1 − side`, `taker` takes all of it IOC: exactly one fill. Returns
    /// the taker call's logs.
    fn trade(
        r: &mut Recorder,
        m: u64,
        taker: Address,
        maker: Address,
        side: u8,
        qty: u64,
    ) -> Vec<Log> {
        let rested = r.ok(maker, &order(m, 1 - side, qty, GTC));
        assert!(trades(&rested).is_empty(), "the rest crossed");
        let logs = r.ok(taker, &order(m, side, qty, IOC));
        let t = trades(&logs);
        assert_eq!(t.len(), 1, "m{m}: one fill");
        assert_eq!((t[0].taker, t[0].maker, t[0].quantity, t[0].price), (taker, maker, qty, PX));
        logs
    }

    pub(in crate::tests) fn scenario() -> Recorder {
        assert_eq!((FEE, OPENING_MARGIN, SHARE), (149_598, 160_600, 160), "the m8 numbers");
        let mut rec = Recorder::new(T0, CHAIN_ID);
        let r = &mut rec;
        for (u, label) in [
            (ADMIN, "admin"),
            (ORACLE, "oracle"),
            (A, "a_isolated_taker_flip"),
            (B, "b_isolated_maker_flip"),
            (C, "c_crossed_taker_flip"),
            (D, "d_crossed_maker_flip"),
            (E, "e_isolated_maker_flip_zero_headroom"),
            (F, "f_isolated_maker_flip_partial_headroom"),
            (G, "g_crossed_counterparty"),
            (H, "h_isolated_taker_flip_zero_headroom"),
            (K, "k_isolated_taker_flip_partial_headroom"),
            (P, "p_isolated_gtc_flip_remainder_rests"),
            (Q, "q_isolated_maker_flip_with_a_cross_position"),
            (R, "r_isolated_maker_flip_with_another_order"),
            (S, "s_crossed_counterparty"),
            (T, "t_isolated_maker_flip_with_an_order_on_another_market"),
            (U, "u_market_maker_m8_flip_with_a_far_bid"),
        ] {
            r.actor(u, label);
        }
        r.markets = vec![M80, M81, M82, M83];
        for u in [A, B, C, D, E, F, G, H, K, P, Q, R, T, U] {
            r.mint(u, 1_000 * USD);
        }
        r.mint(S, 10_000 * USD);
        let mut keyed = 0;

        // ── Block 1: roles, two market-8-shaped markets at 500 / 500 ppm, money in, 2x ──
        r.ok(ADMIN, &initAdminCall { admin: ADMIN }.abi_encode());
        r.init_vault(ADMIN);
        r.ok(ADMIN, &setOracleAddressCall { oracle: ORACLE }.abi_encode());
        for m in [M80, M81, M82, M83] {
            let add = addMarketCall {
                marketId: m,
                baseDecimals: 0,
                priceDecimals: 4,
                tickSize: 1,
                stepSize: 1,
                minQuantity: 1,
                maxQuantity: 1_000_000,
                maxPrice: 100_000_000,
                priceUpdateInterval: 15,
                fundingInterval: 0,
                interestRate: 0,
                liquidationFeeRateBps: 0,
                initialMarkPrice: PX,
                // M82's mark is pushed ~12% away from the resting flip asks and back: the widest
                // band keeps them in it.
                priceBandBps: if m >= M82 { crate::math::MAX_PRICE_BAND_BPS } else { 0 },
            };
            r.ok(ADMIN, &add.abi_encode());
            let rates = setMarketFeeRatesCall { marketId: m, makerFeePpm: RATE, takerFeePpm: RATE };
            r.ok(ADMIN, &rates.abi_encode());
        }
        r.ok(ADMIN, &setMarketMinNotionalCall { marketId: M83, minNotional: 0 }.abi_encode());
        for u in [A, B, C, D, E, F, G, H, K, P, Q, R, T, U] {
            r.deposit(u, 1_000 * USD);
            r.ok(u, &transferToPerpCall { amount: 1_000 * USD }.abi_encode());
        }
        r.deposit(S, 10_000 * USD);
        r.ok(S, &transferToPerpCall { amount: 10_000 * USD }.abi_encode());
        let accounts = [
            (A, M80),
            (B, M80),
            (C, M81),
            (D, M81),
            (E, M82),
            (F, M82),
            (G, M82),
            (H, M82),
            (K, M82),
            (P, M82),
            (Q, M82),
            (R, M82),
            (S, M82),
            (T, M82),
            (T, M83),
            (U, M83),
        ];
        for (u, m) in accounts {
            if m == M80 || (m >= M82 && u != G && u != S) {
                r.ok(u, &setMarginTypeCall { marketId: m, marginType: ISOLATED }.abi_encode());
            }
            r.ok(u, &setLeverageCall { marketId: m, leverage: LEVERAGE }.abi_encode());
        }
        for m in [M80, M81, M82, M83] {
            let u = updateIndexPriceCall { marketId: m, indexPrice: PX, timestamp: T0 };
            r.ok(ORACLE, &u.abi_encode());
        }
        r.checkpoint(
            "setup: M80 (ISOLATED), M81 (CROSSED) and M82 (ISOLATED makers) at $0.0803, 500 / 500 \
             ppm, 2x",
        );

        // ── Block 2: the pure opens — A long 3_722 from B (M80), C long 3_722 from D (M81) ──
        r.next_block(T0 + 3);
        trade(r, M80, A, B, BUY, CLOSE);
        trade(r, M81, C, D, BUY, CLOSE);
        r.checkpoint("the pure opens: A / C long 3_722, B / D short 3_722");

        // ── Block 3: the ISOLATED two-sided flip on M80 ──
        r.next_block(T0 + 6);
        let before: Vec<(i128, i64)> =
            [A, B].into_iter().map(|u| (wallet(r, u), position(r, u, M80).2)).collect();
        assert!(trades(&r.ok(B, &order(M80, BUY, FLIP, GTC))).is_empty());
        key_call(&mut keyed);
        let logs = r.ok(A, &order(M80, SELL, FLIP, IOC));
        let t = trades(&logs);
        assert_eq!(t.len(), 1, "one fill flips both");
        assert_eq!((t[0].takerFee, t[0].makerFee), (FEE, FEE as i64), "each on the full notional");
        let cancelled = |l: &&Log| l.data.topics()[0] == I::OrderCancelled::SIGNATURE_HASH;
        assert_eq!(logs.iter().filter(cancelled).count(), 0, "no maker cancelled insolvent");
        for ((u, amount, vq), (w0, m0)) in
            [(A, -(OPEN as i64), value(OPEN) as i64), (B, OPEN as i64, -(value(OPEN) as i64))]
                .into_iter()
                .zip(before)
        {
            assert_eq!(position(r, u, M80), (amount, vq, (OPENING_MARGIN - SHARE) as i64), "{u}");
            assert_eq!(
                wallet(r, u),
                w0 + i128::from(m0) - i128::from(OPENING_MARGIN) - i128::from(FEE - SHARE),
                "{u}: the wallet funds the new leg and the closing leg's share of the fee"
            );
        }
        r.checkpoint("the isolated flips: A and B each pay 160 of the fee from the new margin");

        // ── Block 4: the CROSSED two-sided flip on M81, for contrast ──
        r.next_block(T0 + 9);
        let before: Vec<i128> = [C, D].into_iter().map(|u| wallet(r, u)).collect();
        assert!(trades(&r.ok(D, &order(M81, BUY, FLIP, GTC))).is_empty());
        key_call(&mut keyed);
        let logs = r.ok(C, &order(M81, SELL, FLIP, IOC));
        let t = trades(&logs);
        assert_eq!(t.len(), 1, "one fill flips both");
        assert_eq!((t[0].takerFee, t[0].makerFee), (FEE, FEE as i64));
        for ((u, amount, vq), w0) in
            [(C, -(OPEN as i64), value(OPEN) as i64), (D, OPEN as i64, -(value(OPEN) as i64))]
                .into_iter()
                .zip(before)
        {
            assert_eq!(position(r, u, M81), (amount, vq, 0), "{u}: no silo");
            assert_eq!(wallet(r, u), w0 - i128::from(FEE), "{u}: the whole fee from the wallet");
        }

        // ── Block 5: a tick on each market at the same price: nothing to liquidate ──
        r.next_block(T0 + 15);
        for m in [M80, M81] {
            let u = updateIndexPriceCall { marketId: m, indexPrice: PX, timestamp: T0 + 15 };
            let logs = r.ok(ORACLE, &u.abi_encode());
            let liq = logs.iter().filter(|l| l.data.topics()[0] == I::Liquidation::SIGNATURE_HASH);
            assert_eq!(liq.count(), 0, "m{m}: the flipped legs are healthy");
        }
        r.checkpoint("the tick after the flips");

        // ── Block 6: M82 — E and F open long 3_722 from G, then rest a flip SELL of 7_444 ──
        r.next_block(T0 + 18);
        for u in [E, F, H, K, T] {
            trade(r, M82, u, G, BUY, CLOSE);
        }
        // T's ISOLATED short of 1_000 on M83 and its resting SELL of 1 there (lien 40_250).
        trade(r, M83, T, S, SELL, 1_000);
        assert!(trades(&r.ok(T, &order(M83, SELL, 1, GTC))).is_empty());
        for u in [E, F, T] {
            assert!(trades(&r.ok(u, &order(M82, SELL, 2 * CLOSE, GTC))).is_empty());
            assert_eq!(lien(r, u), 744_400, "{u}: the flip ask's lien at the 0.0803 mark");
        }
        r.checkpoint(
            "M82: E, F, H, K and T long 3_722; E, F and T each resting a flip SELL of 7_444; T \
             short 1_000 on M83 with a SELL of 1 resting",
        );

        // ── Block 7: the mark at ~0.09, the asks need no lien; E's wallet to 0, F's to 0.2 ──
        r.next_block(T0 + 30);
        let up = updateIndexPriceCall { marketId: M82, indexPrice: 900, timestamp: T0 + 30 };
        r.ok(ORACLE, &up.abi_encode());
        for u in [E, F, T] {
            assert_eq!(lien(r, u), 0, "{u}: at the higher mark the flip ask covers itself");
        }
        for (u, keep) in [(E, 0), (F, F_KEEPS), (T, T_KEEPS)] {
            let out = u64::try_from(wallet(r, u) - keep).unwrap();
            r.ok(u, &transferFromPerpCall { amount: out }.abi_encode());
            assert_eq!(wallet(r, u), keep, "{u}");
        }
        r.checkpoint("M82 at ~0.09: E's wallet 0, F's 200_000, T's 298_876");

        // ── Block 8: the mark back at 0.0803 (liens under-covered); the capped maker flips ──
        r.next_block(T0 + 45);
        let down = updateIndexPriceCall { marketId: M82, indexPrice: PX, timestamp: T0 + 45 };
        r.ok(ORACLE, &down.abi_encode());
        assert_eq!(r.view(&getMarkPriceCall { marketId: M82 }), PX);
        // (wallet, silo after the fill, headroom) per maker, derived from the state before it.
        for (u, wallet_after, silo_after, headroom_want) in
            [(E, 0, 148_989_986, 0), (F, 0, 149_189_986, 50_562)]
        {
            assert!(lien(r, u) > 0 && wallet(r, u) < i128::from(lien(r, u)), "{u}: under-covered");
            let (w0, (amount, vq, silo)) = (wallet(r, u), position(r, u, M82));
            assert_eq!((amount, vq, silo), (CLOSE as i64, -(value(CLOSE) as i64), 149_288_862));
            // `cash_at_hand`: the wallet after the close leg (margin released + realized PnL, which
            // is 0 at the entry price), before the opening margin and the fee.
            let cash = w0 + i128::from(silo) + i128::from(vq) + i128::from(value(CLOSE));
            let requirement = i128::from(value(CLOSE) / LEVERAGE);
            let opening_margin = requirement.min(cash.max(0)); // M1
            let headroom = (cash - opening_margin).max(0);
            assert_eq!(headroom, headroom_want, "{u}");
            let fee = (2 * value(CLOSE)) * RATE / 1_000_000; // 298_876
            let share = fee / 2; // the equal legs: 149_438
            assert!(headroom < i128::from(fee - share), "{u}: short of the closing share");
            // `split_fee`: the wallet's part out of the headroom, the margin's the rest.
            let from_headroom = headroom.min(i128::from(fee - share));
            let from_margin = (i128::from(fee) - from_headroom).min(opening_margin);
            let from_wallet = i128::from(fee) - from_margin;
            assert_eq!(
                (cash - opening_margin - from_wallet, opening_margin - from_margin),
                (wallet_after, silo_after),
                "{u}: the formula"
            );

            key_call(&mut keyed);
            let logs = r.ok(G, &order(M82, BUY, 2 * CLOSE, IOC));
            let t = trades(&logs);
            assert_eq!(t.len(), 1);
            assert_eq!((t[0].maker, t[0].quantity, t[0].makerFee), (u, 2 * CLOSE, fee as i64));
            let flipped = (-(CLOSE as i64), value(CLOSE) as i64, silo_after as i64);
            assert_eq!(position(r, u, M82), flipped, "{u}");
            assert_eq!(wallet(r, u), wallet_after, "{u}: never below zero");
        }
        // T: the headroom is bounded by the resting SELL of 1 on ANOTHER market (M83): its lien
        // 40_250 (its reserve, 40_150 + 40 of fee, is smaller) is kept back, so the wallet pays
        // `149_438 − 40_250 = 109_188` of the closing share. Then that SELL fills: its 40_150 silo
        // is funded in full and its 40 fee comes out of it — the wallet ends at 100, not −40.
        let (w0, (_, _, silo)) = (wallet(r, T), position(r, T, M82));
        assert_eq!((w0, silo), (T_KEEPS, 149_288_862));
        key_call(&mut keyed);
        let t = trades(&r.ok(S, &order(M82, BUY, 2 * CLOSE, IOC)));
        assert_eq!((t.len(), t[0].maker), (1, T));
        let opening_margin = value(CLOSE) / LEVERAGE;
        let fee = (2 * value(CLOSE)) * RATE / 1_000_000;
        assert_eq!(position(r, T, M82).2, (opening_margin - (fee - 109_188)) as i64);
        assert_eq!(wallet(r, T), 40_250, "the other market's lien kept back");
        let silo83 = position(r, T, M83).2;
        key_call(&mut keyed);
        let t = trades(&r.ok(S, &order(M83, BUY, 1, IOC)));
        assert_eq!((t.len(), t[0].maker, t[0].makerFee), (1, T, 40));
        assert_eq!(position(r, T, M83), (-1_001, value(1_001) as i64, silo83 + 40_150 - 40));
        assert_eq!(wallet(r, T), 100, "funded as under v44, never below zero");
        r.checkpoint(
            "the capped maker flips: E (zero headroom), F (partial), T (bounded by its M83 order)",
        );

        // ── Block 9: the capped TAKER flips — H with zero headroom, K with partial ──
        //
        // The taker's `cash_at_hand` is its wallet after the close proceeds, bounded by what its
        // gates leave spendable (`taker_cash_at_hand`); H and K hold no order and no cross leg, so
        // the bound is the wallet itself. Both FILL (the uncapped v45 split refused them: the
        // closing share did not fit their available balance).
        r.next_block(T0 + 48);
        for (u, keep) in [(H, H_KEEPS), (K, K_KEEPS)] {
            let out = u64::try_from(wallet(r, u) - keep).unwrap();
            r.ok(u, &transferFromPerpCall { amount: out }.abi_encode());
        }
        for (u, wallet_after, silo_after, headroom_want) in
            [(H, 0, 149_139_424, 0), (K, 0, 149_189_424, 50_000)]
        {
            let (w0, (amount, vq, silo)) = (wallet(r, u), position(r, u, M82));
            assert_eq!((amount, vq, silo), (CLOSE as i64, -(value(CLOSE) as i64), 149_288_862));
            // `cash_at_hand` = the wallet after the close leg (silo released, 0 realized PnL).
            let cash = w0 + i128::from(silo) + i128::from(vq) + i128::from(value(CLOSE));
            let opening_margin = i128::from(value(CLOSE) / LEVERAGE); // the taker's: in full
            let headroom = (cash - opening_margin).max(0);
            assert_eq!(headroom, headroom_want, "{u}");
            let fee = (2 * value(CLOSE)) * RATE / 1_000_000; // 298_876
            let share = fee / 2;
            let from_headroom = headroom.min(i128::from(fee - share));
            let from_margin = (i128::from(fee) - from_headroom).min(opening_margin);
            let from_wallet = i128::from(fee) - from_margin;
            assert_eq!(
                (cash - opening_margin - from_wallet, opening_margin - from_margin),
                (wallet_after, silo_after),
                "{u}: the formula"
            );

            assert!(trades(&r.ok(G, &order(M82, BUY, 2 * CLOSE, GTC))).is_empty());
            key_call(&mut keyed);
            let logs = r.ok(u, &order(M82, SELL, 2 * CLOSE, IOC));
            let t = trades(&logs);
            assert_eq!(t.len(), 1);
            assert_eq!((t[0].taker, t[0].quantity, t[0].takerFee), (u, 2 * CLOSE, fee));
            let flipped = (-(CLOSE as i64), value(CLOSE) as i64, silo_after as i64);
            assert_eq!(position(r, u, M82), flipped, "{u}");
            assert_eq!(wallet(r, u), wallet_after, "{u}: never below zero");
        }
        r.checkpoint("the capped taker flips: H (zero headroom) and K (partial)");

        // ── Block 10: maker flips next to a cross position (Q) and another order (R) ──
        //
        // Q holds a CROSSED long on M81, R a second resting order on M82. Both have ample wallets,
        // so the bound (`W − reserve`, `A`, `E − Σ_C MM`) does not bind: each pays the whole
        // closing share from the wallet; R's second fill is then funded in full. S (CROSSED) sold
        // P, Q and R their longs.
        r.next_block(T0 + 51);
        for u in [P, Q, R] {
            trade(r, M82, u, S, BUY, CLOSE);
        }
        trade(r, M81, Q, D, BUY, 200); // Q's CROSSED position (over the 10 USDC minimum)
        // (maker, its orders on M82, the second order's quantity)
        for (u, second) in [(Q, 0), (R, 200)] {
            assert!(trades(&r.ok(u, &order(M82, SELL, 2 * CLOSE, GTC))).is_empty());
            if second > 0 {
                assert!(trades(&r.ok(u, &order(M82, SELL, second, GTC))).is_empty());
            }
            let (w0, (_, _, silo)) = (wallet(r, u), position(r, u, M82));
            assert_eq!(silo, 149_288_862, "{u}: after the opening fee");
            let opening_margin = value(CLOSE) / LEVERAGE;
            let fee = (2 * value(CLOSE)) * RATE / 1_000_000;
            // The pro-rata split (the share 149_438 from the silo, the rest from the wallet); then
            // R's second (pure-open) fill, funded in full.
            let share = fee / 2;
            let second_margin = value(second) / LEVERAGE;
            let second_fee = value(second) * RATE / 1_000_000;
            let silo_after = opening_margin - share + second_margin - second_fee;
            let wallet_after = w0 + i128::from(silo)
                - i128::from(opening_margin + (fee - share) + second_margin);

            key_call(&mut keyed);
            let logs = r.ok(S, &order(M82, BUY, 2 * CLOSE + second, IOC));
            let t = trades(&logs);
            assert_eq!(t.len(), 1 + usize::from(second > 0), "{u}");
            assert!(t.iter().all(|t| t.maker == u));
            assert_eq!(t[0].makerFee, fee as i64);
            let short = -(CLOSE as i64) - second as i64;
            assert_eq!(position(r, u, M82).0, short, "{u}");
            assert_eq!(position(r, u, M82).2, silo_after as i64, "{u}: the pro-rata split");
            assert_eq!(wallet(r, u), wallet_after, "{u}: the wallet paid the closing share");
        }
        r.checkpoint("maker flips next to a cross position (Q) and another order (R)");

        // ── Block 11: the TAKER fallback — a crossing GTC flip whose remainder rests ──
        //
        // P keeps 249_438: 100_000 of headroom at fill time. The order may rest its last unit, so
        // the split is v44's (the silo pays the whole fee) and the 100_000 is left for the rest's
        // own requirement (its lien is 40_250).
        r.next_block(T0 + 54);
        let out = u64::try_from(wallet(r, P) - P_KEEPS).unwrap();
        r.ok(P, &transferFromPerpCall { amount: out }.abi_encode());
        assert!(trades(&r.ok(G, &order(M82, BUY, 2 * CLOSE, GTC))).is_empty());
        key_call(&mut keyed);
        let logs = r.ok(P, &order(M82, SELL, 2 * CLOSE + 1, GTC));
        let t = trades(&logs);
        assert_eq!((t.len(), t[0].quantity), (1, 2 * CLOSE));
        let fee = (2 * value(CLOSE)) * RATE / 1_000_000;
        let opening_margin = value(CLOSE) / LEVERAGE;
        let flipped = (-(CLOSE as i64), value(CLOSE) as i64, (opening_margin - fee) as i64);
        assert_eq!(position(r, P, M82), flipped, "v44's split");
        assert_eq!(wallet(r, P), 100_000, "the headroom is left for the rest");
        let resting = r.view(&getOpenOrdersCall { user: P, marketId: M82 }).orderIds.len();
        assert_eq!(resting, 1, "the remainder rests");
        assert_eq!(lien(r, P), 40_250);
        r.checkpoint("the taker GTC flip whose remainder rests: v44's split");

        // ── Block 12: the m8 flip by a MARKET MAKER with a second (far) order, on M83 ──
        //
        // U, long 3_722 with a far BID of 1 at 0.0700 (reserve 35_035) and the m8 SELL of 3_726:
        // its ample wallet leaves the bound slack, so the flip takes the pro-rata split and FILLS —
        // the new 4-unit short's silo 160_440 (= 160_600 − 160).
        r.next_block(T0 + 57);
        trade(r, M83, U, S, BUY, CLOSE);
        assert!(trades(&r.ok(U, &placeOrderCall {
            marketId: M83,
            side: BUY,
            price: 700,
            quantity: 1,
            orderType: 0,
            tif: GTC,
            clientOrderId: FixedBytes::default(),
            flags: 0,
        }
        .abi_encode()))
        .is_empty());
        assert!(trades(&r.ok(U, &order(M83, SELL, FLIP, GTC))).is_empty());
        let (w0, silo) = (wallet(r, U), position(r, U, M83).2);
        key_call(&mut keyed);
        let logs = r.ok(S, &order(M83, BUY, FLIP, IOC));
        let t = trades(&logs);
        assert_eq!((t.len(), t[0].maker, t[0].makerFee), (1, U, M8_FEE as i64));
        let cancelled = |l: &&Log| l.data.topics()[0] == I::OrderCancelled::SIGNATURE_HASH;
        assert_eq!(logs.iter().filter(cancelled).count(), 0, "the flip is not cancelled");
        assert_eq!(position(r, U, M83), (-4, value(4) as i64, (M8_OPENING_MARGIN - 160) as i64));
        assert_eq!(
            wallet(r, U),
            w0 + i128::from(silo) - i128::from(M8_OPENING_MARGIN) - i128::from(M8_FEE - 160)
        );
        assert_eq!(keyed, KEY_CALLS, "the key calls the sweeps count on");
        r.checkpoint("end");
        rec
    }
}
