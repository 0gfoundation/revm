//! (l) **v45 scene** — the isolated-flip fee split (`docs/perpdex-v45-flip-fee.md`), a
//! deterministic fixture of its own for perpdex-perf's replay harness:
//!
//! * `flip_fee` — the devnet's market-8 case on markets of its shape (ids 80–83, 0 / 4 decimals,
//!   mark $0.0803, 500 ppm maker and taker, 2x). v45 (as narrowed after the fourth review) splits
//!   the fee of an ISOLATED-only TAKER's flip pro rata, the wallet paying the closing share out of
//!   its headroom `W − R − opening_margin`; every MAKER keeps v44's split exactly.
//!
//!   On M80, ISOLATED: A long 3_722 and B short 3_722 (pure opens). Then B rests a flip BID of
//!   3_726, S (CROSSED) a BID of 3_726 behind it, and A sells 3_726 IOC: B's maker fill would
//!   leave its new 4-unit long 11_002 of margin (v44's split), under maintenance, so it is
//!   cancelled `MakerInsolvent` (reason 2, the known maker limitation); A's taker flip fills
//!   against S, the new short's 160_600 margin paying only its pro-rata `⌊149_598 × 321_200 /
//!   299_197_800⌋ = 160` and the wallet the other 149_438 (before v45 the margin paid all 149_598
//!   and A was refused). On M81, CROSSED, a two-sided flip for contrast: no silo, the whole fee
//!   from the wallet, as before v45.
//!
//!   On M82 (ISOLATED, the widest band), MAKER flips at v44's split: E and F each open long 3_722
//!   at 2x (silo 149_288_862 after the opening fee) and rest a flip SELL of 7_444; the mark goes
//!   to ~0.09 and back so that E's wallet is 0 and F's 200_000 when a taker fills them (fee
//!   298_876): the silo pays the whole fee — E wallet 0, silo 148_989_986 (M1-capped); F wallet
//!   50_562, silo 149_139_424. T, with a resting SELL of 1 on M83, likewise (wallet 149_438), and
//!   its M83 fill is then funded (wallet 109_288); Q (a CROSSED long on M81) and R (a second
//!   order) likewise. U, the original m8 flip by a market maker with a far second bid on M83, is
//!   cancelled reason 2.
//!
//!   TAKER flips on M82: H and K, isolated-only with no order, keep 149_438 and 199_438 and sell
//!   7_444 IOC — H has ZERO headroom (silo 149_139_424, v44's result), K PARTIAL (50_000 from the
//!   wallet, silo 149_189_424); P's crossing GTC SELL of 7_445 leaves one unit to rest — zero
//!   headroom (v44's split); W, with a resting BID of 1 on M83 (reserve `40_150 + 8_030`), pays
//!   `149_438 − 48_180 = 101_258` of the closing share and keeps 48_180, from which its bid's
//!   later fill is funded (wallet 8_030); Q, with a CROSSED long on M81, flips back as a taker
//!   and takes v44's split; W, with a reduce-only stop armed on M83, flips back as a taker and
//!   takes v44's split too (fifth review).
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
    /// ISOLATED on M80: short 3_722, then a MAKER flip — cancelled `MakerInsolvent`, as in v44.
    const B: Address = address!("8b00000000000000000000000000000000000002");
    /// CROSSED on M81: A's twin.
    const C: Address = address!("8c00000000000000000000000000000000000003");
    /// CROSSED on M81: B's twin.
    const D: Address = address!("8d00000000000000000000000000000000000004");
    /// ISOLATED on M82: long 3_722, then a MAKER flip with an empty wallet (v44's split).
    const E: Address = address!("8e00000000000000000000000000000000000005");
    /// ISOLATED on M82: long 3_722, then a MAKER flip with 200_000 in its wallet (v44's split).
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
    /// position, then a TAKER flip back (both v44's split: cross exposure).
    const Q: Address = address!("8f5000000000000000000000000000000000000b");
    /// ISOLATED on M82: a maker flip with another order in the market (v44's split), both filled
    /// in one walk.
    const R: Address = address!("8f6000000000000000000000000000000000000c");
    /// CROSSED (10_000 USD): on M80 the bid behind B's that A's taker flip fills against; on M82
    /// the opening seller, the taker of Q's and R's flips and the maker of W's and Q's.
    const S: Address = address!("8f7000000000000000000000000000000000000d");
    /// ISOLATED on M82 and M83: a maker flip on M82 (v44's split) next to a resting order on
    /// ANOTHER market (M83), whose later fill is then funded in full.
    const T: Address = address!("8f8000000000000000000000000000000000000e");
    /// ISOLATED on M83: the original m8 flip as a MARKET MAKER with a second (far) order —
    /// cancelled `MakerInsolvent`, as in v44.
    const U: Address = address!("8f9000000000000000000000000000000000000f");
    /// ISOLATED on M82 and M83: a TAKER flip on M82 whose headroom is bounded by the reserve of
    /// its resting BID of 1 on M83, whose later fill is then funded in full; then, with a stop
    /// armed on M83, a taker flip back (v44's split).
    const W: Address = address!("8fa0000000000000000000000000000000000010");
    const M80: u64 = 80;
    const M81: u64 = 81;
    const M82: u64 = 82;
    /// Like M82 (the widest band), with no minimum notional: T's and U's 1-unit orders.
    const M83: u64 = 83;
    /// F's wallet after its transfer out: 200_000 (0.2 USDC) — the cash at hand beyond the new silo
    /// is then 200_000 + 149_288_862 − 149_438_300 = 50_562, which v44's split leaves in the
    /// wallet.
    const F_KEEPS: i128 = 200_000;
    /// H's wallet before its flip: the opening fee its silo lost (149_438), so the close proceeds
    /// bring it to exactly the new silo's 149_438_300 — zero headroom. K's: 50_000 more.
    const H_KEEPS: i128 = 149_438;
    const K_KEEPS: i128 = 199_438;
    /// P's wallet before its GTC flip: 100_000 beyond the silo after the close proceeds — the
    /// headroom it would have spent without the fallback, and what its rested remainder needs.
    const P_KEEPS: i128 = 249_438;
    /// T's wallet before its flip: the opening fee its silo lost (149_438) plus 149_438, so the
    /// close proceeds leave `W − opening_margin = 149_438`.
    const T_KEEPS: i128 = 298_876;
    /// W's wallet before its flip, as T's: the close proceeds leave `W − opening_margin = 149_438`,
    /// of which the reserve of its M83 bid (48_180) is kept.
    const W_KEEPS: i128 = 298_876;
    /// W's reserve: its BID of 1 on M83 (value 80_300, 2x), `⌈80_300 / 2⌉ + ⌊80_300 × 10%⌋` (the
    /// fee at the setter's ceiling rate, `MAX_FEE_PPM`).
    const W_RESERVE: i128 = 48_180;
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
    /// KEY calls ([`key_call`]): the flips on M80 (B's cancelled, A's filled) and M81; on M82 E's
    /// and F's maker flips, the two capped taker flips, Q's and R's maker flips and P's GTC flip;
    /// T's flip and its M83 fill; U's flip on M83; W's flip and its M83 fill; Q's taker flip; W's
    /// flip back with a stop armed.
    pub(in crate::tests) const KEY_CALLS: u64 = 16;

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
            (B, "b_isolated_maker_flip_cancelled_as_in_v44"),
            (C, "c_crossed_taker_flip"),
            (D, "d_crossed_maker_flip"),
            (E, "e_isolated_maker_flip_empty_wallet"),
            (F, "f_isolated_maker_flip_small_wallet"),
            (G, "g_crossed_counterparty"),
            (H, "h_isolated_taker_flip_zero_headroom"),
            (K, "k_isolated_taker_flip_partial_headroom"),
            (P, "p_isolated_gtc_flip_remainder_rests"),
            (Q, "q_isolated_maker_and_taker_flips_with_a_cross_position"),
            (R, "r_isolated_maker_flip_with_another_order"),
            (S, "s_crossed_counterparty"),
            (T, "t_isolated_maker_flip_with_an_order_on_another_market"),
            (U, "u_market_maker_m8_flip_with_a_far_bid_cancelled_as_in_v44"),
            (W, "w_isolated_taker_flip_bounded_by_its_order_on_another_market"),
        ] {
            r.actor(u, label);
        }
        r.markets = vec![M80, M81, M82, M83];
        for u in [A, B, C, D, E, F, G, H, K, P, Q, R, T, U, W] {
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
        for u in [A, B, C, D, E, F, G, H, K, P, Q, R, T, U, W] {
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
            (W, M82),
            (W, M83),
        ];
        // The first ticks, before the leverage below: a never-pushed market's price is stale,
        // and a leverage raise there is refused (v46 C, Q44).
        for m in [M80, M81, M82, M83] {
            let u = updateIndexPriceCall { marketId: m, indexPrice: PX, timestamp: T0 };
            r.ok(ORACLE, &u.abi_encode());
        }
        for (u, m) in accounts {
            if m == M80 || (m >= M82 && u != G && u != S) {
                r.ok(u, &setMarginTypeCall { marketId: m, marginType: ISOLATED }.abi_encode());
            }
            r.ok(u, &setLeverageCall { marketId: m, leverage: LEVERAGE }.abi_encode());
        }
        r.checkpoint(
            "setup: M80 (ISOLATED), M81 (CROSSED) and M82 (ISOLATED makers) at $0.0803, 500 / 500 \
             ppm, 2x",
        );

        // ── Block 2: the pure opens — A long 3_722 from B (M80), C long 3_722 from D (M81) ──
        r.next_block(T0 + 3);
        trade(r, M80, A, B, BUY, CLOSE);
        trade(r, M81, C, D, BUY, CLOSE);

        // ── Block 3: on M80, B's maker flip (v44: cancelled) and A's taker flip (filled by V) ──
        r.next_block(T0 + 6);
        let (wa, ma) = (wallet(r, A), position(r, A, M80).2);
        let (ws, b_before) = (wallet(r, S), (wallet(r, B), position(r, B, M80)));
        assert!(trades(&r.ok(B, &order(M80, BUY, FLIP, GTC))).is_empty());
        assert!(trades(&r.ok(S, &order(M80, BUY, FLIP, GTC))).is_empty());
        key_call(&mut keyed);
        let logs = r.ok(A, &order(M80, SELL, FLIP, IOC));
        let c: Vec<I::OrderCancelled> = logs
            .iter()
            .filter(|l| l.data.topics()[0] == I::OrderCancelled::SIGNATURE_HASH)
            .map(|l| I::OrderCancelled::decode_raw_log(l.data.topics(), &l.data.data).unwrap())
            .collect();
        assert_eq!((c.len(), c[0].user, c[0].reason), (1, B, 2), "B: cancelled MakerInsolvent");
        assert_eq!((wallet(r, B), position(r, B, M80)), b_before, "B: untouched, as in v44");
        let t = trades(&logs);
        assert_eq!(t.len(), 1, "A's flip fills against S");
        assert_eq!((t[0].maker, t[0].takerFee, t[0].makerFee), (S, FEE, FEE as i64));
        assert_eq!(
            position(r, A, M80),
            (-(OPEN as i64), value(OPEN) as i64, (OPENING_MARGIN - SHARE) as i64)
        );
        assert_eq!(
            wallet(r, A),
            wa + i128::from(ma) - i128::from(OPENING_MARGIN) - i128::from(FEE - SHARE),
            "A: the wallet funds the new leg and the closing leg's share of the fee"
        );
        // S's CROSSED pure open: no silo, the whole fee from the wallet.
        assert_eq!(position(r, S, M80), (FLIP as i64, -(value(FLIP) as i64), 0));
        assert_eq!(wallet(r, S), ws - i128::from(FEE));
        r.checkpoint("M80: B's maker flip cancelled (v44); A's taker flip pays 160 from margin");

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

        // ── Block 8: the mark back at 0.0803 (liens under-covered); maker flips, v44's split ──
        r.next_block(T0 + 45);
        let down = updateIndexPriceCall { marketId: M82, indexPrice: PX, timestamp: T0 + 45 };
        r.ok(ORACLE, &down.abi_encode());
        assert_eq!(r.view(&getMarkPriceCall { marketId: M82 }), PX);
        // (wallet, silo after the fill) per maker, derived from the state before it.
        for (u, wallet_after, silo_after) in [(E, 0, 148_989_986), (F, 50_562, 149_139_424)] {
            assert!(lien(r, u) > 0 && wallet(r, u) < i128::from(lien(r, u)), "{u}: under-covered");
            let (w0, (amount, vq, silo)) = (wallet(r, u), position(r, u, M82));
            assert_eq!((amount, vq, silo), (CLOSE as i64, -(value(CLOSE) as i64), 149_288_862));
            // `cash_at_hand`: the wallet after the close leg (margin released + realized PnL, which
            // is 0 at the entry price), before the opening margin and the fee.
            let cash = w0 + i128::from(silo) + i128::from(vq) + i128::from(value(CLOSE));
            let requirement = i128::from(value(CLOSE) / LEVERAGE);
            let opening_margin = requirement.min(cash.max(0)); // M1
            let fee = (2 * value(CLOSE)) * RATE / 1_000_000; // 298_876
            // v44's maker split: the margin pays all it can, the wallet any excess.
            let from_margin = i128::from(fee).min(opening_margin);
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
            assert_eq!(wallet(r, u), wallet_after, "{u}");
        }
        // T, next to a resting SELL of 1 on ANOTHER market (M83): v44's split too — the silo pays
        // the whole fee and the wallet keeps 149_438. Then that SELL fills: its 40_150 silo is
        // funded in full and its 40 fee comes out of it — the wallet ends at 109_288.
        let (w0, (_, _, silo)) = (wallet(r, T), position(r, T, M82));
        assert_eq!((w0, silo), (T_KEEPS, 149_288_862));
        key_call(&mut keyed);
        let t = trades(&r.ok(S, &order(M82, BUY, 2 * CLOSE, IOC)));
        assert_eq!((t.len(), t[0].maker), (1, T));
        let opening_margin = value(CLOSE) / LEVERAGE;
        let fee = (2 * value(CLOSE)) * RATE / 1_000_000;
        assert_eq!(position(r, T, M82).2, (opening_margin - fee) as i64);
        assert_eq!(wallet(r, T), 149_438);
        let silo83 = position(r, T, M83).2;
        key_call(&mut keyed);
        let t = trades(&r.ok(S, &order(M83, BUY, 1, IOC)));
        assert_eq!((t.len(), t[0].maker, t[0].makerFee), (1, T, 40));
        assert_eq!(position(r, T, M83), (-1_001, value(1_001) as i64, silo83 + 40_150 - 40));
        assert_eq!(wallet(r, T), 109_288, "funded as under v44");
        r.checkpoint("the maker flips at v44's split: E (empty wallet), F, T (with an M83 order)");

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
        // Q holds a CROSSED long on M81, R a second resting order on M82. Both take v44's split:
        // the silo pays the whole fee; R's second fill is then funded in full. S (CROSSED) sold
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
            // v44's split (the whole fee from the silo); then R's second (pure-open) fill, funded
            // in full.
            let second_margin = value(second) / LEVERAGE;
            let second_fee = value(second) * RATE / 1_000_000;
            let silo_after = opening_margin - fee + second_margin - second_fee;
            let wallet_after =
                w0 + i128::from(silo) - i128::from(opening_margin + second_margin);

            key_call(&mut keyed);
            let logs = r.ok(S, &order(M82, BUY, 2 * CLOSE + second, IOC));
            let t = trades(&logs);
            assert_eq!(t.len(), 1 + usize::from(second > 0), "{u}");
            assert!(t.iter().all(|t| t.maker == u));
            assert_eq!(t[0].makerFee, fee as i64);
            let short = -(CLOSE as i64) - second as i64;
            assert_eq!(position(r, u, M82).0, short, "{u}");
            assert_eq!(position(r, u, M82).2, silo_after as i64, "{u}: v44's split");
            assert_eq!(wallet(r, u), wallet_after, "{u}: the wallet paid no fee");
        }
        r.checkpoint("maker flips next to a cross position (Q) and another order (R)");

        // ── Block 11: two more TAKER flips on M82 — W bounded by a reserve, Q cross-exposed ──
        //
        // W rests a BID of 1 on M83 and keeps 298_876: after the close proceeds its headroom
        // beyond the new silo is 149_438, of which the bid's reserve (48_180) is kept back — the
        // wallet pays 101_258 of the closing share and the silo the other 197_618. Q, short 3_722
        // after its maker flip, flips back as a TAKER: it holds a CROSSED long on M81 — any cross
        // exposure, so v44's split, the silo pays the whole fee. Then S sells 1 into W's bid: its
        // 40_150 silo is funded in full (wallet 8_030).
        r.next_block(T0 + 52);
        trade(r, M82, W, S, BUY, CLOSE);
        assert!(trades(&r.ok(W, &order(M83, BUY, 1, GTC))).is_empty());
        let out = u64::try_from(wallet(r, W) - W_KEEPS).unwrap();
        r.ok(W, &transferFromPerpCall { amount: out }.abi_encode());
        let fee = (2 * value(CLOSE)) * RATE / 1_000_000; // 298_876
        let opening_margin = value(CLOSE) / LEVERAGE;
        // (taker, its side, its silo before, the wallet's part of the fee)
        for (u, side, silo0, wallet_part) in
            [(W, SELL, 149_288_862, 101_258), (Q, BUY, 149_139_424, 0)]
        {
            let (w0, (amount, _, silo)) = (wallet(r, u), position(r, u, M82));
            assert_eq!(silo, silo0, "{u}");
            let sign = if side == SELL { 1 } else { -1 };
            assert_eq!(amount, sign * CLOSE as i64, "{u}");
            if u == W {
                let cash = w0 + i128::from(silo) - W_RESERVE;
                assert_eq!(cash - i128::from(opening_margin), wallet_part, "W's headroom");
            }
            assert!(trades(&r.ok(S, &order(M82, 1 - side, 2 * CLOSE, GTC))).is_empty());
            key_call(&mut keyed);
            let t = trades(&r.ok(u, &order(M82, side, 2 * CLOSE, IOC)));
            assert_eq!((t.len(), t[0].taker, t[0].takerFee), (1, u, fee), "{u}");
            let silo_after = opening_margin - (fee - u64::try_from(wallet_part).unwrap());
            assert_eq!(position(r, u, M82).2, silo_after as i64, "{u}");
            assert_eq!(position(r, u, M82).0, -amount, "{u}: flipped");
            let wallet_after =
                w0 + i128::from(silo) - i128::from(opening_margin) - wallet_part;
            assert_eq!(wallet(r, u), wallet_after, "{u}");
        }
        assert_eq!(wallet(r, W), W_RESERVE, "the reserve kept back");
        assert_eq!(position(r, Q, M82).2, (opening_margin - fee) as i64, "Q: v44's split");
        key_call(&mut keyed);
        let t = trades(&r.ok(S, &order(M83, SELL, 1, IOC)));
        assert_eq!((t.len(), t[0].maker, t[0].makerFee), (1, W, 40));
        assert_eq!(position(r, W, M83), (1, -(value(1) as i64), 40_150 - 40), "funded in full");
        assert_eq!(wallet(r, W), W_RESERVE - 40_150);
        // W then arms a reduce-only STOP_MARKET SELL of 1 on M83 (its long there), tops its wallet
        // up by 1 USDC and flips M82 back as a taker into S's ask. With a conditional armed it
        // takes v44's split (fifth review): the silo pays the whole fee although the wallet has
        // headroom for the whole 149_438 closing share.
        let stop = placeAlgoOrderCall {
            algoType: 0,
            marketId: M83,
            side: SELL,
            orderType: 1, // STOP_MARKET
            triggerPrice: 700,
            price: 0,
            quantity: 1,
            tif: 0,
            workingType: 0,
            clientAlgoId: FixedBytes::default(),
            flags: 1, // reduce-only
        };
        r.ok(W, &stop.abi_encode());
        r.ok(W, &transferToPerpCall { amount: USD }.abi_encode());
        let (w0, silo) = (wallet(r, W), position(r, W, M82).2);
        assert_eq!((w0, silo), (W_RESERVE - 40_150 + i128::from(USD), 149_240_682));
        assert!(trades(&r.ok(S, &order(M82, SELL, 2 * CLOSE, GTC))).is_empty());
        key_call(&mut keyed);
        let t = trades(&r.ok(W, &order(M82, BUY, 2 * CLOSE, IOC)));
        assert_eq!((t.len(), t[0].taker, t[0].takerFee), (1, W, fee));
        let back = (CLOSE as i64, -(value(CLOSE) as i64), (opening_margin - fee) as i64);
        assert_eq!(position(r, W, M82), back, "W: v44's split, its stop armed");
        assert_eq!(wallet(r, W), w0 + i128::from(silo) - i128::from(opening_margin));
        r.checkpoint(
            "the taker flips: W (bounded by its M83 bid's reserve), Q (cross: v44), W back (an \
             armed stop: v44)",
        );

        // ── Block 12: the TAKER fallback — a crossing GTC flip whose remainder rests ──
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

        // ── Block 13: the m8 flip by a MARKET MAKER with a second (far) order, on M83 ──
        //
        // U, long 3_722 with a far BID of 1 at 0.0700 and the m8 SELL of 3_726: the maker split is
        // v44's, the new 4-unit short would keep 11_002 of margin, under maintenance, so the fill
        // is cancelled `MakerInsolvent` (reason 2) — the known maker limitation — and S's IOC
        // fills nothing.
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
        let before = (wallet(r, U), position(r, U, M83));
        key_call(&mut keyed);
        let logs = r.ok(S, &order(M83, BUY, FLIP, IOC));
        assert!(trades(&logs).is_empty(), "nothing fills");
        let cancelled = |l: &&Log| l.data.topics()[0] == I::OrderCancelled::SIGNATURE_HASH;
        assert_eq!(logs.iter().filter(cancelled).count(), 1, "U's flip, cancelled MakerInsolvent");
        assert_eq!((wallet(r, U), position(r, U, M83)), before, "U: untouched, as in v44");
        r.checkpoint("the m8 flip by a market maker: cancelled MakerInsolvent, as in v44");

        assert_eq!(keyed, KEY_CALLS, "the key calls the sweeps count on");
        r.checkpoint("end");
        rec
    }
}
