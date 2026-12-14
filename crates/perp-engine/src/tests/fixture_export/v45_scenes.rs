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
    const M80: u64 = 80;
    const M81: u64 = 81;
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
    /// KEY calls ([`key_call`]): the two flips.
    pub(in crate::tests) const KEY_CALLS: u64 = 2;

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
        ] {
            r.actor(u, label);
        }
        r.markets = vec![M80, M81];
        for u in [A, B, C, D] {
            r.mint(u, 1_000 * USD);
        }
        let mut keyed = 0;

        // ── Block 1: roles, two market-8-shaped markets at 500 / 500 ppm, money in, 2x ──
        r.ok(ADMIN, &initAdminCall { admin: ADMIN }.abi_encode());
        r.init_vault(ADMIN);
        r.ok(ADMIN, &setOracleAddressCall { oracle: ORACLE }.abi_encode());
        for m in [M80, M81] {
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
                priceBandBps: 0,
            };
            r.ok(ADMIN, &add.abi_encode());
            let rates = setMarketFeeRatesCall { marketId: m, makerFeePpm: RATE, takerFeePpm: RATE };
            r.ok(ADMIN, &rates.abi_encode());
        }
        for u in [A, B, C, D] {
            r.deposit(u, 1_000 * USD);
            r.ok(u, &transferToPerpCall { amount: 1_000 * USD }.abi_encode());
        }
        for (u, m) in [(A, M80), (B, M80), (C, M81), (D, M81)] {
            if m == M80 {
                r.ok(u, &setMarginTypeCall { marketId: m, marginType: ISOLATED }.abi_encode());
            }
            r.ok(u, &setLeverageCall { marketId: m, leverage: LEVERAGE }.abi_encode());
        }
        for m in [M80, M81] {
            let u = updateIndexPriceCall { marketId: m, indexPrice: PX, timestamp: T0 };
            r.ok(ORACLE, &u.abi_encode());
        }
        r.checkpoint("setup: M80 (ISOLATED) and M81 (CROSSED) at $0.0803, 500 / 500 ppm, 2x");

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
        assert_eq!(keyed, KEY_CALLS, "the key calls the sweeps count on");
        r.checkpoint("end");
        rec
    }
}
