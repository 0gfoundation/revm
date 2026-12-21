//! (j) **Same-second blocks** — several blocks per `block.timestamp` second, as 0G seals them
//! (val0 seals 2-5 a second, the gravity chain more); the one scenario that opts into them
//! ([`Recorder::allow_same_second`]). Six markets (ids 60-65, 0 / 2 decimals, $100 marks), one
//! scene each, interleaved on one clock:
//!
//! * SIG (60) — Q's API key, relayed by X: a burst of signed calls in the seen-signature bucket of
//!   second 3615 (sig ts 3615-3629), across many same-second blocks. An identical payload resent in
//!   a later block of its second is `duplicate signature`; the same order with another
//!   clientOrderId (another amount, the next second) is accepted (TS-3); recvWindow 0 is valid in
//!   every block of its own second and expired in the next; every signed selector; a signed
//!   conditional refused on the HALTED market is spent (TS-3b); the markers fill five pages of the
//!   seen log (TS-1). One signed pair in each later clock bucket (242-246) runs the GC while the
//!   burst is still live, and byte-identical resends at the last valid second of the oldest and the
//!   youngest burst signatures are still duplicates; a resend whose marker is held but whose recv
//!   window has passed is `timestamp expired` (recvWindow before the duplicate check). From bucket
//!   247 on, signed pairs collect the burst — several calls over several same-second blocks — and
//!   the collection's own markers and the later buckets' survive it.
//! * MID (61) — the mid sampler (SS-1, not changed): three best-quote changes in three blocks of
//!   second 3601; only the first is sampled, and price2 at window 3645 carries it.
//! * FUND (62) — the 3660 funding boundary crossed by five blocks of one second (a touch before the
//!   rollover settles nothing, after it settles once; a stale re-tick settles nothing more), and an
//!   early rollover: window 3720 published by a block of second 3700.
//! * ALGO (63) — a stop and two trailing stops activated in two blocks of second 3645 (one tag:
//!   FIFO), fired by a tick in a third; an immediate-trigger refusal and two stale re-ticks; then a
//!   trailing stop whose peak a SECOND accepted window of that block-second moves, a second one
//!   activated at that window, and both fired by a third window, all in later blocks of 3645.
//! * LIQ (64) — L1 liquidated by the tick of window 3645 in block-second 3650, L2 spared by a stale
//!   re-tick of the same window, then liquidated by window 3660 — all three blocks in second 3650.
//! * SIDE (65) — `updateMarket` 15 -> 10 s between two pushes of the same raw stamp in second 3620:
//!   stale under 15, accepted under 10, and every later push lands its slot on the absolute grid
//!   (SIDE-1); the epoch settles at 3660 over its six slots.
use super::*;
use crate::account::signing::{put, write_signed_header};
use crate::storage::seen_log::{load_meta, SEEN_GC_ENTRIES_PER_CALL, SEEN_LOG_PAGE_CAP};
use crate::storage::{SEEN_BUCKET_WIDTH_SECS as W, SEEN_RETENTION_BUCKETS as R};
use primitives::keccak256;

const CHAIN_ID: u64 = 1;
const ADMIN: Address = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
const ORACLE: Address = address!("0000000000000000000000000000000000000c1e");
const LP: Address = address!("7777777777777777777777777777777777777777");
const Q: Address = address!("6000000000000000000000000000000000000060");
const X: Address = address!("6100000000000000000000000000000000000061");
const F1: Address = address!("6200000000000000000000000000000000000001");
const F2: Address = address!("6200000000000000000000000000000000000002");
const S: Address = address!("6300000000000000000000000000000000000063");
const L1: Address = address!("6400000000000000000000000000000000000001");
const L2: Address = address!("6400000000000000000000000000000000000002");
const SIG: u64 = 60;
const MID: u64 = 61;
const FUND: u64 = 62;
const ALGO: u64 = 63;
const LIQ: u64 = 64;
const SIDE: u64 = 65;
const MARKETS: [u64; 6] = [SIG, MID, FUND, ALGO, LIQ, SIDE];
const USD: u64 = 1_000_000;
const BUY: u8 = 0;
const SELL: u8 = 1;
const GTC: u8 = 0;
const POST_ONLY: u8 = 3;
const RO: u8 = 0b01;
const ISOLATED: u8 = 1;
const CROSSED: u8 = 0;
const STOP_MARKET: u8 = 1;
const TRAILING: u8 = 4;
const T0: u64 = 3_600;
const RECV: u64 = 60;
/// The bucket-241 burst's size: past four seen-log pages (TS-1: `SEEN_LOG_PAGE_CAP` entries a
/// page).
const BURST: usize = 4 * SEEN_LOG_PAGE_CAP + 1;
/// Calls the scenario marks as KEY calls ([`key_call`]), which a fault sweep sweeps whatever its
/// stride: the two liquidation ticks, the two trigger-fire ticks, the first collecting signed call.
pub(in crate::tests) const KEY_CALLS: u64 = 5;

const DUP_PLACE: &str = "placeOrderSigned: duplicate signature (already submitted)";
const DUP_CANCEL: &str = "cancelOrderSigned: duplicate signature (already submitted)";
const EXPIRED: &str = "placeOrderSigned: timestamp expired (outside recvWindow)";

const fn px(dollars: u64) -> u64 {
    dollars * 100
}

fn limit(m: u64, side: u8, price: u64, qty: u64, tif: u8, flags: u8) -> Vec<u8> {
    placeOrderCall {
        marketId: m,
        side,
        price,
        quantity: qty,
        orderType: 0,
        tif,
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
        tif: GTC,
        clientOrderId: FixedBytes::default(),
        flags: 0,
    }
    .abi_encode()
}

fn algo(m: u64, side: u8, kind: u8, trigger: u64, price: u64, qty: u64) -> Vec<u8> {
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
        flags: RO,
    }
    .abi_encode()
}

/// `updateMarket` with every parameter as `addMarket` set it below, except the interval.
fn update_market(m: u64, interval: u64) -> Vec<u8> {
    let funded = m == FUND || m == SIDE;
    updateMarketCall {
        marketId: m,
        tickSize: 1,
        stepSize: 1,
        minQuantity: 1,
        maxQuantity: 1_000_000,
        maxPrice: 100_000_000,
        priceUpdateInterval: interval,
        fundingInterval: if funded { 60 } else { 0 },
        interestRate: if m == FUND { 100 } else { 0 },
        liquidationFeeRateBps: if m == LIQ { 5_000 } else { 0 },
        priceBandBps: crate::math::MAX_PRICE_BAND_BPS,
    }
    .abi_encode()
}

/// `setMarketStatus(m, status)` — the halt and the resume of the TS-3b scene.
fn set_market_status(m: u64, status: u8) -> Vec<u8> {
    I::setMarketStatusCall { marketId: m, status }.abi_encode()
}

fn rows<E: SolEvent>(logs: &[Log]) -> Vec<E> {
    logs.iter()
        .filter(|l| l.data.topics()[0] == E::SIGNATURE_HASH)
        .map(|l| E::decode_raw_log(l.data.topics(), &l.data.data).unwrap())
        .collect()
}

/// Marks the next call a KEY call: a fault sweep sweeps it whatever its stride (amendment T3). A
/// no-op without the `fault-inject` feature.
fn key_call(marked: &mut u64) {
    *marked += 1;
    #[cfg(feature = "fault-inject")]
    crate::tests::fault_sweep::sweep_next_call();
}

/// The oracle pushes `index` on `m` with the RAW stamp `ts` (≤ block + 60): an accepted window.
fn tick(r: &mut Recorder, m: u64, index: u64, ts: u64) -> Vec<Log> {
    let u = updateIndexPriceCall { marketId: m, indexPrice: index, timestamp: ts };
    let logs = r.ok(ORACLE, &u.abi_encode());
    assert_eq!(rows::<I::MarkPriceUpdated>(&logs).len(), 1, "m{m} @{ts}: an accepted window");
    logs
}

/// The same push into a window already published: Ok, nothing written, no event.
fn stale(r: &mut Recorder, m: u64, index: u64, ts: u64) {
    let u = updateIndexPriceCall { marketId: m, indexPrice: index, timestamp: ts };
    let logs = r.ok(ORACLE, &u.abi_encode());
    assert!(logs.is_empty(), "m{m} @{ts}: a stale window is a silent no-op");
}

/// SIDE-1: after an accepted push on SIDE the accumulator's newest slot IS that push's window,
/// carrying that push's premium index — the endpoint landed (before SIDE-1 the slot grid froze
/// after 15 -> 10 and no later push landed). Returns `(window, PI)`.
fn landed(r: &mut Recorder, logs: &[Log]) -> (u64, i128) {
    let e = &rows::<I::MarkPriceUpdated>(logs)[0];
    let pi = (i128::from(e.markPrice) - i128::from(e.indexPrice)) * 1_000_000
        / i128::from(e.indexPrice);
    let acc = r.probe(|h| crate::storage::load_premium_accumulator(h, SIDE).unwrap());
    assert_eq!((acc.last_sample_ts, acc.last_pi), (e.priceWindowTs, pi), "SIDE-1: the slot landed");
    (e.priceWindowTs, pi)
}

fn amount(r: &mut Recorder, u: Address, m: u64) -> i64 {
    r.view(&getPositionCall { user: u, marketId: m }).amount
}

fn client(n: u64) -> [u8; 16] {
    let mut c = [0u8; 16];
    c[8..].copy_from_slice(&n.to_be_bytes());
    c
}

/// One signed call: its calldata and `keccak256(signature)` (the seen marker's key, and the
/// order / algo id where the selector derives one).
#[derive(Clone)]
struct Signed {
    input: Vec<u8>,
    hash: Id,
}

/// Q's API key (key id 0): the message layouts of every `*Signed` selector.
struct Key {
    sk: SigningKey,
}

impl Key {
    fn sign(&self, msg: &[u8]) -> (Bytes, Id) {
        let sig = self.sk.sign(msg).to_bytes();
        (sig.to_vec().into(), keccak256(sig).0)
    }

    /// A BUY of 1 on SIG.
    fn order(&self, price: u64, tif: u8, c: u64, ts: u64, recv: u64) -> Signed {
        let mut msg = [0u8; 105];
        let mut k = write_signed_header(&mut msg, b"perpdex_v1_order", CHAIN_ID);
        k = put(&mut msg, k, Q.as_slice());
        k = put(&mut msg, k, &SIG.to_be_bytes());
        k = put(&mut msg, k, &[BUY]);
        k = put(&mut msg, k, &price.to_be_bytes());
        k = put(&mut msg, k, &1u64.to_be_bytes());
        k = put(&mut msg, k, &[0, tif]);
        k = put(&mut msg, k, &client(c));
        k = put(&mut msg, k, &ts.to_be_bytes());
        k = put(&mut msg, k, &recv.to_be_bytes());
        k = put(&mut msg, k, &[0, 0]);
        assert_eq!(k, msg.len());
        let (signature, hash) = self.sign(&msg);
        let input = placeOrderSignedCall {
            account: Q,
            marketId: SIG,
            side: BUY,
            price,
            quantity: 1,
            orderType: 0,
            tif,
            clientOrderId: FixedBytes(client(c)),
            timestamp: ts,
            recvWindow: recv,
            keyId: 0,
            signature,
            flags: 0,
        }
        .abi_encode();
        Signed { input, hash }
    }

    fn cancel(&self, id: Id, ts: u64) -> Signed {
        let mut msg = [0u8; 102];
        let mut k = write_signed_header(&mut msg, b"perpdex_v1_cancel", CHAIN_ID);
        k = put(&mut msg, k, Q.as_slice());
        k = put(&mut msg, k, &id);
        k = put(&mut msg, k, &SIG.to_be_bytes());
        k = put(&mut msg, k, &ts.to_be_bytes());
        k = put(&mut msg, k, &RECV.to_be_bytes());
        k = put(&mut msg, k, &[0]);
        assert_eq!(k, msg.len());
        let (signature, hash) = self.sign(&msg);
        let input = cancelOrderSignedCall {
            account: Q,
            orderId: id.into(),
            marketId: SIG,
            timestamp: ts,
            recvWindow: RECV,
            keyId: 0,
            signature,
        }
        .abi_encode();
        Signed { input, hash }
    }

    fn leverage(&self, m: u64, lev: u64, ts: u64) -> Signed {
        let mut msg = [0u8; 80];
        let mut k = write_signed_header(&mut msg, b"perpdex_v1_leverage", CHAIN_ID);
        k = put(&mut msg, k, Q.as_slice());
        k = put(&mut msg, k, &m.to_be_bytes());
        k = put(&mut msg, k, &lev.to_be_bytes());
        k = put(&mut msg, k, &ts.to_be_bytes());
        k = put(&mut msg, k, &RECV.to_be_bytes());
        k = put(&mut msg, k, &[0]);
        assert_eq!(k, msg.len());
        let (signature, hash) = self.sign(&msg);
        let input = setLeverageSignedCall {
            account: Q,
            marketId: m,
            leverage: lev,
            timestamp: ts,
            recvWindow: RECV,
            keyId: 0,
            signature,
        }
        .abi_encode();
        Signed { input, hash }
    }

    fn margin_type(&self, m: u64, t: u8, ts: u64) -> Signed {
        let mut msg = [0u8; 75];
        let mut k = write_signed_header(&mut msg, b"perpdex_v1_margintype", CHAIN_ID);
        k = put(&mut msg, k, Q.as_slice());
        k = put(&mut msg, k, &m.to_be_bytes());
        k = put(&mut msg, k, &[t]);
        k = put(&mut msg, k, &ts.to_be_bytes());
        k = put(&mut msg, k, &RECV.to_be_bytes());
        k = put(&mut msg, k, &[0]);
        assert_eq!(k, msg.len());
        let (signature, hash) = self.sign(&msg);
        let input = I::setMarginTypeSignedCall {
            account: Q,
            marketId: m,
            marginType: t,
            timestamp: ts,
            recvWindow: RECV,
            keyId: 0,
            signature,
        }
        .abi_encode();
        Signed { input, hash }
    }

    fn transfer(&self, to_perp: bool, amount: u64, ts: u64) -> Signed {
        let prefix: &[u8] = if to_perp { b"perpdex_v1_xfer_to" } else { b"perpdex_v1_xfer_from" };
        let mut msg = vec![0u8; prefix.len() + 8 + 20 + 8 + 8 + 8 + 1];
        let mut k = write_signed_header(&mut msg, prefix, CHAIN_ID);
        k = put(&mut msg, k, Q.as_slice());
        k = put(&mut msg, k, &amount.to_be_bytes());
        k = put(&mut msg, k, &ts.to_be_bytes());
        k = put(&mut msg, k, &RECV.to_be_bytes());
        k = put(&mut msg, k, &[0]);
        assert_eq!(k, msg.len());
        let (signature, hash) = self.sign(&msg);
        let input = if to_perp {
            I::transferToPerpSignedCall {
                account: Q,
                amount,
                timestamp: ts,
                recvWindow: RECV,
                keyId: 0,
                signature,
            }
            .abi_encode()
        } else {
            I::transferFromPerpSignedCall {
                account: Q,
                amount,
                timestamp: ts,
                recvWindow: RECV,
                keyId: 0,
                signature,
            }
            .abi_encode()
        };
        Signed { input, hash }
    }

    /// A reduce-only SELL STOP_MARKET of 1 on SIG at `trigger`, `clientAlgoId` `c`.
    fn stop(&self, trigger: u64, c: u64, ts: u64) -> Signed {
        let mut msg = [0u8; 114];
        let mut k = write_signed_header(&mut msg, b"perpdex_v1_algo", CHAIN_ID);
        k = put(&mut msg, k, Q.as_slice());
        k = put(&mut msg, k, &[0]);
        k = put(&mut msg, k, &SIG.to_be_bytes());
        k = put(&mut msg, k, &[SELL, STOP_MARKET]);
        k = put(&mut msg, k, &trigger.to_be_bytes());
        k = put(&mut msg, k, &0u64.to_be_bytes());
        k = put(&mut msg, k, &1u64.to_be_bytes());
        k = put(&mut msg, k, &[0, 0]);
        k = put(&mut msg, k, &client(c));
        k = put(&mut msg, k, &[RO]);
        k = put(&mut msg, k, &ts.to_be_bytes());
        k = put(&mut msg, k, &RECV.to_be_bytes());
        k = put(&mut msg, k, &[0]);
        assert_eq!(k, msg.len());
        let (signature, hash) = self.sign(&msg);
        let input = I::placeAlgoOrderSignedCall {
            account: Q,
            algoType: 0,
            marketId: SIG,
            side: SELL,
            orderType: STOP_MARKET,
            triggerPrice: trigger,
            price: 0,
            quantity: 1,
            tif: 0,
            workingType: 0,
            clientAlgoId: FixedBytes(client(c)),
            flags: RO,
            timestamp: ts,
            recvWindow: RECV,
            keyId: 0,
            signature,
        }
        .abi_encode();
        Signed { input, hash }
    }

    fn cancel_algo(&self, id: Id, ts: u64) -> Signed {
        let mut msg = [0u8; 106];
        let mut k = write_signed_header(&mut msg, b"perpdex_v1_algocancel", CHAIN_ID);
        k = put(&mut msg, k, Q.as_slice());
        k = put(&mut msg, k, &id);
        k = put(&mut msg, k, &SIG.to_be_bytes());
        k = put(&mut msg, k, &ts.to_be_bytes());
        k = put(&mut msg, k, &RECV.to_be_bytes());
        k = put(&mut msg, k, &[0]);
        assert_eq!(k, msg.len());
        let (signature, hash) = self.sign(&msg);
        let input = I::cancelAlgoOrderSignedCall {
            account: Q,
            algoId: FixedBytes(id),
            marketId: SIG,
            timestamp: ts,
            recvWindow: RECV,
            keyId: 0,
            signature,
        }
        .abi_encode();
        Signed { input, hash }
    }

    /// PostOnly bids of 1 on SIG at `prices`, one clientOrderId each; the item ids.
    fn batch_place(&self, prices: &[(u64, u64)], ts: u64) -> (Signed, Vec<Id>) {
        let items: Vec<PlaceItem> = prices
            .iter()
            .map(|&(price, c)| PlaceItem {
                marketId: SIG,
                side: BUY,
                price,
                quantity: 1,
                orderType: 0,
                tif: POST_ONLY,
                clientOrderId: FixedBytes(client(c)),
                flags: 0,
            })
            .collect();
        let msg = crate::trading::batch_place_message(CHAIN_ID, Q, 0, ts, RECV, &items);
        let sig = self.sk.sign(&msg).to_bytes();
        let ids = (0..items.len() as u32)
            .map(|k| {
                let mut buf = [0u8; 68];
                buf[..64].copy_from_slice(&sig);
                buf[64..].copy_from_slice(&k.to_be_bytes());
                keccak256(buf).0
            })
            .collect();
        let input = I::batchPlaceOrdersSignedCall {
            account: Q,
            keyId: 0,
            timestamp: ts,
            recvWindow: RECV,
            orders: items,
            signature: sig.to_vec().into(),
        }
        .abi_encode();
        (Signed { input, hash: keccak256(sig).0 }, ids)
    }

    fn batch_cancel(&self, ids: &[Id], ts: u64) -> Signed {
        let ids: Vec<FixedBytes<32>> = ids.iter().map(|i| FixedBytes(*i)).collect();
        let msg = crate::trading::batch_cancel_message(CHAIN_ID, Q, 0, ts, RECV, &ids);
        let (signature, hash) = self.sign(&msg);
        let input = I::batchCancelOrdersSignedCall {
            account: Q,
            keyId: 0,
            timestamp: ts,
            recvWindow: RECV,
            orderIds: ids,
            signature,
        }
        .abi_encode();
        Signed { input, hash }
    }

    /// A PostOnly bid at 90 (it rests) and its cancel, both signed at `ts`: one signed PAIR.
    fn pair(&self, r: &mut Recorder, c: u64, ts: u64) -> [Signed; 2] {
        let o = self.order(px(90), POST_ONLY, c, ts, RECV);
        r.ok(X, &o.input);
        let x = self.cancel(o.hash, ts);
        r.ok(X, &x.input);
        [o, x]
    }
}

/// How many of `hashes` the seen set holds, read on a probe of the host.
fn seen(r: &mut Recorder, hashes: &[Id]) -> usize {
    r.probe(|h| hashes.iter().filter(|s| crate::storage::is_signature_seen(h, s).unwrap()).count())
}

fn hashes(signed: &[Signed]) -> Vec<Id> {
    signed.iter().map(|s| s.hash).collect()
}

pub(super) fn scenario() -> Recorder {
    let mut rec = Recorder::new(T0, CHAIN_ID);
    rec.allow_same_second();
    let r = &mut rec;
    let mut keyed = 0u64;
    for (u, label) in [
        (ADMIN, "admin"),
        (ORACLE, "oracle"),
        (LP, "lp"),
        (Q, "q_api_key"),
        (X, "x_mid_quoter_relayer"),
        (F1, "f1_funding_long"),
        (F2, "f2_funding_short"),
        (S, "s_conditionals"),
        (L1, "l1_isolated_10x"),
        (L2, "l2_isolated_5x"),
    ] {
        r.actor(u, label);
    }
    r.markets = MARKETS.to_vec();
    r.mint(ADMIN, 2_000_000 * USD);
    r.mint(LP, 10_000_000 * USD);
    for u in [Q, X, F1, F2, S, L1, L2] {
        r.mint(u, 10_000 * USD);
    }
    let key = Key { sk: SigningKey::from_bytes(&[0x60; 32]) };

    // ── Block 1 (3600): roles, the six markets, money in, the key, the first ticks ──
    r.ok(ADMIN, &initAdminCall { admin: ADMIN }.abi_encode());
    r.init_vault(ADMIN);
    r.ok(ADMIN, &setOracleAddressCall { oracle: ORACLE }.abi_encode());
    for m in MARKETS {
        let funded = m == FUND || m == SIDE;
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
            fundingInterval: if funded { 60 } else { 0 },
            interestRate: if m == FUND { 100 } else { 0 },
            // LIQ charges the testnet clearance fee: half of what a close leaves (O17, Q36).
            liquidationFeeRateBps: if m == LIQ { 5_000 } else { 0 },
            initialMarkPrice: px(100),
            priceBandBps: crate::math::MAX_PRICE_BAND_BPS,
        };
        r.ok(ADMIN, &add.abi_encode());
        let tiers = setMarginTiersCall {
            marketId: m,
            lowerBounds: vec![0],
            maxLeverages: vec![20],
            maintMarginRatesPpm: vec![0],
            notionalCap: 0,
        };
        r.ok(ADMIN, &tiers.abi_encode());
    }
    r.deposit(ADMIN, 1_000_000 * USD);
    r.ok(ADMIN, &transferToPerpCall { amount: 500_000 * USD }.abi_encode());
    r.ok(ADMIN, &depositInsuranceFundCall { amount: 100_000 * USD }.abi_encode());
    r.deposit(LP, 5_000_000 * USD);
    r.ok(LP, &transferToPerpCall { amount: 5_000_000 * USD }.abi_encode());
    for u in [Q, X, F1, F2, S, L1, L2] {
        r.deposit(u, 10_000 * USD);
        r.ok(u, &transferToPerpCall { amount: 5_000 * USD }.abi_encode());
    }
    // The first ticks, before the leverage below: a never-pushed market's price is stale, and
    // a leverage raise there is refused (v46 C, Q44).
    let mut side_slots: Vec<(u64, i128)> = Vec::new();
    for m in MARKETS {
        let logs = tick(r, m, px(100), T0);
        if m == SIDE {
            side_slots.push(landed(r, &logs));
        }
    }
    for m in MARKETS {
        r.ok(LP, &setMarginTypeCall { marketId: m, marginType: ISOLATED }.abi_encode());
    }
    for (u, m, lev) in
        [(F1, FUND, 5), (F2, FUND, 5), (F1, SIDE, 5), (S, ALGO, 5), (L1, LIQ, 10), (L2, LIQ, 5)]
    {
        r.ok(u, &setMarginTypeCall { marketId: m, marginType: ISOLATED }.abi_encode());
        r.ok(u, &setLeverageCall { marketId: m, leverage: lev }.abi_encode());
    }
    let reg = registerApiKeyCall {
        keyId: 0,
        pubkey: FixedBytes(key.sk.verifying_key().to_bytes()),
        expiry: 0,
    };
    r.ok(Q, &reg.abi_encode());
    r.checkpoint(
        "setup: roles, six markets at $100 (SIG 60, MID 61, FUND 62, ALGO 63, LIQ 64, SIDE 65), \
         money in, Q's API key, margin types, leverage, the first ticks",
    );

    // ── Block 2 — the SAME second (3600), right after the checkpoint: positions and quotes ──
    r.ok(F2, &limit(FUND, SELL, px(100), 10, GTC, 0));
    r.ok(F1, &market(FUND, BUY, 10));
    r.ok(LP, &limit(FUND, BUY, px(99), 5, GTC, 0));
    r.ok(LP, &limit(ALGO, SELL, px(100), 40, GTC, 0));
    r.ok(S, &market(ALGO, BUY, 40));
    r.ok(LP, &limit(ALGO, BUY, px(95), 40, GTC, 0));
    r.ok(LP, &limit(LIQ, SELL, px(100), 20, GTC, 0));
    r.ok(L1, &market(LIQ, BUY, 10));
    r.ok(L2, &market(LIQ, BUY, 10));
    r.ok(LP, &limit(LIQ, BUY, px(89), 10, GTC, 0));
    r.ok(LP, &limit(LIQ, BUY, px(79), 10, GTC, 0));
    r.ok(LP, &limit(SIDE, SELL, 10_030, 1, GTC, 0));
    r.ok(F1, &market(SIDE, BUY, 1));
    r.ok(LP, &limit(SIDE, BUY, 10_020, 5, GTC, 0));
    r.ok(LP, &limit(SIDE, SELL, 10_040, 5, GTC, 0));
    r.ok(LP, &limit(SIG, BUY, px(99), 100, GTC, 0));
    r.ok(LP, &limit(SIG, SELL, px(101), 100, GTC, 0));
    r.ok(Q, &market(SIG, BUY, 1));
    r.ok(X, &limit(MID, SELL, px(101), 1, GTC, 0));
    assert_eq!(r.blocks.last().map(|b| b.timestamp), Some(T0), "block 1 ended at 3600");

    // ── 3601, three blocks: the mid sampler samples the FIRST best-quote change of a second ──
    let basis = |r: &mut Recorder| {
        let w = r.probe(|h| crate::storage::load_price_basis_window(h, MID).unwrap());
        (w.last_sample_ts, w.last_mid_price)
    };
    r.next_block(T0 + 1);
    r.ok(X, &limit(MID, BUY, 9_950, 1, GTC, 0)); // mid (9_950 + 10_100) / 2 = 10_025: sampled
    assert_eq!(basis(r), (T0 + 1, 10_025));
    r.next_block(T0 + 1);
    r.ok(X, &limit(MID, BUY, 10_000, 1, GTC, 0)); // mid 10_050: dropped (same second)
    r.next_block(T0 + 1);
    r.ok(X, &limit(MID, SELL, 10_040, 1, GTC, 0)); // mid 10_020, the second's last: dropped
    assert_eq!(basis(r), (T0 + 1, 10_025), "SS-1: the second's FIRST change is its sample");

    // ── Second 3615 (bucket 241): ticks, then the signed burst ──
    let mut b241: Vec<Id> = Vec::new();
    r.next_block(T0 + 15);
    for m in [SIG, MID, FUND, ALGO, LIQ] {
        tick(r, m, px(100), T0 + 15);
    }
    let l = tick(r, SIDE, 10_005, T0 + 15);
    side_slots.push(landed(r, &l));
    let k1 = key.order(px(98), POST_ONLY, 1, T0 + 15, RECV);
    r.ok(X, &k1.input); // a relayer sends it
    b241.push(k1.hash);
    r.next_block(T0 + 15);
    r.refused(X, &k1.input, DUP_PLACE);
    let k2 = key.order(px(98), POST_ONLY, 2, T0 + 15, RECV);
    r.ok(X, &k2.input); // the same order, another clientOrderId: another signature
    b241.push(k2.hash);
    r.next_block(T0 + 15);
    let c1 = key.cancel(k1.hash, T0 + 15);
    r.ok(X, &c1.input);
    b241.push(c1.hash);
    r.refused(X, &c1.input, DUP_CANCEL);
    let c2 = key.cancel(k2.hash, T0 + 15);
    r.ok(X, &c2.input);
    b241.push(c2.hash);

    // recvWindow 0: valid in every block of its own second, expired in the next.
    r.next_block(T0 + 16);
    let k3 = key.order(px(98), POST_ONLY, 3, T0 + 16, 0);
    r.ok(X, &k3.input);
    b241.push(k3.hash);
    // A cancel of an order already gone: refused AFTER the burn — the marker stays.
    let gone = key.cancel(k1.hash, T0 + 16);
    r.refused(X, &gone.input, "cancelOrder: order not found");
    b241.push(gone.hash);
    r.next_block(T0 + 16);
    let k4 = key.order(px(98), POST_ONLY, 4, T0 + 16, 0);
    r.ok(X, &k4.input);
    b241.push(k4.hash);
    r.refused(X, &gone.input, DUP_CANCEL);
    r.next_block(T0 + 17);
    let k5 = key.order(px(98), POST_ONLY, 5, T0 + 16, 0);
    r.refused(X, &k5.input, EXPIRED);
    let k6 = key.order(px(98), POST_ONLY, 6, T0 + 22, RECV); // 5 s ahead: inside the skew
    r.ok(X, &k6.input);
    b241.push(k6.hash);
    let k7 = key.order(px(98), POST_ONLY, 7, T0 + 23, RECV); // 6 s ahead
    r.refused(X, &k7.input, "placeOrderSigned: timestamp is in the future");
    let bc = key.batch_cancel(&[k3.hash, k4.hash, k6.hash], T0 + 17);
    r.ok(X, &bc.input);
    b241.push(bc.hash);
    r.next_block(T0 + 17);
    r.refused(X, &bc.input, "batchCancelOrdersSigned: duplicate signature (already submitted)");

    // Transfers: no client id — the same request in the same second is the same signature.
    r.next_block(T0 + 18);
    let t1 = key.transfer(true, USD, T0 + 18);
    r.ok(X, &t1.input);
    b241.push(t1.hash);
    r.next_block(T0 + 18);
    r.refused(X, &t1.input, "transferToPerpSigned: duplicate signature (already submitted)");
    let t2 = key.transfer(true, USD + 1, T0 + 18); // vary the amount
    r.ok(X, &t2.input);
    b241.push(t2.hash);
    r.next_block(T0 + 19);
    let t3 = key.transfer(true, USD, T0 + 19); // or wait for the next second
    r.ok(X, &t3.input);
    b241.push(t3.hash);
    let t4 = key.transfer(false, USD / 2, T0 + 19);
    r.ok(X, &t4.input);
    b241.push(t4.hash);
    r.next_block(T0 + 19);
    r.refused(X, &t4.input, "transferFromPerpSigned: duplicate signature (already submitted)");

    // ── Second 3620: SIDE's interval change between two pushes of ONE raw stamp; leverage ──
    r.next_block(T0 + 20);
    stale(r, SIDE, 9_995, T0 + 20); // floor(3620 / 15) * 15 = 3615: already published
    let l10 = key.leverage(SIG, 10, T0 + 20);
    r.ok(X, &l10.input);
    b241.push(l10.hash);
    let l3 = key.leverage(SIG, 3, T0 + 20);
    r.ok(X, &l3.input);
    b241.push(l3.hash);
    r.next_block(T0 + 20);
    r.ok(ADMIN, &update_market(SIDE, 10));
    r.refused(X, &l10.input, "setLeverageSigned: duplicate signature (already submitted)");
    r.next_block(T0 + 20);
    let l = tick(r, SIDE, 9_995, T0 + 20); // floor(3620 / 10) * 10 = 3620: a new window
    side_slots.push(landed(r, &l));
    r.next_block(T0 + 21);
    let l10b = key.leverage(SIG, 10, T0 + 21);
    r.ok(X, &l10b.input);
    b241.push(l10b.hash);
    let iso = key.margin_type(MID, ISOLATED, T0 + 21);
    r.ok(X, &iso.input);
    b241.push(iso.hash);
    r.next_block(T0 + 21);
    r.refused(X, &iso.input, "setMarginTypeSigned: duplicate signature (already submitted)");
    let cross = key.margin_type(MID, CROSSED, T0 + 21);
    r.ok(X, &cross.input);
    b241.push(cross.hash);

    // ── 3622: TS-3b — a signed conditional refused on the HALTED market is spent; then the
    // conditional orders; 3623: batches ──
    r.next_block(T0 + 22);
    r.ok(ADMIN, &set_market_status(SIG, crate::types::TRADING_STATUS_HALTED));
    let a0 = key.stop(px(95), 9, T0 + 22);
    r.refused(X, &a0.input, "placeAlgoOrderSigned: market halted");
    assert_eq!(seen(r, &[a0.hash]), 1, "TS-3b: the refusal spent the signature");
    b241.push(a0.hash);
    r.next_block(T0 + 22);
    r.ok(ADMIN, &set_market_status(SIG, crate::types::TRADING_STATUS_NORMAL));
    let dup_algo = "placeAlgoOrderSigned: duplicate signature (already submitted)";
    r.refused(X, &a0.input, dup_algo); // resumed: still spent
    let a1 = key.stop(px(95), 1, T0 + 22);
    r.ok(X, &a1.input);
    b241.push(a1.hash);
    r.next_block(T0 + 22);
    r.refused(X, &a1.input, dup_algo);
    let a2 = key.stop(px(95), 2, T0 + 22); // another clientAlgoId
    r.ok(X, &a2.input);
    b241.push(a2.hash);
    let ca1 = key.cancel_algo(a1.hash, T0 + 22);
    r.ok(X, &ca1.input);
    b241.push(ca1.hash);
    r.next_block(T0 + 22);
    r.refused(X, &ca1.input, "cancelAlgoOrderSigned: duplicate signature (already submitted)");
    let ca2 = key.cancel_algo(a2.hash, T0 + 22);
    r.ok(X, &ca2.input);
    b241.push(ca2.hash);
    r.next_block(T0 + 23);
    let (bp1, ids1) = key.batch_place(&[(px(97), 10), (px(96), 11)], T0 + 23);
    r.ok(X, &bp1.input);
    b241.push(bp1.hash);
    r.next_block(T0 + 23);
    r.refused(X, &bp1.input, "batchPlaceOrdersSigned: duplicate signature (already submitted)");
    let (bp2, ids2) = key.batch_place(&[(px(97), 10), (px(96), 12)], T0 + 23); // one item's id
    r.ok(X, &bp2.input);
    b241.push(bp2.hash);
    let all: Vec<Id> = ids1.iter().chain(ids2.iter()).copied().collect();
    let bc2 = key.batch_cancel(&all, T0 + 23);
    r.ok(X, &bc2.input);
    b241.push(bc2.hash);

    // ── 3624-3629: the rest of the burst, three blocks a second, three pairs a block ──
    let mut c = 100u64;
    let mut youngest: Vec<Signed> = Vec::new();
    'burst: for s in 24..30u64 {
        for _ in 0..3 {
            r.next_block(T0 + s);
            for _ in 0..3 {
                if b241.len() >= BURST {
                    break 'burst;
                }
                let p = key.pair(r, c, T0 + s);
                c += 1;
                b241.extend(hashes(&p));
                youngest = p.to_vec();
            }
        }
    }
    assert!(b241.len() >= BURST, "the burst fell short: {} markers", b241.len());
    let burst_end = r.h.now;
    assert_eq!(burst_end, T0 + 29, "the burst ends in the bucket's last second");

    // ── 3630 (bucket 242): the ticks; the bucket-242 signed pair is a "late" one, signed at
    // 3629, in the bucket-241 window of its signatures but a block of the next clock bucket ──
    r.next_block(T0 + 30);
    for m in [SIG, MID, FUND, ALGO, LIQ] {
        tick(r, m, px(100), T0 + 30);
    }
    let l = tick(r, SIDE, 10_010, T0 + 30);
    side_slots.push(landed(r, &l));
    let late = key.pair(r, 99, T0 + 29);
    b241.extend(hashes(&late));
    assert_eq!(seen(r, &b241), b241.len(), "every marker of the burst is held");
    // TS-1's layout: the burst spans more than two pages, and the log holds at least three.
    let meta = r.probe(|h| load_meta(h).unwrap());
    assert!(b241.len() > 2 * SEEN_LOG_PAGE_CAP, "{} markers", b241.len());
    assert!(meta.next - meta.head >= 3, "the burst's pages: {meta:?}");
    r.checkpoint(
        "the bucket-241 burst (3615-3630): duplicates refused, clientOrderId / amount / next \
         second accepted, recvWindow 0, every signed selector, a signed conditional spent on the \
         halted market; the mid sampler's first change of 3601; SIDE's interval 15 -> 10 in \
         second 3620",
    );

    // ── 3640, 3645: SIDE; the MID pin; the conditionals ──
    r.next_block(T0 + 40);
    let l = tick(r, SIDE, 9_990, T0 + 40);
    side_slots.push(landed(r, &l));
    r.next_block(T0 + 45);
    let pin = tick(r, MID, px(100), T0 + 45);
    let mpu = &rows::<I::MarkPriceUpdated>(&pin)[0];
    assert_eq!(mpu.price2, 10_025, "price2 at window 3645 carries the first change of 3601");
    tick(r, FUND, px(100), T0 + 45);
    tick(r, SIG, px(100), T0 + 45);
    r.ok(S, &algo(ALGO, SELL, STOP_MARKET, px(97), 0, 10));
    let s1: Id = r.last_ret[..32].try_into().unwrap();
    r.ok(S, &algo(ALGO, SELL, TRAILING, 0, 100, 10));
    let tr1: Id = r.last_ret[..32].try_into().unwrap();
    r.next_block(T0 + 45);
    r.ok(S, &algo(ALGO, SELL, TRAILING, 0, 100, 10));
    let tr2: Id = r.last_ret[..32].try_into().unwrap();
    r.next_block(T0 + 45);
    key_call(&mut keyed);
    let fire = tick(r, ALGO, px(96), T0 + 45);
    let fired: Vec<Id> = rows::<I::AlgoOrderTriggered>(&fire).iter().map(|e| e.algoId.0).collect();
    assert_eq!(fired, vec![s1, tr1, tr2], "the stop, then the trailing stops of one tag in FIFO");
    assert_eq!(amount(r, S, ALGO), 10);
    r.next_block(T0 + 45);
    r.refused(S, &algo(ALGO, SELL, STOP_MARKET, px(97), 0, 1), "order would immediately trigger");
    r.next_block(T0 + 45);
    stale(r, ALGO, px(90), T0 + 45);
    stale(r, ALGO, px(90), T0 + 55); // a later raw stamp, the same window
    assert_eq!(r.view(&getMarkPriceCall { marketId: ALGO }), px(96));
    // A trailing stop on half of what is left, activated now: at the stored mark, tag 3645.
    let logs = r.ok(S, &algo(ALGO, SELL, TRAILING, 0, 100, 5));
    let tr3: Id = r.last_ret[..32].try_into().unwrap();
    let act: Vec<(Id, u64)> =
        rows::<I::AlgoOrderActivated>(&logs).iter().map(|e| (e.algoId.0, e.markPrice)).collect();
    assert_eq!(act, vec![(tr3, px(96))]);
    // A LATER window in a later block of the same second (raw 3660 <= 3645 + 60) moves its peak.
    r.next_block(T0 + 45);
    let up = tick(r, ALGO, px(98), T0 + 60);
    let up_mark = rows::<I::MarkPriceUpdated>(&up)[0].markPrice;
    assert!(rows::<I::AlgoOrderTriggered>(&up).is_empty(), "a new extreme fires nothing");
    let view = r.view(&getAlgoOrderCall { algoId: FixedBytes(tr3) });
    assert_eq!((view.activated, view.peakPrice), (true, up_mark), "the peak moved to window 3660");
    // The other half, activated at THAT window: tag 3660, the same peak.
    let logs = r.ok(S, &algo(ALGO, SELL, TRAILING, 0, 100, 5));
    let tr4: Id = r.last_ret[..32].try_into().unwrap();
    let act: Vec<(Id, u64)> =
        rows::<I::AlgoOrderActivated>(&logs).iter().map(|e| (e.algoId.0, e.markPrice)).collect();
    assert_eq!(act, vec![(tr4, up_mark)]);
    // A third window, in another block of the same second, fires both: the older tag first.
    r.next_block(T0 + 45);
    key_call(&mut keyed);
    let down = tick(r, ALGO, px(97), T0 + 75);
    let fired: Vec<Id> = rows::<I::AlgoOrderTriggered>(&down).iter().map(|e| e.algoId.0).collect();
    assert_eq!(fired, vec![tr3, tr4], "two tags of one block-second, fired in tag order");
    assert_eq!(amount(r, S, ALGO), 0);

    // ── 3650: the liquidation sweep in two blocks of one second; the bucket-243 signed pair ──
    r.next_block(T0 + 50);
    let l = tick(r, SIDE, 10_005, T0 + 50);
    side_slots.push(landed(r, &l));
    key_call(&mut keyed);
    let crash = tick(r, LIQ, px(90), T0 + 50); // window 3645
    let liq: Vec<Address> = rows::<I::Liquidation>(&crash).iter().map(|e| e.user).collect();
    assert_eq!(liq, vec![L1]);
    assert_ne!(amount(r, L2, LIQ), 0);
    r.checkpoint(
        "block-second 3650, first block: L1 liquidated at window 3645 (the second goes on)",
    );
    stale(r, LIQ, px(80), T0 + 54); // window 3645 again: no sweep at 80
    assert_ne!(amount(r, L2, LIQ), 0, "a stale push runs no sweep");
    r.next_block(T0 + 50);
    key_call(&mut keyed);
    let crash2 = tick(r, LIQ, px(80), T0 + 60); // window 3660, 10 s ahead of the block
    let liq: Vec<Address> = rows::<I::Liquidation>(&crash2).iter().map(|e| e.user).collect();
    assert_eq!(liq, vec![L2]);
    let mut later: Vec<Signed> = Vec::new(); // the pairs of buckets 243-246
    later.extend(key.pair(r, c, T0 + 50));
    c += 1;

    // ── 3660: the funding boundary across five blocks of one second; SIDE settles ──
    let settles = |logs: &[Log], u: Address| {
        rows::<I::FundingSettled>(logs).iter().filter(|e| e.user == u).count()
    };
    r.next_block(T0 + 60);
    let before = r.ok(F1, &market(FUND, SELL, 1));
    assert_eq!(settles(&before, F1), 0, "before the boundary's push nothing is due");
    later.extend(key.pair(r, c, T0 + 60)); // bucket 244
    c += 1;
    r.next_block(T0 + 60);
    let roll = tick(r, FUND, px(100), T0 + 60);
    assert_eq!(rows::<I::FundingRateComputed>(&roll).len(), 1);
    let side = tick(r, SIDE, 10_000, T0 + 60);
    let frc = &rows::<I::FundingRateComputed>(&side)[0];
    // T9 — SIDE's epoch [3600, 3660) on the FINAL engine: the slots 3600 and 3615 on the 15 s
    // grid, then 3620 ... 3650 on the 10 s grid (absolute, SIDE-1), every one a pushed window
    // (`landed`), none forward-filled. Its average is the linearly weighted one, recomputed here
    // from the pushes' own premium indexes.
    let windows: Vec<u64> = side_slots.iter().map(|s| s.0).collect();
    assert_eq!(windows, [T0, T0 + 15, T0 + 20, T0 + 30, T0 + 40, T0 + 50], "SIDE's slots");
    let n = side_slots.len() as i128;
    let weighted: i128 = side_slots.iter().zip(1..).map(|(s, k)| s.1 * k).sum();
    assert_eq!(frc.avgPremiumIndex, weighted / (n * (n + 1) / 2), "the slot-weighted average");
    assert_eq!(
        (frc.fundingRate, frc.avgPremiumIndex, frc.sampleCount, frc.timestamp),
        (1_651, 2_151, 6, T0 + 60),
        "SIDE's settle (SIDE-1, the absolute grid)"
    );
    r.next_block(T0 + 60);
    let after = r.ok(F1, &market(FUND, SELL, 1));
    assert_eq!(settles(&after, F1), 1, "after it, F1's epoch settles");
    r.next_block(T0 + 60);
    stale(r, FUND, px(100), T0 + 60);
    r.next_block(T0 + 60);
    let add = r.ok(F2, &addPositionMarginCall { marketId: FUND, amount: 1 }.abi_encode());
    assert_eq!(settles(&add, F2), 1);
    r.checkpoint(
        "block-second 3660: FUND's boundary across five blocks (one settle), SIDE's epoch settled",
    );

    // ── 3675 (bucket 245): a FUND tick and a signed pair, whose GC must leave the burst alone —
    // its oldest signature, K1 (3615), is still inside its window: resent in a later block of this
    // second, its LAST valid one, it is a duplicate ──
    r.next_block(T0 + 75);
    tick(r, FUND, px(100), T0 + 75);
    later.extend(key.pair(r, c, T0 + 75));
    c += 1;
    r.next_block(T0 + 75);
    r.refused(X, &k1.input, DUP_PLACE);
    // k6 (signed 5 s ahead, at 3622) at its last valid second.
    r.next_block(T0 + 82);
    r.refused(X, &k6.input, DUP_PLACE);
    // The youngest signatures of the burst (3629) at their last valid second: the burst's last
    // pair and the late pair. Then K1 once more: its marker is still held (its page is collected
    // from bucket 247), but its recv window has passed — and the window check runs first.
    r.next_block(T0 + 89);
    for s in youngest.iter().chain(late.iter()) {
        let is_place = s.input[..4] == placeOrderSignedCall::SELECTOR;
        r.refused(X, &s.input, if is_place { DUP_PLACE } else { DUP_CANCEL });
    }
    assert_eq!(seen(r, &[k1.hash]), 1, "K1's marker is held");
    r.refused(X, &k1.input, EXPIRED);

    // ── 3690 (bucket 246): a FUND tick and a signed pair ──
    r.next_block(T0 + 90);
    tick(r, FUND, px(100), T0 + 90);
    later.extend(key.pair(r, c, T0 + 90));
    c += 1;

    // ── 3700: an early rollover — window 3720 (= FUND's next boundary) from a block of 3700 ──
    r.next_block(T0 + 100);
    let early = tick(r, FUND, px(100), T0 + 120);
    let settled = rows::<I::FundingRateComputed>(&early).len();
    assert_eq!(settled, 1, "window 3720 settles in second 3700");
    r.next_block(T0 + 100);
    let touched = r.ok(F1, &market(FUND, SELL, 1));
    assert_eq!(settles(&touched, F1), 1);
    r.next_block(T0 + 100);
    stale(r, FUND, px(100), T0 + 100); // window 3690 <= 3720

    // ── The collection: from the bucket the burst becomes collectible in (its newest signature's
    // bucket + R), signed pairs, two a block and three blocks a second, until every burst marker
    // is gone. Driven by the clock, not by today's anchor: a block that collects nothing moves on
    // to the next bucket, at most R + 2 buckets past the burst's.
    let burst_bucket = burst_end / W;
    let mut t = ((burst_bucket + R) * W).max(r.h.now);
    let mut collection: Vec<Signed> = Vec::new();
    let mut held = seen(r, &b241);
    let mut blocks = 0u64;
    loop {
        r.next_block(t);
        for _ in 0..2 {
            if collection.is_empty() {
                key_call(&mut keyed); // the first collecting signed call
            }
            collection.extend(key.pair(r, c, t));
            c += 1;
        }
        let now_held = seen(r, &b241);
        assert!(
            collection.len() < 64 && t / W <= burst_bucket + R + 2,
            "the burst never drained: {now_held} held at {t} after {} calls",
            collection.len()
        );
        if now_held == 0 {
            break;
        }
        if now_held == held {
            t = (t / W + 1) * W; // nothing collectible in this bucket yet: on to the next
        } else {
            blocks += 1;
            if blocks.is_multiple_of(3) {
                t += 1;
            }
        }
        held = now_held;
    }
    let gc_calls = collection.len();
    eprintln!("GC drained {} markers in {gc_calls} signed calls, at {t}", b241.len());
    // TS-1's layout: at most K_e markers a call (and the page bookkeeping it needs).
    assert!(gc_calls <= b241.len().div_ceil(SEEN_GC_ENTRIES_PER_CALL) + 4, "{gc_calls} calls");
    // The collection's own markers, and the later buckets' pairs, survive it.
    r.next_block(t);
    assert_eq!(seen(r, &hashes(&collection)), collection.len(), "the collection's markers");
    assert_eq!(seen(r, &hashes(&later)), later.len(), "the pairs of buckets 243-246");
    r.refused(X, &collection[0].input, DUP_PLACE);
    assert!(t <= T0 + 110, "the bucket-243 pair (3650) must still be inside its window: {t}");
    r.refused(X, &later[0].input, DUP_PLACE);
    r.refused(X, &later[1].input, DUP_CANCEL);
    // Collected markers never make a signature replayable: K1's recv window refuses it first.
    r.next_block(t + 1);
    r.refused(X, &k1.input, EXPIRED);
    assert_eq!(keyed, KEY_CALLS, "the key calls the sweeps count on");
    r.checkpoint(
        "end: an early rollover in second 3700; the burst collected from bucket 247, the \
         collection's own markers and the later buckets' held; K1 refused by its recv window",
    );
    rec
}
