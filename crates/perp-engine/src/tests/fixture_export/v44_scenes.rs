//! (k) **v44 scenes** — the round's new calls and the trigger budget, each a deterministic
//! fixture of its own (requested by perpdex-perf, whose verifier models all three):
//!
//! * `cancel_all` (V5a) — `cancelAllOrders` and its signed twin `cancelAllOrdersSigned`: an
//!   account's book orders on both sides (levels shared with a provider) and every kind of
//!   conditional (stop-market, take-profit limit and market, closePosition, an active and a
//!   pending trailing stop) cancelled with reason 0 in one call; the same call again `(0, 0)` with
//!   no event; an unknown market refused; the provider's order at a shared level still filled.
//!   Then the signed twin relayed by another EOA (book + algo), its resend a duplicate, a signed
//!   unknown market refused after the burn, a signed no-op; a sub-account's through
//!   `asSubAccount`; one on a HALTED market (Q37).
//! * `market_cancel` (V5b) — `cancelMarketOrders` on a HALTED market: the refusals (not halted,
//!   reduce-only is not halted, a stranger, an unknown market), then 311 book orders and 4
//!   conditionals drained in two calls — the admin's (256, `done = false`) and the guardian's
//!   (the rest, `done = true`), each with its `MarketOrdersCancelled`, every order reason 13 — and
//!   a third call `(0, 0, true)` with no event. The book before the halt sat far above the index,
//!   so the push before it published price2 = index + 3% (V1); after the resume the first push
//!   publishes price2 = index (Q47's basis reset), and the book matches again. Last, a market
//!   drained under the GLOBAL halt.
//! * `trigger_budget` (V3) — two crash ticks. M74: 35 placing stops and 22 underwater longs; the
//!   tick fires 30 stops and liquidates 20 (50 − 30), the drain fires the other 5 and liquidates
//!   the other 2. M75: 65 no-op stops (owners with no position, reason 6) ahead of 5 real ones and
//!   an underwater long; the tick spends 64 no-ops on their own cap, fires no real stop and
//!   liquidates the long (50 − 0 left), the drain spends the 65th and fires the 5 real stops.
use super::*;
use crate::account::signing::{put, write_signed_header};
use crate::interface::IPerpDex::{
    cancelAllOrdersCall, cancelAllOrdersSignedCall, cancelMarketOrdersCall, setGlobalStatusCall,
    setGuardianAddressCall, setMarketStatusCall,
};

const CHAIN_ID: u64 = 1;
const ADMIN: Address = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
const ORACLE: Address = address!("0000000000000000000000000000000000000c1e");
const USD: u64 = 1_000_000;
const BUY: u8 = 0;
const SELL: u8 = 1;
const RO: u8 = 0b01;
const CLOSE_POSITION: u8 = 0b10;
const ISOLATED: u8 = 1;
const STOP_MARKET: u8 = 1;
const TAKE_PROFIT: u8 = 2;
const TAKE_PROFIT_MARKET: u8 = 3;
const TRAILING: u8 = 4;
const HALTED: u8 = 2;
const REDUCE_ONLY: u8 = 1;
const NORMAL: u8 = 0;
const T0: u64 = 3_600;
const UNKNOWN_MARKET: u64 = 99;

/// Every market prices in cents (`priceDecimals` 2) and trades whole units.
const fn px(dollars: u64) -> u64 {
    dollars * 100
}

fn limit(m: u64, side: u8, price: u64, qty: u64, flags: u8) -> Vec<u8> {
    placeOrderCall {
        marketId: m,
        side,
        price,
        quantity: qty,
        orderType: 0,
        tif: 0,
        clientOrderId: FixedBytes::default(),
        flags,
    }
    .abi_encode()
}

fn market(m: u64, side: u8, qty: u64) -> Vec<u8> {
    placeOrderCall {
        marketId: m,
        side,
        price: 0,
        quantity: qty,
        orderType: 1,
        tif: 0,
        clientOrderId: FixedBytes::default(),
        flags: 0,
    }
    .abi_encode()
}

/// A GTC limit as a batch item.
fn item(m: u64, side: u8, price: u64, qty: u64) -> PlaceItem {
    PlaceItem {
        marketId: m,
        side,
        price,
        quantity: qty,
        orderType: 0,
        tif: 0,
        clientOrderId: FixedBytes::default(),
        flags: 0,
    }
}

/// A conditional (GTC child): `kind` 1 STOP_MARKET / 2 TAKE_PROFIT (limit at `price`) / 3
/// TAKE_PROFIT_MARKET (`qty` 0 with CLOSE_POSITION) / 4 TRAILING_STOP_MARKET (`trigger` = the
/// activation price, 0 = now; `price` = the callback in bps).
fn algo(m: u64, side: u8, kind: u8, trigger: u64, price: u64, qty: u64, flags: u8) -> Vec<u8> {
    placeAlgoOrderCall {
        algoType: 0,
        marketId: m,
        side,
        orderType: kind,
        triggerPrice: trigger,
        price,
        quantity: qty,
        tif: 0,
        workingType: 0,
        clientAlgoId: FixedBytes::default(),
        flags,
    }
    .abi_encode()
}

fn rows<E: SolEvent>(logs: &[Log]) -> Vec<E> {
    logs.iter()
        .filter(|l| l.data.topics()[0] == E::SIGNATURE_HASH)
        .map(|l| E::decode_raw_log(l.data.topics(), &l.data.data).unwrap())
        .collect()
}

/// The oracle pushes `index` on `m` at the aligned `ts`: one accepted window, its event.
fn tick(r: &mut Recorder, m: u64, index: u64, ts: u64) -> (I::MarkPriceUpdated, Vec<Log>) {
    let u = updateIndexPriceCall { marketId: m, indexPrice: index, timestamp: ts };
    let logs = r.ok(ORACLE, &u.abi_encode());
    let mut e = rows::<I::MarkPriceUpdated>(&logs);
    assert_eq!(e.len(), 1, "m{m} @{ts}: an accepted window");
    (e.remove(0), logs)
}

/// `addMarket` (0 / 2 decimals, $100, 15 s windows, no funding, no clearance fee, the widest band,
/// the 10 USDC minimum notional) with one tier at `max_lev`.
fn add_market(r: &mut Recorder, m: u64, max_lev: u32) {
    let add = addMarketCall {
        marketId: m,
        baseDecimals: 0,
        priceDecimals: 2,
        tickSize: 1,
        stepSize: 1,
        minQuantity: 1,
        maxQuantity: 1_000_000,
        maxPrice: 100_000_000,
        priceUpdateInterval: 15,
        fundingInterval: 0,
        interestRate: 0,
        liquidationFeeRateBps: 0,
        initialMarkPrice: px(100),
        priceBandBps: crate::math::MAX_PRICE_BAND_BPS,
    };
    r.ok(ADMIN, &add.abi_encode());
    let tiers = setMarginTiersCall {
        marketId: m,
        lowerBounds: vec![0],
        maxLeverages: vec![max_lev],
        maintMarginRatesPpm: vec![0],
        notionalCap: 0,
    };
    r.ok(ADMIN, &tiers.abi_encode());
}

/// Admin, vault and oracle — the first calls of every scene.
fn roles(r: &mut Recorder) {
    r.ok(ADMIN, &initAdminCall { admin: ADMIN }.abi_encode());
    r.init_vault(ADMIN);
    r.ok(ADMIN, &setOracleAddressCall { oracle: ORACLE }.abi_encode());
}

/// `u` deposits `dollars` and moves them all to its perp wallet.
fn fund(r: &mut Recorder, u: Address, dollars: u64) {
    r.deposit(u, dollars * USD);
    r.ok(u, &transferToPerpCall { amount: dollars * USD }.abi_encode());
}

fn open_orders(r: &mut Recorder, u: Address, m: u64) -> usize {
    r.view(&getOpenOrdersCall { user: u, marketId: m }).orderIds.len()
}

fn open_algos(r: &mut Recorder, u: Address, m: u64) -> usize {
    r.view(&getOpenAlgoOrdersCall { user: u, marketId: m }).len()
}

/// Marks the next call a KEY call: a fault sweep sweeps it whatever its stride (amendment T3), so
/// the calls each scene exists for are faulted on every run. A no-op without `fault-inject`.
fn key_call(marked: &mut u64) {
    *marked += 1;
    #[cfg(feature = "fault-inject")]
    crate::tests::fault_sweep::sweep_next_call();
}

// ── cancel_all (V5a) ───────────────────────────────────────────────────────────────────────────

pub(in crate::tests) mod cancel_all {
    use super::*;

    const LP: Address = address!("7777777777777777777777777777777777777777");
    /// Cancels its own orders directly.
    const A: Address = address!("7a00000000000000000000000000000000000001");
    /// Holds API key 0; its cancel-all is signed and relayed by R.
    const B: Address = address!("7b00000000000000000000000000000000000002");
    /// The relayer: an EOA with no money, sending B's signed calls.
    const R: Address = address!("7c00000000000000000000000000000000000003");
    /// A master whose sub-account rests orders and cancels them through `asSubAccount`.
    const MS: Address = address!("7d00000000000000000000000000000000000004");
    const M70: u64 = 70;
    const M71: u64 = 71;
    const RECV: u64 = 60;
    /// KEY calls ([`key_call`]): A's cancel-all, B's signed one, the sub's.
    pub(in crate::tests) const KEY_CALLS: u64 = 3;

    /// `account`'s signed cancel-all of `market` at `(ts, RECV)`, key 0 (75-byte message, Q34).
    fn signed(sk: &SigningKey, account: Address, market: u64, ts: u64) -> Vec<u8> {
        let mut msg = [0u8; 75];
        let mut c = write_signed_header(&mut msg, b"perpdex_v1_mass_cancel", CHAIN_ID);
        c = put(&mut msg, c, account.as_slice());
        c = put(&mut msg, c, &market.to_be_bytes());
        c = put(&mut msg, c, &ts.to_be_bytes());
        c = put(&mut msg, c, &RECV.to_be_bytes());
        c = put(&mut msg, c, &[0]);
        assert_eq!(c, msg.len(), "the 75-byte layout");
        cancelAllOrdersSignedCall {
            account,
            marketId: market,
            timestamp: ts,
            recvWindow: RECV,
            keyId: 0,
            signature: sk.sign(&msg).to_bytes().to_vec().into(),
        }
        .abi_encode()
    }

    /// The counts the last call returned (a cancel-all, or an `asSubAccount` wrapping one).
    fn counts(r: &Recorder) -> (u32, u32) {
        let x = cancelAllOrdersCall::abi_decode_returns(&r.last_ret).unwrap();
        (x.cancelledOrders, x.cancelledAlgoOrders)
    }

    /// Every cancel in `logs` is `user`'s, with reason 0: `(book, algo)`.
    fn user_cancels(logs: &[Log], user: Address) -> (usize, usize) {
        let book = rows::<I::OrderCancelled>(logs);
        let algo = rows::<I::AlgoOrderCancelled>(logs);
        assert!(book.iter().all(|e| e.user == user && e.reason == 0), "book cancels: {user}, 0");
        assert!(algo.iter().all(|e| e.user == user && e.reason == 0), "algo cancels: {user}, 0");
        (book.len(), algo.len())
    }

    fn cancel_all(m: u64) -> Vec<u8> {
        cancelAllOrdersCall { marketId: m }.abi_encode()
    }

    fn as_sub(sub: Address, inner: Vec<u8>) -> Vec<u8> {
        asSubAccountCall { subAccount: sub, data: Bytes::from(inner) }.abi_encode()
    }

    pub(in crate::tests) fn scenario() -> Recorder {
        let mut rec = Recorder::new(T0, CHAIN_ID);
        let r = &mut rec;
        for (u, label) in [
            (ADMIN, "admin"),
            (ORACLE, "oracle"),
            (LP, "lp"),
            (A, "a_cancel_all"),
            (B, "b_signed_cancel_all"),
            (R, "r_relayer"),
            (MS, "ms_master"),
        ] {
            r.actor(u, label);
        }
        r.markets = vec![M70, M71];
        r.mint(LP, 10_000_000 * USD);
        for u in [A, B, MS] {
            r.mint(u, 100_000 * USD);
        }
        let sk = SigningKey::from_bytes(&[0x7b; 32]);
        let mut keyed = 0;

        // ── Block 1: roles, two markets, money in, B's key, MS's sub-account, the first ticks ──
        roles(r);
        for m in [M70, M71] {
            add_market(r, m, 20);
        }
        fund(r, LP, 10_000_000);
        for u in [A, B, MS] {
            fund(r, u, 100_000);
        }
        for m in [M70, M71] {
            r.ok(LP, &setMarginTypeCall { marketId: m, marginType: ISOLATED }.abi_encode());
        }
        let reg = registerApiKeyCall {
            keyId: 0,
            pubkey: FixedBytes(sk.verifying_key().to_bytes()),
            expiry: 0,
        };
        r.ok(B, &reg.abi_encode());
        r.ok(MS, &createSubAccountCall { name: "sub".into() }.abi_encode());
        let s = createSubAccountCall::abi_decode_returns(&r.last_ret).unwrap();
        r.actor(s, "ms_master.sub");
        let to_sub =
            internalTransferCall { to: s, fromWallet: 1, toWallet: 1, amount: 10_000 * USD };
        r.ok(MS, &to_sub.abi_encode());
        for m in [M70, M71] {
            tick(r, m, px(100), T0);
        }
        r.checkpoint("setup: roles, M70 / M71 at $100, money in, B's API key, MS's sub-account");

        // ── Block 2: A long 10, B short 10 on M70 ──
        r.next_block(T0 + 3);
        r.ok(LP, &limit(M70, SELL, px(100), 10, 0));
        r.ok(A, &market(M70, BUY, 10));
        r.ok(LP, &limit(M70, BUY, px(100), 10, 0));
        r.ok(B, &market(M70, SELL, 10));

        // ── Block 3: the books and every kind of conditional ──
        r.next_block(T0 + 6);
        r.ok(LP, &limit(M70, BUY, px(98), 5, 0));
        r.ok(LP, &limit(M70, SELL, px(102), 5, 0));
        // A: four book orders on M70 (the $98 bid and the $102 ask behind LP's at their level, a
        // reduce-only ask) and one on M71, which its M70 cancel-all leaves alone.
        r.ok(A, &limit(M70, BUY, px(98), 1, 0));
        r.ok(A, &limit(M70, BUY, px(97), 2, 0));
        r.ok(A, &limit(M70, SELL, px(102), 1, 0));
        r.ok(A, &limit(M70, SELL, px(103), 3, RO));
        r.ok(A, &limit(M71, BUY, px(99), 1, 0));
        // A's five conditionals on M70: a stop-market, a take-profit LIMIT (it holds a reduce-only
        // slot), a closePosition take-profit, an active trailing stop and a pending one.
        r.ok(A, &algo(M70, SELL, STOP_MARKET, px(90), 0, 5, RO));
        r.ok(A, &algo(M70, SELL, TAKE_PROFIT, px(110), px(110), 2, RO));
        r.ok(A, &algo(M70, SELL, TAKE_PROFIT_MARKET, px(112), 0, 0, CLOSE_POSITION));
        r.ok(A, &algo(M70, SELL, TRAILING, 0, 100, 3, RO));
        r.ok(A, &algo(M70, SELL, TRAILING, px(105), 200, 2, RO));
        // B: a reduce-only bid at A's $97 level, an ask, a stop-market and an active trailing stop.
        r.ok(B, &limit(M70, BUY, px(97), 2, RO));
        r.ok(B, &limit(M70, SELL, px(104), 1, 0));
        r.ok(B, &algo(M70, BUY, STOP_MARKET, px(110), 0, 4, RO));
        r.ok(B, &algo(M70, BUY, TRAILING, 0, 150, 2, RO));
        // The sub: a bid and an ask, through its master.
        r.ok(MS, &as_sub(s, limit(M70, BUY, px(96), 1, 0)));
        r.ok(MS, &as_sub(s, limit(M70, SELL, px(105), 1, 0)));
        assert_eq!((open_orders(r, A, M70), open_algos(r, A, M70)), (4, 5));
        r.checkpoint("the books and conditionals before the cancel-alls");

        // ── Block 4: A's cancel-all ──
        r.next_block(T0 + 9);
        key_call(&mut keyed);
        let logs = r.ok(A, &cancel_all(M70));
        assert_eq!(counts(r), (4, 5), "A: four book orders, five conditionals");
        assert_eq!(user_cancels(&logs, A), (4, 5));
        assert!(rows::<I::AccountBalanceChanged>(&logs).is_empty(), "a cancel moves no balance");
        assert_eq!((open_orders(r, A, M70), open_algos(r, A, M70)), (0, 0));
        assert_eq!(open_orders(r, A, M71), 1, "the other market is left alone");
        // Nothing left: (0, 0), no event.
        assert!(r.ok(A, &cancel_all(M70)).is_empty(), "an empty cancel-all emits nothing");
        assert_eq!(counts(r), (0, 0));
        r.refused(A, &cancel_all(UNKNOWN_MARKET), "cancelAllOrders: unknown market");
        // LP's $98 bid, which A's shared that level with, still fills.
        let logs = r.ok(A, &market(M70, SELL, 1));
        let trades = rows::<I::Trade>(&logs);
        assert_eq!(trades.len(), 1);
        assert_eq!(trades[0].price, px(98));
        r.checkpoint("A's cancel-all: its four book orders and five conditionals, reason 0");

        // ── Block 5: B's signed cancel-all, relayed by R ──
        r.next_block(T0 + 12);
        let s1 = signed(&sk, B, M70, T0 + 12);
        key_call(&mut keyed);
        let logs = r.ok(R, &s1);
        assert_eq!(counts(r), (2, 2), "B: two book orders, two conditionals");
        assert_eq!(user_cancels(&logs, B), (2, 2));
        assert_eq!((open_orders(r, B, M70), open_algos(r, B, M70)), (0, 0));
        r.refused(R, &s1, "cancelAllOrdersSigned: duplicate signature (already submitted)");
        // An unknown market is refused AFTER the burn: the resend is a duplicate.
        let s2 = signed(&sk, B, UNKNOWN_MARKET, T0 + 12);
        r.refused(R, &s2, "cancelAllOrdersSigned: unknown market");
        r.refused(R, &s2, "cancelAllOrdersSigned: duplicate signature (already submitted)");
        // Nothing left: (0, 0), no event — the signature is still spent.
        let s3 = signed(&sk, B, M70, T0 + 11);
        assert!(r.ok(R, &s3).is_empty(), "a signed no-op emits nothing");
        assert_eq!(counts(r), (0, 0));
        r.refused(R, &s3, "cancelAllOrdersSigned: duplicate signature (already submitted)");

        // ── Block 6: the sub's cancel-all through its master; a cancel-all on a HALTED market ──
        r.next_block(T0 + 15);
        key_call(&mut keyed);
        let logs = r.ok(MS, &as_sub(s, cancel_all(M70)));
        assert_eq!(counts(r), (2, 0), "the sub's two book orders");
        assert_eq!(user_cancels(&logs, s), (2, 0));
        r.ok(ADMIN, &setMarketStatusCall { marketId: M71, status: HALTED }.abi_encode());
        let logs = r.ok(A, &cancel_all(M71));
        assert_eq!(counts(r), (1, 0), "Q37: a cancel-all is allowed on a halted market");
        assert_eq!(user_cancels(&logs, A), (1, 0));
        r.ok(ADMIN, &setMarketStatusCall { marketId: M71, status: NORMAL }.abi_encode());
        // Only LP's orders are left on M70, and no conditional: the next ticks fire nothing.
        for u in [A, B, s] {
            assert_eq!((open_orders(r, u, M70), open_algos(r, u, M70)), (0, 0), "{u}");
        }
        for m in [M70, M71] {
            let (_, logs) = tick(r, m, px(100), T0 + 15);
            assert!(rows::<I::AlgoOrderTriggered>(&logs).is_empty(), "m{m}: nothing left to fire");
        }
        assert_eq!(keyed, KEY_CALLS, "the key calls the sweeps count on");
        r.checkpoint("end");
        rec
    }
}

// ── market_cancel (V5b) ────────────────────────────────────────────────────────────────────────

pub(in crate::tests) mod market_cancel {
    use super::*;

    const GUARDIAN: Address = address!("9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a");
    /// Rests the bids (150 levels) and a long's counterparty.
    const LP1: Address = address!("7100000000000000000000000000000000000001");
    /// Rests the asks (150 levels, far above the index) and 10 bids behind LP1's at the top.
    const LP2: Address = address!("7200000000000000000000000000000000000002");
    /// Long 10, with a far reduce-only ask and four conditionals.
    const U: Address = address!("7300000000000000000000000000000000000003");
    /// The taker after the resume.
    const T: Address = address!("7400000000000000000000000000000000000004");
    /// Neither admin nor guardian.
    const STRANGER: Address = address!("5555555555555555555555555555555555555555");
    const M72: u64 = 72;
    /// Drained under the GLOBAL halt.
    const M73: u64 = 73;
    const LEVELS: u64 = 150;
    const SHARED: u64 = 10;
    const BUDGET: u32 = crate::risk::MAX_MARKET_CANCEL_PER_CALL;
    /// KEY calls ([`key_call`]): the three drain calls that cancel.
    pub(in crate::tests) const KEY_CALLS: u64 = 3;

    fn cancel_market(m: u64) -> Vec<u8> {
        cancelMarketOrdersCall { marketId: m }.abi_encode()
    }

    /// `(orders, algo, done)` of the last call.
    fn ret(r: &Recorder) -> (u32, u32, bool) {
        let x = cancelMarketOrdersCall::abi_decode_returns(&r.last_ret).unwrap();
        (x.cancelledOrders, x.cancelledAlgoOrders, x.done)
    }

    /// Every cancel in `logs` carries reason 13 on `m`: `(book, algo)`.
    fn market_cancels(logs: &[Log], m: u64) -> (u32, u32) {
        let book = rows::<I::OrderCancelled>(logs);
        let algo = rows::<I::AlgoOrderCancelled>(logs);
        assert!(book.iter().all(|e| e.marketId == m && e.reason == 13), "book cancels: 13");
        assert!(algo.iter().all(|e| e.marketId == m && e.reason == 13), "algo cancels: 13");
        (book.len() as u32, algo.len() as u32)
    }

    /// The one `MarketOrdersCancelled` of `logs`: `(orders, algo, done, by)`.
    fn summary(logs: &[Log]) -> (u32, u32, bool, Address) {
        let s = rows::<I::MarketOrdersCancelled>(logs);
        assert_eq!(s.len(), 1, "one summary per call that cancelled");
        (s[0].cancelledOrders, s[0].cancelledAlgoOrders, s[0].done, s[0].by)
    }

    /// `prices` as GTC limits of one unit, in batches of `MAX_BATCH_PLACE`.
    fn rest_levels(r: &mut Recorder, who: Address, m: u64, side: u8, prices: &[u64]) {
        for chunk in prices.chunks(crate::batch::MAX_BATCH_PLACE) {
            let items = chunk.iter().map(|&p| item(m, side, p, 1)).collect();
            let logs = r.ok(who, &batchPlaceOrdersCall { orders: items }.abi_encode());
            assert_eq!(rows::<I::OrderRested>(&logs).len(), chunk.len(), "every item rests");
        }
    }

    pub(in crate::tests) fn scenario() -> Recorder {
        let mut rec = Recorder::new(T0, CHAIN_ID);
        let r = &mut rec;
        for (u, label) in [
            (ADMIN, "admin"),
            (ORACLE, "oracle"),
            (GUARDIAN, "guardian"),
            (LP1, "lp1_bids"),
            (LP2, "lp2_asks"),
            (U, "u_long_with_conditionals"),
            (T, "t_taker"),
            (STRANGER, "stranger"),
        ] {
            r.actor(u, label);
        }
        r.markets = vec![M72, M73];
        for u in [LP1, LP2] {
            r.mint(u, 10_000_000 * USD);
        }
        for u in [U, T] {
            r.mint(u, 100_000 * USD);
        }
        let mut keyed = 0;

        // ── Block 1: roles (a guardian), two markets, money in, the first ticks ──
        roles(r);
        r.ok(ADMIN, &setGuardianAddressCall { guardian: GUARDIAN }.abi_encode());
        for m in [M72, M73] {
            add_market(r, m, 20);
        }
        for u in [LP1, LP2] {
            fund(r, u, 10_000_000);
            for m in [M72, M73] {
                r.ok(u, &setMarginTypeCall { marketId: m, marginType: ISOLATED }.abi_encode());
            }
        }
        for u in [U, T] {
            fund(r, u, 100_000);
        }
        for m in [M72, M73] {
            tick(r, m, px(100), T0);
        }
        r.checkpoint("setup: roles and a guardian, M72 / M73 at $100, money in");

        // ── Block 2: U long 10 with a far reduce-only ask and four conditionals; M73's two ──
        r.next_block(T0 + 3);
        r.ok(LP1, &limit(M72, SELL, px(100), 10, 0));
        r.ok(U, &market(M72, BUY, 10));
        r.ok(U, &limit(M72, SELL, px(140), 2, RO));
        r.ok(U, &algo(M72, SELL, STOP_MARKET, px(80), 0, 5, RO));
        r.ok(U, &algo(M72, SELL, TAKE_PROFIT_MARKET, px(125), 0, 0, CLOSE_POSITION));
        r.ok(U, &algo(M72, SELL, TRAILING, 0, 100, 3, RO));
        r.ok(U, &algo(M72, SELL, TRAILING, px(110), 200, 2, RO));
        r.ok(LP1, &limit(M73, BUY, px(99), 1, 0));
        r.ok(LP1, &limit(M73, SELL, px(101), 1, 0));

        // ── Block 3: a lopsided book — asks from $130, bids from $99 down ──
        // The second's first best-quote change is LP2's first ask (mid $130, one-sided): the basis
        // sample that holds price2 at index + 3% until the drain resets it.
        r.next_block(T0 + 6);
        let asks: Vec<u64> = (0..LEVELS).map(|i| px(130) + i).collect();
        rest_levels(r, LP2, M72, SELL, &asks);
        let bids: Vec<u64> = (0..LEVELS).map(|i| px(99) - i).collect();
        rest_levels(r, LP1, M72, BUY, &bids);
        rest_levels(r, LP2, M72, BUY, &bids[..SHARED as usize]);
        let book = 2 * LEVELS + SHARED + 1;
        r.checkpoint("the lopsided M72 book: 311 orders on 301 levels, U's four conditionals");

        // ── Block 4: the push before the halt, the refusals, the halt ──
        r.next_block(T0 + 15);
        let (e, _) = tick(r, M72, px(100), T0 + 15);
        assert_eq!((e.indexPrice, e.price2), (px(100), px(103)), "V1: the far book, at +3%");
        let input = cancel_market(M72);
        r.refused(ADMIN, &input, "cancelMarketOrders: market is not halted");
        r.ok(GUARDIAN, &setMarketStatusCall { marketId: M72, status: REDUCE_ONLY }.abi_encode());
        r.refused(GUARDIAN, &input, "cancelMarketOrders: market is not halted");
        r.refused(STRANGER, &input, "not authorised: caller is not admin or guardian");
        r.refused(ADMIN, &cancel_market(UNKNOWN_MARKET), "cancelMarketOrders: unknown market");
        r.ok(GUARDIAN, &setMarketStatusCall { marketId: M72, status: HALTED }.abi_encode());
        r.checkpoint("M72 halted");

        // ── Block 5: the admin's call — the budget runs out (asks far → near, then bids) ──
        r.next_block(T0 + 18);
        key_call(&mut keyed);
        let logs = r.ok(ADMIN, &input);
        assert_eq!(ret(r), (BUDGET, 0, false));
        assert_eq!(market_cancels(&logs, M72), (BUDGET, 0));
        assert_eq!(summary(&logs), (BUDGET, 0, false, ADMIN));
        r.checkpoint("the admin's cancelMarketOrders: 256 cancelled, done = false");

        // ── Block 6: the guardian's call ends it; a third call is a silent no-op ──
        r.next_block(T0 + 21);
        let rest = book as u32 - BUDGET;
        key_call(&mut keyed);
        let logs = r.ok(GUARDIAN, &input);
        assert_eq!(ret(r), (rest, 4, true));
        assert_eq!(market_cancels(&logs, M72), (rest, 4));
        assert_eq!(summary(&logs), (rest, 4, true, GUARDIAN));
        assert!(r.ok(GUARDIAN, &input).is_empty(), "nothing live: no event");
        assert_eq!(ret(r), (0, 0, true));
        for side in [BUY, SELL] {
            assert!(r.view(&getBookPricesCall { marketId: M72, side }).is_empty());
        }
        assert_eq!((open_orders(r, U, M72), open_algos(r, U, M72)), (0, 0));
        r.checkpoint("M72 drained: done");

        // ── Block 7: the resume; the first push publishes price2 = index; the book matches ──
        r.next_block(T0 + 24);
        r.ok(GUARDIAN, &setMarketStatusCall { marketId: M72, status: NORMAL }.abi_encode());
        r.next_block(T0 + 30);
        let (e, _) = tick(r, M72, px(100), T0 + 30);
        assert_eq!((e.indexPrice, e.price2), (px(100), px(100)), "Q47: price2 = index");
        r.ok(LP1, &limit(M72, SELL, px(101), 1, 0));
        let logs = r.ok(T, &market(M72, BUY, 1));
        assert_eq!(rows::<I::Trade>(&logs).len(), 1, "the book matches again");

        // ── Block 8: M73 drained under the GLOBAL halt ──
        r.next_block(T0 + 33);
        r.ok(GUARDIAN, &setGlobalStatusCall { status: HALTED }.abi_encode());
        let input = cancel_market(M73);
        key_call(&mut keyed);
        let logs = r.ok(ADMIN, &input);
        assert_eq!(ret(r), (2, 0, true), "a global halt qualifies");
        assert_eq!(summary(&logs), (2, 0, true, ADMIN));
        r.ok(GUARDIAN, &setGlobalStatusCall { status: NORMAL }.abi_encode());
        r.refused(ADMIN, &input, "cancelMarketOrders: market is not halted");
        assert_eq!(keyed, KEY_CALLS, "the key calls the sweeps count on");
        r.checkpoint("end");
        rec
    }
}

// ── trigger_budget (V3) ────────────────────────────────────────────────────────────────────────

pub(in crate::tests) mod trigger_budget {
    use super::*;
    use crate::risk::{MAX_NOOP_FIRES_PER_UPDATE, MAX_TRIGGER_ACTIONS_PER_UPDATE};

    const KEEPER: Address = address!("00000000000000000000000000000000000000ee");
    /// Every long's counterparty, ISOLATED at 1x on both markets.
    const LP: Address = address!("7777777777777777777777777777777777777777");
    /// The placing-cap market: 35 real stops and 22 underwater longs.
    const M74: u64 = 74;
    /// The no-op-cap market: 65 no-op stops ahead of 5 real ones, one underwater long.
    const M75: u64 = 75;
    const PLACING: usize = MAX_TRIGGER_ACTIONS_PER_UPDATE as usize;
    const NOOP: usize = MAX_NOOP_FIRES_PER_UPDATE as usize;
    /// `risk::MAX_SWEEP_ACTIONS_PER_UPDATE` (private to `risk`; `risk::tests::algo::trigger_budget`
    /// pins it at 50 next to the two caps).
    const SWEEP: usize = 50;
    const STOPS_74: usize = PLACING + 5;
    const UNDERWATER_74: usize = SWEEP - PLACING + 2;
    const DUMMIES_75: usize = NOOP + 1;
    /// The real stops' trigger, $90.00; the dummies' one cent above it (walked first).
    const TRIGGER: u64 = px(90);
    /// The crash: $100 → $85 (an empty book, so the mark is the index).
    const CRASH: u64 = px(85);
    /// KEY calls ([`key_call`]): the two crash ticks and the two drains.
    pub(in crate::tests) const KEY_CALLS: u64 = 4;

    fn actor(tag: u8, k: usize) -> Address {
        let mut b = [tag; 20];
        b[19] = k as u8;
        Address::from(b)
    }

    /// A 1x long of 10 holding up to ten real stops (healthy at $85).
    fn stopper(k: usize) -> Address {
        actor(0xb7, k)
    }

    /// A 5x long of 1: at $85 its $5 of equity is under its $8.50 maintenance (10%), solvent.
    fn underwater(k: usize) -> Address {
        actor(0xd7, k)
    }

    /// An account with no position: its reduce-only stops fire as no-ops (reason 6).
    fn dummy(k: usize) -> Address {
        actor(0xa7, k)
    }

    fn stop(m: u64, trigger: u64) -> Vec<u8> {
        algo(m, SELL, STOP_MARKET, trigger, 0, 1, RO)
    }

    /// `who` ISOLATED at `lev` on `m`, long `qty` from LP's resting ask.
    fn long(r: &mut Recorder, who: Address, m: u64, lev: u64, qty: u64) {
        r.ok(who, &setMarginTypeCall { marketId: m, marginType: ISOLATED }.abi_encode());
        r.ok(who, &setLeverageCall { marketId: m, leverage: lev }.abi_encode());
        r.ok(who, &market(m, BUY, qty));
    }

    /// `drainDeferredWork(m)` by the keeper: `(moreRemaining, logs)`.
    fn drain(r: &mut Recorder, m: u64) -> (bool, Vec<Log>) {
        let logs = r.ok(KEEPER, &drainDeferredWorkCall { marketId: m }.abi_encode());
        (drainDeferredWorkCall::abi_decode_returns(&r.last_ret).unwrap(), logs)
    }

    /// `(placing fires, no-op fires, liquidations)` of one sweep's logs: a fire is no-op when its
    /// conditional is spent with reason 6 in the same call and no child order is placed for it.
    fn split(logs: &[Log]) -> (usize, usize, usize) {
        let fired: Vec<FixedBytes<32>> =
            rows::<I::AlgoOrderTriggered>(logs).into_iter().map(|e| e.algoId).collect();
        let spent: Vec<FixedBytes<32>> = rows::<I::AlgoOrderCancelled>(logs)
            .into_iter()
            .filter(|e| e.reason == 6)
            .map(|e| e.algoId)
            .collect();
        let children: Vec<FixedBytes<32>> =
            rows::<I::OrderPlaced>(logs).into_iter().map(|e| e.orderId).collect();
        let noop = fired.iter().filter(|id| spent.contains(id)).count();
        assert!(fired.iter().filter(|id| spent.contains(id)).all(|id| !children.contains(id)));
        let placing = fired.iter().filter(|id| children.contains(id)).count();
        assert_eq!(placing + noop, fired.len(), "every fire placed a child or was a no-op");
        (placing, noop, rows::<I::Liquidation>(logs).len())
    }

    pub(in crate::tests) fn scenario() -> Recorder {
        let mut rec = Recorder::new(T0, CHAIN_ID);
        let r = &mut rec;
        let stoppers_74: Vec<Address> = (0..STOPS_74.div_ceil(10)).map(stopper).collect();
        let stopper_75 = stopper(stoppers_74.len());
        let underwater_74: Vec<Address> = (0..UNDERWATER_74).map(underwater).collect();
        let underwater_75 = underwater(UNDERWATER_74);
        let dummies: Vec<Address> =
            (0..DUMMIES_75.div_ceil(crate::trading::algo::MAX_ALGO_ORDERS_PER_MARKET))
                .map(dummy)
                .collect();
        for (u, label) in [(ADMIN, "admin"), (ORACLE, "oracle"), (KEEPER, "keeper"), (LP, "lp")] {
            r.actor(u, label);
        }
        for (k, &u) in stoppers_74.iter().enumerate() {
            r.actor(u, &format!("m74_stopper{k}"));
        }
        for (k, &u) in underwater_74.iter().enumerate() {
            r.actor(u, &format!("m74_underwater{k}"));
        }
        r.actor(stopper_75, "m75_stopper");
        r.actor(underwater_75, "m75_underwater");
        for (k, &u) in dummies.iter().enumerate() {
            r.actor(u, &format!("m75_noop_dummy{k}"));
        }
        r.markets = vec![M74, M75];
        r.mint(LP, 10_000_000 * USD);
        let longs: Vec<Address> = stoppers_74
            .iter()
            .chain(&underwater_74)
            .chain([&stopper_75, &underwater_75])
            .copied()
            .collect();
        for &u in &longs {
            r.mint(u, 2_000 * USD);
        }
        let mut keyed = 0;

        // ── Block 1: roles, two 5x markets (10% maintenance), money in, the first ticks ──
        roles(r);
        for m in [M74, M75] {
            add_market(r, m, 5);
        }
        fund(r, LP, 10_000_000);
        for m in [M74, M75] {
            r.ok(LP, &setMarginTypeCall { marketId: m, marginType: ISOLATED }.abi_encode());
            r.ok(LP, &setLeverageCall { marketId: m, leverage: 1 }.abi_encode());
        }
        for &u in &longs {
            fund(r, u, 2_000);
        }
        for m in [M74, M75] {
            tick(r, m, px(100), T0);
        }
        r.checkpoint("setup: roles, M74 / M75 at $100 (5x, 10% maintenance), money in");

        // ── Block 2: the longs, against LP's asks (the book is empty again after) ──
        r.next_block(T0 + 3);
        let q74 = 10 * stoppers_74.len() as u64 + UNDERWATER_74 as u64;
        r.ok(LP, &limit(M74, SELL, px(100), q74, 0));
        for &u in &stoppers_74 {
            long(r, u, M74, 1, 10);
        }
        for &u in &underwater_74 {
            long(r, u, M74, 5, 1);
        }
        r.ok(LP, &limit(M75, SELL, px(100), 11, 0));
        long(r, stopper_75, M75, 1, 10);
        long(r, underwater_75, M75, 5, 1);

        // ── Block 3: the conditionals ──
        // M74: 35 real stops at $90, ten per stopper (the last holds five).
        r.next_block(T0 + 6);
        let mut placed = 0;
        for &u in &stoppers_74 {
            for _ in 0..(STOPS_74 - placed).min(10) {
                r.ok(u, &stop(M74, TRIGGER));
                placed += 1;
            }
        }
        // M75: 65 no-op stops one cent above the real ones (32 per account, the per-market cap),
        // then five real stops.
        let mut placed = 0;
        for &u in &dummies {
            let n = (DUMMIES_75 - placed).min(crate::trading::algo::MAX_ALGO_ORDERS_PER_MARKET);
            for _ in 0..n {
                r.ok(u, &stop(M75, TRIGGER + 1));
                placed += 1;
            }
        }
        for _ in 0..5 {
            r.ok(stopper_75, &stop(M75, TRIGGER));
        }
        r.checkpoint(
            "35 real stops and 22 underwater longs on M74; 65 no-op stops ahead of 5 real ones \
             and one underwater long on M75",
        );

        // ── Block 4: M74's crash — 30 placing fires, liquidations get the other 20 ──
        r.next_block(T0 + 15);
        key_call(&mut keyed);
        let (e, logs) = tick(r, M74, CRASH, T0 + 15);
        assert_eq!(e.markPrice, CRASH, "an empty book: the mark is the index");
        assert_eq!(split(&logs), (PLACING, 0, SWEEP - PLACING), "M74: 30 fires, 20 liquidated");
        r.checkpoint("M74's crash tick: 30 stops fired, 20 longs liquidated, the rest deferred");

        // ── Block 5: the drain — the 5 deferred stops and the 2 deferred liquidations ──
        r.next_block(T0 + 18);
        key_call(&mut keyed);
        let (more, logs) = drain(r, M74);
        assert_eq!(split(&logs), (STOPS_74 - PLACING, 0, UNDERWATER_74 - (SWEEP - PLACING)));
        assert!(!more, "M74 is clear");
        for &u in &underwater_74 {
            assert_eq!(r.view(&getPositionCall { user: u, marketId: M74 }).amount, 0);
        }
        // No checkpoint here: 35 actors on two markets make one ~600 KB, and the next one, after
        // M75's tick, already holds M74 drained.

        // ── Block 6: M75's crash — 64 no-op fires on their own cap, no real stop, 1 liquidation ──
        r.next_block(T0 + 30);
        key_call(&mut keyed);
        let (e, logs) = tick(r, M75, CRASH, T0 + 30);
        assert_eq!(e.markPrice, CRASH);
        assert_eq!(split(&logs), (0, NOOP, 1), "M75 tick: 64 no-ops, the long liquidated on 50");
        r.checkpoint("M75's crash tick: 64 no-op fires, the walk deferred, the long liquidated");

        // ── Block 7: the drain — the 65th no-op and the 5 real stops ──
        r.next_block(T0 + 33);
        key_call(&mut keyed);
        let (more, logs) = drain(r, M75);
        assert_eq!(split(&logs), (5, DUMMIES_75 - NOOP, 0));
        assert!(!more, "M75 is clear");
        for &u in dummies.iter().chain([&stopper_75]) {
            assert_eq!(open_algos(r, u, M75), 0, "{u}");
        }
        assert_eq!(keyed, KEY_CALLS, "the key calls the sweeps count on");
        r.checkpoint("end");
        rec
    }
}
