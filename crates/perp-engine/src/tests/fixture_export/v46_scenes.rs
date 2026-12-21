//! (m) **v46 scenes** — the round's new calls and rules (`docs/perpdex-v46-spec.md` §7.2, shared
//! pins), two deterministic fixtures for perpdex-perf's replay harness:
//!
//! * `v46_round` — on two markets (ids 90 / 91, 0 / 2 decimals, $100, one 5x tier: 10%
//!   maintenance, no fees):
//!   - `modifyOrders` in both modes: STOP_ON_FAILURE over a target filled earlier reverts whole;
//!     ALLOW_FAILURE over the same targets records it gone (reason 1), cancels the live one and
//!     places two new asks; STOP_ON_FAILURE over a live target cancels and replaces it;
//!   - B's legacy API key (`registerApiKey`), relayed by R: `modifyOrdersSigned` (STOP_ON_FAILURE,
//!     the new id `keccak256(signature ‖ u32BE(0))`), `addPositionMarginSigned` (its resend a
//!     duplicate), then `revokeApiKeySigned` — after which a signature the key made before is
//!     refused at the key check, write-free;
//!   - K's SCOPED key (`registerApiKeyWithPermissions`: no TRANSFER, M90 only; `ApiKeyRegistered`
//!     then `ApiKeyPermissionsSet` at the next log index): an order on M91 refused after the burn
//!     (`placeOrder: api key not permitted for this market`, its resend a duplicate), one on M90
//!     accepted, `transferFromPerpSigned` refused (`api key lacks the transfer permission`);
//!   - the stale-price guard: M91 is left unpushed past `5 × 15 s`. D (ISOLATED long there) is
//!     refused a non-reduce-only bid there (38) while its reduce-only ask and an unflagged IOC
//!     close pass; C (CROSSED long 10 on both) is refused an order on the FRESH M90 (40) and
//!     `transferFromPerp`;
//!   - the backlog row: M90's crash push runs C's cross episode, which closes the M90 leg first
//!     (its trigger market), is still below maintenance, and skips the stale M91 leg (its mark is
//!     past 3 intervals) — `SweepBacklog(90, false, 32, …)`, the push's last log, and C stays
//!     flagged. M91's next push lifts the guard and finishes the episode on the M91 leg.
//!
//!   The views the round adds are recorded as calls where the scene decides on them
//!   (`getApiKeyPermissions`, `getPriceStaleness`, `getLiquidationQuarantine`).
//! * `rearm` — the quarantine re-arm, on one ISOLATED market (id 92), with `engine_faults`'
//!   vehicle: between two blocks the fee recipient's account record is replaced by the byte 0xc1
//!   (it decodes to `msgpack decode error`), so A's liquidation in the crash tick — which fills a
//!   fee-charging maker's bid and cannot credit the fee after writing — is rolled back and
//!   QUARANTINED (`SweepItemSkipped` kind 0). With the record restored, `getLiquidationQuarantine`
//!   lists it; `rearmLiquidation` is refused for a stranger, an unknown market, an invalid kind
//!   and the wrong kind (the cross quarantine, not set), then the admin's kind-0 re-arm clears it
//!   (`LiquidationRearmed`) and a repeat is `position not quarantined`; the next tick liquidates
//!   A. Not swept by `tests::fault_sweep` (its vehicle is an engine fault on purpose, as
//!   `engine_faults`).
use super::*;
use crate::account::signing::{put, write_signed_header};
use crate::interface::IPerpDex::{
    addPositionMarginSignedCall, getApiKeyPermissionsCall, getLiquidationQuarantineCall,
    getPriceStalenessCall, modifyOrdersCall, modifyOrdersSignedCall, rearmLiquidationCall,
    registerApiKeyWithPermissionsCall, revokeApiKeySignedCall, transferFromPerpSignedCall,
};

const CHAIN_ID: u64 = 1;
const ADMIN: Address = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
const ORACLE: Address = address!("0000000000000000000000000000000000000c1e");
const USD: u64 = 1_000_000;
const BUY: u8 = 0;
const SELL: u8 = 1;
const GTC: u8 = 0;
const IOC: u8 = 1;
const RO: u8 = 0b01;
const ISOLATED: u8 = 1;
const STOP_ON_FAILURE: u8 = crate::interface::MODIFY_MODE_STOP_ON_FAILURE;
const ALLOW_FAILURE: u8 = crate::interface::MODIFY_MODE_ALLOW_FAILURE;
const T0: u64 = 3_600;
const RECV: u64 = 60;

/// Every market prices in cents (`priceDecimals` 2) and trades whole units.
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
        tif: IOC,
        clientOrderId: FixedBytes::default(),
        flags: 0,
    }
    .abi_encode()
}

/// A GTC limit as a batch / modify item.
fn item(m: u64, side: u8, price: u64, qty: u64) -> PlaceItem {
    PlaceItem {
        marketId: m,
        side,
        price,
        quantity: qty,
        orderType: 0,
        tif: GTC,
        clientOrderId: FixedBytes::default(),
        flags: 0,
    }
}

fn rows<E: SolEvent>(logs: &[Log]) -> Vec<E> {
    logs.iter()
        .filter(|l| l.data.topics()[0] == E::SIGNATURE_HASH)
        .map(|l| E::decode_raw_log(l.data.topics(), &l.data.data).unwrap())
        .collect()
}

/// The oracle pushes `index` on `m` at the aligned `ts`.
fn tick(r: &mut Recorder, m: u64, index: u64, ts: u64) -> Vec<Log> {
    let u = updateIndexPriceCall { marketId: m, indexPrice: index, timestamp: ts };
    r.ok(ORACLE, &u.abi_encode())
}

/// `addMarket` (0 / 2 decimals, $100, 15 s windows, no funding, no clearance fee, the widest band,
/// no minimum notional) with one tier at `max_lev` (maintenance `1 / (2 · max_lev)`).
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
    r.ok(ADMIN, &setMarketMinNotionalCall { marketId: m, minNotional: 0 }.abi_encode());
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

fn id(r: &Recorder) -> Id {
    r.last_ret[..32].try_into().unwrap()
}

fn position(r: &mut Recorder, u: Address, m: u64) -> (i64, i64) {
    let p = r.view(&getPositionCall { user: u, marketId: m });
    (p.amount, p.margin)
}

/// `u`'s open orders on `m`, sorted (the view's order is the book's, not the placement's).
fn open_orders(r: &mut Recorder, u: Address, m: u64) -> Vec<Id> {
    let ids = r.view(&getOpenOrdersCall { user: u, marketId: m }).orderIds;
    let mut ids: Vec<Id> = ids.into_iter().map(|i| i.0).collect();
    ids.sort_unstable();
    ids
}

fn sorted<const N: usize>(mut ids: [Id; N]) -> Vec<Id> {
    ids.sort_unstable();
    ids.to_vec()
}

/// One 34-byte status record: `(tag, orderId, reason)`.
type Record = (u8, Id, u8);

/// Every status record of `blob`.
fn records(blob: &[u8]) -> Vec<Record> {
    blob.chunks(crate::batch::BATCH_STATUS_RECORD_LEN)
        .map(|c| (c[0], c[1..33].try_into().unwrap(), c[33]))
        .collect()
}

/// Marks the next call a KEY call: a fault sweep sweeps it whatever its stride (amendment T3). A
/// no-op without `fault-inject`.
fn key_call(marked: &mut u64) {
    *marked += 1;
    #[cfg(feature = "fault-inject")]
    crate::tests::fault_sweep::sweep_next_call();
}

// ── v46_round ──────────────────────────────────────────────────────────────────────────────────

pub(in crate::tests) mod v46_round {
    use super::*;

    const LP: Address = address!("9000000000000000000000000000000000000001");
    /// `modifyOrders`, direct, both modes.
    const A: Address = address!("9a00000000000000000000000000000000000002");
    /// Holds a LEGACY API key 0: its signed modify, signed add and signed self-revoke.
    const B: Address = address!("9b00000000000000000000000000000000000003");
    /// CROSSED long 10 on both markets: the account-wide stale refusals and the cross episode.
    const C: Address = address!("9c00000000000000000000000000000000000004");
    /// ISOLATED long 5 on M91: the market's own stale refusal, and the closes that pass it.
    const D: Address = address!("9d00000000000000000000000000000000000005");
    /// Holds a SCOPED API key 1 (no TRANSFER, M90 only).
    const K: Address = address!("9e00000000000000000000000000000000000006");
    /// The relayer: an EOA with no money, sending every signed call.
    const R: Address = address!("9f00000000000000000000000000000000000007");
    const M90: u64 = 90;
    const M91: u64 = 91;
    const E_STALE: &str = "placeOrder: market price is stale; only reduce-only orders are accepted";
    const E_CROSS_STALE: &str =
        "placeOrder: a cross market's price is stale; only reduce-only orders are accepted";
    /// KEY calls ([`key_call`]): the two accepted direct modifies, B's signed modify, signed add
    /// and signed revoke, K's accepted signed order, D's closing IOC on the stale market, and the
    /// two pushes that run C's episode.
    pub(in crate::tests) const KEY_CALLS: u64 = 9;

    /// `account`'s signed order at `(ts, RECV)` (105-byte message).
    fn signed_order(
        sk: &SigningKey,
        account: Address,
        key_id: u8,
        o: &PlaceItem,
        ts: u64,
    ) -> Vec<u8> {
        let mut msg = [0u8; 105];
        let mut c = write_signed_header(&mut msg, b"perpdex_v1_order", CHAIN_ID);
        c = put(&mut msg, c, account.as_slice());
        c = put(&mut msg, c, &o.marketId.to_be_bytes());
        c = put(&mut msg, c, &[o.side]);
        c = put(&mut msg, c, &o.price.to_be_bytes());
        c = put(&mut msg, c, &o.quantity.to_be_bytes());
        c = put(&mut msg, c, &[o.orderType, o.tif]);
        c = put(&mut msg, c, o.clientOrderId.as_slice());
        c = put(&mut msg, c, &ts.to_be_bytes());
        c = put(&mut msg, c, &RECV.to_be_bytes());
        c = put(&mut msg, c, &[key_id, o.flags]);
        assert_eq!(c, msg.len(), "the 105-byte layout");
        placeOrderSignedCall {
            account,
            marketId: o.marketId,
            side: o.side,
            price: o.price,
            quantity: o.quantity,
            orderType: o.orderType,
            tif: o.tif,
            clientOrderId: o.clientOrderId,
            timestamp: ts,
            recvWindow: RECV,
            keyId: key_id,
            signature: sk.sign(&msg).to_bytes().to_vec().into(),
            flags: o.flags,
        }
        .abi_encode()
    }

    /// `account`'s signed modify at `(ts, RECV)`, key 0: `71 + 32·Nc + 44·Np` bytes. Returns the
    /// calldata and the signature (the signed new ids are `keccak256(signature ‖ u32BE(k))`).
    fn signed_modify(
        sk: &SigningKey,
        account: Address,
        mode: u8,
        cancels: &[Id],
        orders: &[PlaceItem],
        ts: u64,
    ) -> (Vec<u8>, Vec<u8>) {
        let mut msg = Vec::new();
        msg.extend_from_slice(b"perpdex_v1_modify");
        msg.extend_from_slice(&CHAIN_ID.to_be_bytes());
        msg.extend_from_slice(account.as_slice());
        msg.push(0);
        msg.extend_from_slice(&ts.to_be_bytes());
        msg.extend_from_slice(&RECV.to_be_bytes());
        msg.push(mode);
        msg.extend_from_slice(&(cancels.len() as u32).to_be_bytes());
        for id in cancels {
            msg.extend_from_slice(id);
        }
        msg.extend_from_slice(&(orders.len() as u32).to_be_bytes());
        for o in orders {
            msg.extend_from_slice(&o.marketId.to_be_bytes());
            msg.push(o.side);
            msg.extend_from_slice(&o.price.to_be_bytes());
            msg.extend_from_slice(&o.quantity.to_be_bytes());
            msg.extend_from_slice(&[o.orderType, o.tif]);
            msg.extend_from_slice(o.clientOrderId.as_slice());
            msg.push(o.flags);
        }
        assert_eq!(msg.len(), 71 + 32 * cancels.len() + 44 * orders.len(), "the modify layout");
        let signature = sk.sign(&msg).to_bytes().to_vec();
        let input = modifyOrdersSignedCall {
            account,
            keyId: 0,
            timestamp: ts,
            recvWindow: RECV,
            mode,
            cancelOrderIds: cancels.iter().map(|i| FixedBytes(*i)).collect(),
            newOrders: orders.to_vec(),
            signature: signature.clone().into(),
        }
        .abi_encode();
        (input, signature)
    }

    /// `account`'s signed `addPositionMargin` at `(ts, RECV)`, key 0 (82-byte message).
    fn signed_add_margin(
        sk: &SigningKey,
        account: Address,
        m: u64,
        amount: u64,
        ts: u64,
    ) -> Vec<u8> {
        let mut msg = [0u8; 82];
        let mut c = write_signed_header(&mut msg, b"perpdex_v1_margin_add", CHAIN_ID);
        c = put(&mut msg, c, account.as_slice());
        c = put(&mut msg, c, &m.to_be_bytes());
        c = put(&mut msg, c, &amount.to_be_bytes());
        c = put(&mut msg, c, &ts.to_be_bytes());
        c = put(&mut msg, c, &RECV.to_be_bytes());
        c = put(&mut msg, c, &[0]);
        assert_eq!(c, msg.len(), "the 82-byte layout");
        addPositionMarginSignedCall {
            account,
            marketId: m,
            amount,
            timestamp: ts,
            recvWindow: RECV,
            keyId: 0,
            signature: sk.sign(&msg).to_bytes().to_vec().into(),
        }
        .abi_encode()
    }

    /// `account`'s key `key_id` revokes itself at `(ts, RECV)` (66-byte message).
    fn signed_revoke(sk: &SigningKey, account: Address, key_id: u8, ts: u64) -> Vec<u8> {
        let mut msg = [0u8; 66];
        let mut c = write_signed_header(&mut msg, b"perpdex_v1_key_revoke", CHAIN_ID);
        c = put(&mut msg, c, account.as_slice());
        c = put(&mut msg, c, &ts.to_be_bytes());
        c = put(&mut msg, c, &RECV.to_be_bytes());
        c = put(&mut msg, c, &[key_id]);
        assert_eq!(c, msg.len(), "the 66-byte layout");
        revokeApiKeySignedCall {
            account,
            timestamp: ts,
            recvWindow: RECV,
            keyId: key_id,
            signature: sk.sign(&msg).to_bytes().to_vec().into(),
        }
        .abi_encode()
    }

    /// `account`'s signed `transferFromPerp` at `(ts, RECV)` (73-byte message).
    fn signed_transfer_out(
        sk: &SigningKey,
        account: Address,
        key_id: u8,
        amount: u64,
        ts: u64,
    ) -> Vec<u8> {
        let mut msg = [0u8; 73];
        let mut c = write_signed_header(&mut msg, b"perpdex_v1_xfer_from", CHAIN_ID);
        c = put(&mut msg, c, account.as_slice());
        c = put(&mut msg, c, &amount.to_be_bytes());
        c = put(&mut msg, c, &ts.to_be_bytes());
        c = put(&mut msg, c, &RECV.to_be_bytes());
        c = put(&mut msg, c, &[key_id]);
        assert_eq!(c, msg.len(), "the 73-byte layout");
        transferFromPerpSignedCall {
            account,
            amount,
            timestamp: ts,
            recvWindow: RECV,
            keyId: key_id,
            signature: sk.sign(&msg).to_bytes().to_vec().into(),
        }
        .abi_encode()
    }

    /// The two status blobs of the last modify.
    fn modify_records(r: &Recorder) -> (Vec<Record>, Vec<Record>) {
        let ret = modifyOrdersCall::abi_decode_returns(&r.last_ret).unwrap();
        (records(&ret.cancelStatuses), records(&ret.placeStatuses))
    }

    pub(in crate::tests) fn scenario() -> Recorder {
        let mut rec = Recorder::new(T0, CHAIN_ID);
        let r = &mut rec;
        for (u, label) in [
            (ADMIN, "admin"),
            (ORACLE, "oracle"),
            (LP, "lp"),
            (A, "a_modify"),
            (B, "b_legacy_key_signed_modify_add_revoke"),
            (C, "c_crossed_stale_leg"),
            (D, "d_isolated_on_the_stale_market"),
            (K, "k_scoped_key"),
            (R, "r_relayer"),
        ] {
            r.actor(u, label);
        }
        r.markets = vec![M90, M91];
        r.mint(LP, 1_000_000 * USD);
        for u in [A, B, D, K] {
            r.mint(u, 10_000 * USD);
        }
        r.mint(C, 1_000 * USD);
        let sk_b = SigningKey::from_bytes(&[0x9b; 32]);
        let sk_k = SigningKey::from_bytes(&[0x9e; 32]);
        let mut keyed = 0;

        // ── Block 1: roles, two markets, money in, the keys, the first ticks, leverage ──
        roles(r);
        for m in [M90, M91] {
            add_market(r, m, 5);
        }
        fund(r, LP, 1_000_000);
        for u in [A, B, D, K] {
            fund(r, u, 10_000);
        }
        fund(r, C, 1_000);
        for m in [M90, M91] {
            r.ok(LP, &setMarginTypeCall { marketId: m, marginType: ISOLATED }.abi_encode());
        }
        r.ok(B, &setMarginTypeCall { marketId: M90, marginType: ISOLATED }.abi_encode());
        r.ok(D, &setMarginTypeCall { marketId: M91, marginType: ISOLATED }.abi_encode());
        let reg = registerApiKeyCall {
            keyId: 0,
            pubkey: FixedBytes(sk_b.verifying_key().to_bytes()),
            expiry: 0,
        };
        let logs = r.ok(B, &reg.abi_encode());
        assert!(rows::<I::ApiKeyPermissionsSet>(&logs).is_empty(), "a legacy key: no scope row");
        let scoped = registerApiKeyWithPermissionsCall {
            keyId: 1,
            pubkey: FixedBytes(sk_k.verifying_key().to_bytes()),
            expiry: 0,
            permissions: 0,
            marketIds: vec![M90],
        };
        let logs = r.ok(K, &scoped.abi_encode());
        let topics: Vec<B256> = logs.iter().map(|l| l.data.topics()[0]).collect();
        assert_eq!(
            topics,
            vec![I::ApiKeyRegistered::SIGNATURE_HASH, I::ApiKeyPermissionsSet::SIGNATURE_HASH],
            "the scope row at the next log index"
        );
        let set = &rows::<I::ApiKeyPermissionsSet>(&logs)[0];
        let scope = (set.user, set.keyId, set.permissions, set.marketIds.clone());
        assert_eq!(scope, (K, 1, 0, vec![M90]));
        for m in [M90, M91] {
            tick(r, m, px(100), T0);
        }
        // After the first ticks: a leverage raise on a never-pushed market is refused (v46 C).
        for (u, m, lev) in [(C, M90, 5), (C, M91, 5), (B, M90, 1), (D, M91, 5), (A, M90, 5)] {
            r.ok(u, &setLeverageCall { marketId: m, leverage: lev }.abi_encode());
        }
        r.ok(K, &setLeverageCall { marketId: M90, leverage: 5 }.abi_encode());
        r.checkpoint("setup: M90 / M91 at $100 (a 5x tier), money in, a legacy and a scoped key");

        // ── Block 2: the positions; C keeps 420 of its 1_000 ──
        r.next_block(T0 + 3);
        for (u, m, qty) in [(C, M90, 10), (C, M91, 10), (B, M90, 2), (D, M91, 5)] {
            r.ok(LP, &limit(m, SELL, px(100), qty, GTC, 0));
            r.ok(u, &market(m, BUY, qty));
            assert_eq!(position(r, u, m).0, qty as i64, "{u} on m{m}");
        }
        r.ok(C, &transferFromPerpCall { amount: 580 * USD }.abi_encode());
        // The bid D's close on M91 meets later.
        r.ok(LP, &limit(M91, BUY, px(99), 5, GTC, 0));
        r.checkpoint("C CROSSED long 10 on M90 and M91 (wallet 420), B and D ISOLATED longs");

        // ── Block 3: modifyOrders, direct, both modes ──
        r.next_block(T0 + 6);
        let mut asks = Vec::new();
        for p in [105, 106, 107] {
            r.ok(A, &limit(M90, SELL, px(p), 1, GTC, 0));
            asks.push(id(r));
        }
        let [a1, a2, a3] = asks[..] else { unreachable!() };
        // LP fills a1: A is short 1.
        r.ok(LP, &limit(M90, BUY, px(105), 1, IOC, 0));
        assert_eq!(open_orders(r, A, M90), sorted([a2, a3]));
        let modify = |mode, cancels: &[Id], orders: Vec<PlaceItem>| {
            modifyOrdersCall {
                mode,
                cancelOrderIds: cancels.iter().map(|i| FixedBytes(*i)).collect(),
                newOrders: orders,
            }
            .abi_encode()
        };
        // STOP_ON_FAILURE: a1 has filled, so nothing is cancelled or placed.
        let stop = modify(STOP_ON_FAILURE, &[a1, a2], vec![item(M90, SELL, px(104), 1)]);
        r.refused(A, &stop, "modifyOrders: cancel item 0: cancelOrder: order not found");
        assert_eq!(open_orders(r, A, M90), sorted([a2, a3]), "the whole call reverted");
        // ALLOW_FAILURE: a1 is a tag-0 record (reason 1), a2 is cancelled, both asks are placed.
        let allow = modify(
            ALLOW_FAILURE,
            &[a1, a2],
            vec![item(M90, SELL, px(104), 1), item(M90, SELL, px(103), 2)],
        );
        key_call(&mut keyed);
        let logs = r.ok(A, &allow);
        let (cancels, places) = modify_records(r);
        assert_eq!(cancels, vec![(0, a1, 1), (1, a2, 0)]);
        assert_eq!(places.iter().map(|p| (p.0, p.2)).collect::<Vec<_>>(), vec![(1, 0), (1, 0)]);
        let cancelled = rows::<I::OrderCancelled>(&logs);
        assert_eq!((cancelled.len(), cancelled[0].orderId.0, cancelled[0].reason), (1, a2, 0));
        let new_asks = [places[0].1, places[1].1];
        assert_eq!(open_orders(r, A, M90), sorted([a3, new_asks[0], new_asks[1]]));
        // STOP_ON_FAILURE over a live target: a3 is replaced.
        let replace = modify(STOP_ON_FAILURE, &[a3], vec![item(M90, SELL, px(108), 1)]);
        key_call(&mut keyed);
        r.ok(A, &replace);
        let (cancels, places) = modify_records(r);
        assert_eq!(cancels, vec![(1, a3, 0)]);
        assert_eq!((places.len(), places[0].0, places[0].2), (1, 1, 0));
        assert_eq!(open_orders(r, A, M90), sorted([new_asks[0], new_asks[1], places[0].1]));
        r.checkpoint("modifyOrders: STOP_ON_FAILURE refused whole, ALLOW_FAILURE, a replace");

        // ── Block 4: B's legacy key, relayed by R — a signed modify and a signed add ──
        r.next_block(T0 + 9);
        let ts = T0 + 9;
        r.ok(B, &limit(M90, SELL, px(110), 1, GTC, 0));
        let b1 = id(r);
        let new_ask = item(M90, SELL, px(109), 1);
        let (input, signature) = signed_modify(&sk_b, B, STOP_ON_FAILURE, &[b1], &[new_ask], ts);
        key_call(&mut keyed);
        r.ok(R, &input);
        let ret = modifyOrdersSignedCall::abi_decode_returns(&r.last_ret).unwrap();
        let want: Id =
            primitives::keccak256([signature.as_slice(), &0u32.to_be_bytes()].concat()).0;
        assert_eq!(records(&ret.cancelStatuses), vec![(1, b1, 0)]);
        assert_eq!(records(&ret.placeStatuses), vec![(1, want, 0)], "keccak256(sig ‖ u32BE(0))");
        assert_eq!(open_orders(r, B, M90), vec![want]);
        let margin = position(r, B, M90).1;
        let add = signed_add_margin(&sk_b, B, M90, 5 * USD, ts);
        key_call(&mut keyed);
        let logs = r.ok(R, &add);
        assert_eq!(rows::<I::PositionMarginAdjusted>(&logs).len(), 1);
        assert_eq!(position(r, B, M90).1, margin + 5 * USD as i64);
        r.refused(R, &add, "addPositionMarginSigned: duplicate signature (already submitted)");
        r.checkpoint("B's signed modify and signed addPositionMargin, relayed");

        // ── Block 5: K's scoped key (no TRANSFER, M90 only), relayed by R ──
        r.next_block(T0 + 12);
        let ts = T0 + 12;
        r.ok(R, &getApiKeyPermissionsCall { user: K, keyId: 1 }.abi_encode());
        let p = getApiKeyPermissionsCall::abi_decode_returns(&r.last_ret).unwrap();
        assert_eq!((p.registered, p.permissions, p.marketIds), (true, 0, vec![M90]));
        let outside = signed_order(&sk_k, K, 1, &item(M91, BUY, px(95), 1), ts);
        r.refused(R, &outside, "placeOrder: api key not permitted for this market");
        r.refused(R, &outside, "placeOrderSigned: duplicate signature (already submitted)");
        let inside = signed_order(&sk_k, K, 1, &item(M90, SELL, px(111), 1), ts);
        key_call(&mut keyed);
        r.ok(R, &inside);
        assert_eq!(open_orders(r, K, M90).len(), 1);
        let out = signed_transfer_out(&sk_k, K, 1, USD, ts);
        r.refused(R, &out, "transferFromPerpSigned: api key lacks the transfer permission");
        r.checkpoint("K's scoped key: M91 refused after the burn, M90 accepted, no TRANSFER");

        // ── Block 6: B's key revokes itself; a signature it made before dies at the key check ──
        r.next_block(T0 + 15);
        let ts = T0 + 15;
        tick(r, M90, px(100), ts);
        let pending = signed_order(&sk_b, B, 0, &item(M90, SELL, px(112), 1), ts);
        key_call(&mut keyed);
        let logs = r.ok(R, &signed_revoke(&sk_b, B, 0, ts));
        let revoked = rows::<I::ApiKeyRevoked>(&logs);
        assert_eq!((revoked.len(), revoked[0].user, revoked[0].keyId), (1, B, 0));
        r.refused(R, &pending, "placeOrderSigned: no api key registered for account");
        r.checkpoint("B's key revoked itself; its pending order refused at the key check");

        // ── Block 7: M91 unpushed for 90 s — stale; M90 pushed and fresh ──
        r.next_block(T0 + 90);
        tick(r, M90, px(100), T0 + 90);
        r.ok(R, &getPriceStalenessCall { marketId: M91 }.abi_encode());
        let s = getPriceStalenessCall::abi_decode_returns(&r.last_ret).unwrap();
        assert_eq!((s.stale, s.markTimestamp, s.maxAge), (true, T0, 75));
        r.ok(R, &getPriceStalenessCall { marketId: M90 }.abi_encode());
        let s = getPriceStalenessCall::abi_decode_returns(&r.last_ret).unwrap();
        assert_eq!((s.stale, s.markTimestamp), (false, T0 + 90));
        // D, ISOLATED on the stale M91: a non-reduce-only bid there is refused (38); a
        // reduce-only ask, and an unflagged IOC on the closing side within its long, pass.
        r.refused(D, &limit(M91, BUY, px(98), 1, GTC, 0), E_STALE);
        r.ok(D, &limit(M91, SELL, px(101), 1, GTC, RO));
        key_call(&mut keyed);
        let logs = r.ok(D, &limit(M91, SELL, px(99), 1, IOC, 0));
        assert_eq!(rows::<I::Trade>(&logs).len(), 1, "the close fills LP's $99 bid");
        assert_eq!(position(r, D, M91).0, 4);
        // C, CROSSED on the stale M91: no non-reduce-only order on ANY market (40), and no money
        // out of its perp wallet.
        r.refused(C, &limit(M90, BUY, px(90), 1, GTC, 0), E_CROSS_STALE);
        r.refused(
            C,
            &transferFromPerpCall { amount: USD }.abi_encode(),
            "transferFromPerp: a cross market's price is stale",
        );
        r.checkpoint("M91 stale: D refused 38 (its closes pass), C refused 40 and money out");

        // ── Block 8: M90's crash push — C's episode closes M90 and skips the stale M91 ──
        //
        // At $60 the mark is the index plus the window basis clamped to +3% (A's, B's and K's asks
        // above): $61.80. C's equity is then 420 − 382 = 38 against 161.80 of maintenance; the
        // episode closes M90 first (its trigger market, by ADL at the mark: the book holds no
        // bid), which leaves 38 against M91's 100 — so it goes on to M91, whose mark is 105 s old
        // (past 3 intervals): skipped, and the account stays flagged.
        r.next_block(T0 + 105);
        key_call(&mut keyed);
        let logs = tick(r, M90, px(60), T0 + 105);
        assert_eq!(r.view(&getMarkPriceCall { marketId: M90 }), px(60) * 103 / 100);
        assert_eq!(rows::<I::CrossLiquidationStarted>(&logs).len(), 1, "C's episode");
        assert!(rows::<I::CrossLiquidationEnded>(&logs).is_empty(), "still below maintenance");
        let liq: Vec<(Address, u64)> =
            rows::<I::Liquidation>(&logs).iter().map(|l| (l.user, l.marketId)).collect();
        assert_eq!(liq, vec![(C, M90)], "M91's 105 s old mark: its leg is skipped");
        assert_eq!((position(r, C, M90).0, position(r, C, M91).0), (0, 10));
        let backlog = rows::<I::SweepBacklog>(&logs);
        assert_eq!(backlog.len(), 1);
        let b = &backlog[0];
        let row = (b.marketId, b.moreRemaining, b.deferredLegs, b.uncheckedPositions);
        assert_eq!(row, (M90, false, crate::interface::SWEEP_LEG_STALE_MARK, 0));
        assert_eq!(logs.last().unwrap().data.topics()[0], I::SweepBacklog::SIGNATURE_HASH, "last");
        r.ok(R, &getLiquidationQuarantineCall { user: C }.abi_encode());
        let q = getLiquidationQuarantineCall::abi_decode_returns(&r.last_ret).unwrap();
        assert!(q.inLiquidation && !q.crossQuarantined && q.isolatedMarketIds.is_empty());
        r.checkpoint("M90's crash: C's M90 leg closed, its stale M91 leg skipped (bit 5)");

        // ── Block 9: M91's push lifts the guard; its sweep finishes C's episode ──
        r.next_block(T0 + 120);
        key_call(&mut keyed);
        let logs = tick(r, M91, px(100), T0 + 120);
        assert!(!r.view(&getPriceStalenessCall { marketId: M91 }).stale);
        let liq: Vec<(Address, u64)> =
            rows::<I::Liquidation>(&logs).iter().map(|l| (l.user, l.marketId)).collect();
        assert_eq!(liq, vec![(C, M91)], "the stale leg, closed at its fresh mark");
        assert_eq!(rows::<I::CrossLiquidationEnded>(&logs).len(), 1);
        assert_eq!(position(r, C, M91).0, 0);
        assert!(rows::<I::SweepBacklog>(&logs).is_empty(), "nothing left, nothing passed over");
        r.ok(D, &limit(M91, BUY, px(95), 1, GTC, 0));
        assert_eq!(keyed, KEY_CALLS, "the key calls the sweeps count on");
        r.checkpoint("end");
        rec
    }
}

// ── rearm ──────────────────────────────────────────────────────────────────────────────────────

pub(in crate::tests) mod rearm {
    use super::*;

    /// Fee-free liquidity, ISOLATED.
    const LP: Address = address!("9200000000000000000000000000000000000001");
    /// A maker charging a 0.1% maker fee — what A's liquidation reaches.
    const MK: Address = address!("9200000000000000000000000000000000000002");
    /// The ISOLATED 10x long whose liquidation faults after writing: quarantined, then re-armed.
    const A: Address = address!("9200000000000000000000000000000000000003");
    const M92: u64 = 92;
    /// The vehicle: a byte no msgpack value starts with.
    const CORRUPT: u8 = 0xc1;

    fn quarantine(r: &mut Recorder) -> (bool, bool, Vec<u64>) {
        r.ok(LP, &getLiquidationQuarantineCall { user: A }.abi_encode());
        let q = getLiquidationQuarantineCall::abi_decode_returns(&r.last_ret).unwrap();
        (q.inLiquidation, q.crossQuarantined, q.isolatedMarketIds)
    }

    fn rearm(m: u64, kind: u8) -> Vec<u8> {
        rearmLiquidationCall { user: A, marketId: m, kind }.abi_encode()
    }

    pub(in crate::tests) fn scenario() -> Recorder {
        let mut rec = Recorder::new(T0, CHAIN_ID);
        let r = &mut rec;
        for (u, label) in [
            (ADMIN, "admin_fee_recipient"),
            (ORACLE, "oracle"),
            (LP, "lp"),
            (MK, "mk_fee_maker"),
            (A, "a_quarantined_then_rearmed"),
        ] {
            r.actor(u, label);
        }
        r.markets = vec![M92];
        r.mint(ADMIN, 1_000_000 * USD);
        r.mint(LP, 10_000_000 * USD);
        for u in [MK, A] {
            r.mint(u, 10_000 * USD);
        }

        // ── Block 1: one ISOLATED market at $100 (a 20x tier), money in, the insurance fund ──
        roles(r);
        add_market(r, M92, 20);
        r.deposit(ADMIN, 500_000 * USD);
        r.ok(ADMIN, &transferToPerpCall { amount: 100_000 * USD }.abi_encode());
        r.ok(ADMIN, &depositInsuranceFundCall { amount: 100_000 * USD }.abi_encode());
        fund(r, LP, 5_000_000);
        for u in [MK, A] {
            fund(r, u, 10_000);
        }
        for u in [LP, MK, A] {
            r.ok(u, &setMarginTypeCall { marketId: M92, marginType: ISOLATED }.abi_encode());
        }
        tick(r, M92, px(100), T0);
        r.ok(A, &setLeverageCall { marketId: M92, leverage: 10 }.abi_encode());
        r.checkpoint("setup: one ISOLATED market at $100, A at 10x");

        // ── Block 2: A long 10; MK's fee-charging bid at $90, LP's below it ──
        r.next_block(T0 + 15);
        r.ok(LP, &limit(M92, SELL, px(100), 10, GTC, 0));
        r.ok(A, &market(M92, BUY, 10));
        let fee = setUserFeeRatesCall { user: MK, makerFeePpm: 1_000, takerFeePpm: 0 };
        r.ok(ADMIN, &fee.abi_encode());
        r.ok(MK, &limit(M92, BUY, px(90), 5, GTC, 0));
        r.ok(LP, &limit(M92, BUY, px(84), 100, GTC, 0));
        r.checkpoint("A 10x long 10; MK's fee bid at $90, LP's at $84");

        // ── Block 3: the vehicle, then the crash tick — A's liquidation is quarantined ──
        r.end_block();
        let key = perp_core::keys::account_key(ADMIN);
        assert_eq!(r.open_calls, 0, "the vehicle goes in at a block boundary");
        let saved = r.h.committed.insert(key, (vec![CORRUPT], None)).expect("a committed record");
        r.next_block(T0 + 30);
        r.faults = true;
        let crash = tick(r, M92, px(85), T0 + 30);
        r.faults = false;
        let skips: Vec<(Address, u8, bool)> = rows::<I::SweepItemSkipped>(&crash)
            .iter()
            .map(|e| (e.user, e.kind, e.quarantined))
            .collect();
        let isolated = crate::sweep_skip::SkipKind::IsolatedLiquidation as u8;
        assert_eq!(skips, vec![(A, isolated, true)], "A's attempt rolled back and quarantined");
        assert!(rows::<I::Liquidation>(&crash).is_empty());
        r.end_block();
        r.h.committed.insert(key, saved);
        r.checkpoint("the crash tick: A's liquidation faulted after writing, quarantined");

        // ── Block 4: the record restored — the view lists A, the admin re-arms it ──
        r.next_block(T0 + 33);
        assert_eq!(quarantine(r), (false, false, vec![M92]));
        r.refused(LP, &rearm(M92, 0), "not authorised");
        r.refused(ADMIN, &rearm(99, 0), "rearmLiquidation: unknown market");
        r.refused(ADMIN, &rearm(M92, 2), "rearmLiquidation: invalid kind");
        r.refused(ADMIN, &rearm(M92, 1), "rearmLiquidation: account not quarantined");
        let logs = r.ok(ADMIN, &rearm(M92, 0));
        let e = &rows::<I::LiquidationRearmed>(&logs)[0];
        assert_eq!((e.user, e.marketId, e.kind, e.by), (A, M92, 0, ADMIN));
        assert_eq!(quarantine(r), (false, false, vec![]));
        r.refused(ADMIN, &rearm(M92, 0), "rearmLiquidation: position not quarantined");
        r.checkpoint("the re-arm: refusals, LiquidationRearmed, the view empty");

        // ── Block 5: the next tick judges A normally — liquidated ──
        r.next_block(T0 + 45);
        let logs = tick(r, M92, px(85), T0 + 45);
        assert!(rows::<I::SweepItemSkipped>(&logs).is_empty());
        let liq: Vec<Address> = rows::<I::Liquidation>(&logs).iter().map(|l| l.user).collect();
        assert_eq!(liq, vec![A]);
        assert_eq!(position(r, A, M92).0, 0);
        r.checkpoint("end");
        rec
    }
}
