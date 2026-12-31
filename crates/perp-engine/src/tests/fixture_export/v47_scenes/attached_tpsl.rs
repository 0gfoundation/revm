//! `attached_tpsl` — v47's `placeOrderWithTpsl` / `placeOrderWithTpslSigned`
//! (`docs/perpdex-v47-attached-tpsl-spec.md`): what becomes of an entry's TP/SL, on one market (id
//! 120, a 5x tier, a tick of 5 cents, no market fees). How much of the position the legs are for is
//! `attached_quantity`, what they do afterwards `attached_legs`.
//!
//! While the entry is open its TP/SL are only data on it, filled in part or not. One
//! `OrderTpslResolved` says how they end:
//!
//! * 0 (armed): filled whole by two orders of T, the legs created in the second one's call;
//!   filled whole or in part (IOC) in its own call; cancelled with a part filled. With a
//!   take-profit alone, a stop-loss alone, and both. A FOK that also buys its owner's own ask arms
//!   what it added to the position;
//! * 1 (not filled): cancelled before any fill;
//! * 2 (nothing open): the entry only closed an opposite position; it filled before `modifyOrder`
//!   gave it TP/SL; the position it opened has ended;
//! * 3 (cleared): `cancelAllOrders` and `cancelMarketOrders` (reason 13), for entries with a part
//!   filled and with nothing filled, one of them a plain bid until `modifyOrder` gave it TP/SL; and
//!   the cancel-all of a liquidation, for one with nothing filled;
//! * 4 (removed): both taken off by `modifyOrder`, with 2 filled. The entry gets others, fills 1
//!   more and is cancelled: legs for 1 (0).
//!
//! An entry that a match cancels resolves at the end of that match, not next to its
//! `OrderCancelled`: A's own sale meets it (9), and D's margin does not carry the fill (2). (The
//! third such reason, 3, needs an account frozen with an order left in the book; `batch_faults` has
//! it.)
//!
//! Then the refusals and their order; the signed twin relayed by another EOA, its resend a
//! duplicate, one with another trigger than the signed one, and one refused after the burn; the
//! cap of 32 conditionals, which counts the triggers of open entries, for the next entry, for
//! `placeAlgoOrder` and for `modifyOrder`, where an order's own triggers do not count against it;
//! and the v45 split of an ISOLATED flip's taker fee: F, with a plain bid in the book, has the
//! headroom; G, whose bid carries a stop-loss, and H, whose flipping order carries a take-profit,
//! have not.
use super::*;

const LP: Address = address!("a300000000000000000000000000000000000001");
/// The taker, and the EOA that relays the signed calls.
const T: Address = address!("a300000000000000000000000000000000000002");
/// The entries under test, CROSSED.
const A: Address = address!("a30000000000000000000000000000000000000a");
/// Has API key 0.
const B: Address = address!("a30000000000000000000000000000000000000b");
/// Fills the 32 places.
const C: Address = address!("a30000000000000000000000000000000000000c");
/// ISOLATED at 5x: its entry becomes too expensive for it, and its position is liquidated.
const D: Address = address!("a30000000000000000000000000000000000000d");
/// ISOLATED at 1x with a 1% taker fee: the three flips.
const F: Address = address!("a30000000000000000000000000000000000000e");
const G: Address = address!("a30000000000000000000000000000000000000f");
const H: Address = address!("a300000000000000000000000000000000000010");
const M: u64 = 120;
const FOK: u8 = 2;
const HALTED: u8 = 2;
/// Entries with both triggers that C places: 30 of the 32 conditionals an account may have in one
/// market.
const PAIRS: usize = 15;
const BOTH: u8 = crate::interface::MODIFY_TPSL_SET_TP | crate::interface::MODIFY_TPSL_SET_SL;
/// KEY calls ([`Scene::key`]): one call for every way an entry's TP/SL end here, and the three
/// flips.
pub(in crate::tests) const KEY_CALLS: u64 = 23;

/// `modifyOrder` that keeps the price and the total of `id` and sets both triggers (0 = none).
fn set_tpsl(id: Id, price: u64, total: u64, tp: u64, sl: u64) -> Vec<u8> {
    modifyOrderCall {
        orderId: id.into(),
        price,
        totalQuantity: total,
        tpslMode: BOTH,
        tpTriggerPrice: tp,
        slTriggerPrice: sl,
    }
    .abi_encode()
}

/// `account`'s signed `c` at `(ts, RECV)`, key 0 (126-byte message).
fn signed(
    sk: &SigningKey,
    account: Address,
    c: &placeOrderWithTpslCall,
    ts: u64,
) -> placeOrderWithTpslSignedCall {
    let mut msg = [0u8; 126];
    let mut n = write_signed_header(&mut msg, b"perpdex_v1_tpsl_order", CHAIN_ID);
    n = put(&mut msg, n, account.as_slice());
    n = put(&mut msg, n, &c.marketId.to_be_bytes());
    n = put(&mut msg, n, &[c.side]);
    n = put(&mut msg, n, &c.price.to_be_bytes());
    n = put(&mut msg, n, &c.quantity.to_be_bytes());
    n = put(&mut msg, n, &[c.orderType, c.tif]);
    n = put(&mut msg, n, c.clientOrderId.as_slice());
    n = put(&mut msg, n, &c.tpTriggerPrice.to_be_bytes());
    n = put(&mut msg, n, &c.slTriggerPrice.to_be_bytes());
    n = put(&mut msg, n, &ts.to_be_bytes());
    n = put(&mut msg, n, &RECV.to_be_bytes());
    n = put(&mut msg, n, &[0, c.flags]);
    assert_eq!(n, msg.len(), "the 126-byte layout");
    placeOrderWithTpslSignedCall {
        account,
        marketId: c.marketId,
        side: c.side,
        price: c.price,
        quantity: c.quantity,
        orderType: c.orderType,
        tif: c.tif,
        clientOrderId: c.clientOrderId,
        tpTriggerPrice: c.tpTriggerPrice,
        slTriggerPrice: c.slTriggerPrice,
        timestamp: ts,
        recvWindow: RECV,
        keyId: 0,
        flags: c.flags,
        signature: sk.sign(&msg).to_bytes().to_vec().into(),
    }
}

impl Scene {
    /// T sells `qty` into the bids down to `price`.
    #[track_caller]
    fn sell_into(&mut self, name: &str, price: u64, qty: u64) -> Vec<String> {
        self.place(name, T, &limit(M, SELL, price, qty, IOC, 0)).1
    }

    /// A resting GTC bid of `u` with TP/SL (0 = none).
    #[track_caller]
    fn enter(&mut self, name: &str, u: Address, price: u64, qty: u64, tp: u64, sl: u64) -> Id {
        let (id, rows) = self.place(name, u, &entry(M, BUY, price, qty, tp, sl));
        assert_eq!(rows.len(), 3, "{name} rests whole: {rows:?}");
        assert_eq!(self.tpsl(id), (tp, sl));
        id
    }
}

pub(in crate::tests) fn scenario() -> Recorder {
    let mut s = Scene::new(
        &[M],
        T,
        &[
            (LP, "lp", 1_000_000),
            (T, "t_taker_and_relayer", 100_000),
            (A, "a_entries", 20_000),
            (B, "b_signs", 10_000),
            (C, "c_at_the_cap", 10_000),
            (D, "d_isolated_liquidated", 200),
            (F, "f_flips_beside_a_bid", 5_000),
            (G, "g_flips_beside_an_entry", 5_000),
            (H, "h_flips_by_an_entry", 5_000),
        ],
    );
    let sk = SigningKey::from_bytes(&[0xa3; 32]);

    // ── Block 1: the tick, B's key, D's leverage, the first push ──
    s.change_market(M, |u| u.tickSize = 5);
    let reg = registerApiKeyCall {
        keyId: 0,
        pubkey: FixedBytes(sk.verifying_key().to_bytes()),
        expiry: 0,
    };
    s.r.ok(B, &reg.abi_encode());
    for u in [D, F, G, H] {
        s.r.ok(u, &setMarginTypeCall { marketId: M, marginType: ISOLATED }.abi_encode());
    }
    s.push(M, px(100));
    s.r.ok(D, &setLeverageCall { marketId: M, leverage: 5 }.abi_encode());
    s.r.checkpoint("setup: one market at $100, a tick of 5 cents, money in, B's API key");

    // ── Block 2: what is refused, in the order of the checks, and an entry that rests ──
    //
    // Each refused call has the mistakes that are judged after its own, too.
    s.block(3);
    let bid = |tp, sl| tpsl_order(M, BUY, px(99), 10, tp, sl);
    let reduce_only = |tp, sl| placeOrderWithTpslCall { flags: RO, ..bid(tp, sl) };
    let (off_tick, too_high) = (px(1_000_000) + 1, px(1_000_000) + 5);
    // A buyer at the market, whose take-profit the mark has passed. And a bid above the mark.
    let at_market =
        placeOrderWithTpslCall { price: 0, orderType: 1, tif: IOC, ..bid(px(99), px(101)) };
    let above_mark = |sl| placeOrderWithTpslCall { price: px(102), ..bid(px(110), sl) };
    let ask = tpsl_order(M, SELL, px(101), 10, px(101), px(101));
    for (c, text) in [
        (reduce_only(0, 0), "a take-profit or stop-loss trigger is required"),
        (reduce_only(off_tick, off_tick), "a reduce-only order cannot carry TP/SL"),
        (bid(off_tick, off_tick), "tpTriggerPrice must be a multiple of tickSize"),
        (bid(too_high, off_tick), "tpTriggerPrice exceeds maxPrice"),
        (bid(px(99), off_tick), "slTriggerPrice must be a multiple of tickSize"),
        (bid(px(99), px(101)), "take-profit trigger must be above the order price"),
        (at_market, "take-profit trigger must be above the mark price"),
        (above_mark(px(102)), "stop-loss trigger must be below the order price"),
        (above_mark(px(100)), "stop-loss trigger must be below the mark price"),
        (ask, "take-profit trigger must be below the order price"),
    ] {
        s.refused(A, &c.abi_encode(), &format!("placeOrderWithTpsl: {text}"));
    }
    let (a1, rows) = s.key().place("a1", A, &bid(px(110), px(90)).abi_encode());
    assert_eq!(rows, ["a1 placed 10 @ 99.00", "a1 tpsl 110.00/90.00", "a1 rested 10 @ 99.00"]);
    assert_eq!(s.r.calls.last().unwrap().gas, 600_000);
    let e = &super::rows::<I::OrderTpslAttached>(&s.logs)[0];
    assert_eq!((e.tpAlgoId.0, e.slAlgoId.0), leg_ids(a1), "the ids the legs will have");
    s.r.checkpoint("a1 (TP $110, SL $90) rests at $99, after ten refusals");

    // ── Blocks 3, 4: T fills it in two calls: no leg exists before the last fill ──
    s.block(6);
    let rows = s.sell_into("t1", px(99), 4);
    assert_eq!(rows, ["t1 placed 4 @ 99.00", "t1 x a1 4 @ 99.00", "a holds 4", "t holds -4"]);
    assert_eq!((s.tpsl(a1), s.algos(A, M)), ((px(110), px(90)), vec![]));
    s.r.checkpoint("4 of a1's 10 are filled: its TP/SL are still only data on it");
    s.block(9);
    let rows = s.key().sell_into("t2", px(99), 6);
    let want = [
        "t2 placed 6 @ 99.00",
        "t2 x a1 6 @ 99.00",
        "a holds 10",
        "a1 resolved 10 (0)",
        "a1.tp armed 10 @ 110.00",
        "a1.sl armed 10 @ 90.00",
        "t holds -10",
    ];
    assert_eq!(rows, want);
    assert_eq!((s.tpsl(a1), s.algos(A, M)), ((0, 0), vec!["a1.tp".into(), "a1.sl".into()]));
    s.r.checkpoint("T fills the rest of a1: two legs for 10, created in T's call");

    // ── Block 5: nothing filled; a part, then cancelled; filled at once, whole or in part ──
    s.block(12);
    let a2 = s.enter("a2", A, px(98), 5, px(110), 0);
    assert_eq!(s.key().ok(A, &cancel(M, a2)), ["a2 cancelled (0)", "a2 resolved 0 (1)"]);
    let a3 = s.enter("a3", A, px(98), 5, 0, px(85));
    s.sell_into("t3", px(98), 2);
    let rows = s.key().ok(A, &cancel(M, a3));
    assert_eq!(rows, ["a3 cancelled (0)", "a3 resolved 2 (0)", "a3.sl armed 2 @ 85.00"]);
    s.place("lp1", LP, &limit(M, SELL, px(100), 3, GTC, 0));
    let buy = placeOrderWithTpslCall { price: 0, quantity: 3, orderType: 1, tif: IOC, ..bid(0, 0) };
    let buy = placeOrderWithTpslCall { tpTriggerPrice: px(115), ..buy };
    let (_, rows) = s.key().place("a4", A, &buy.abi_encode());
    let want = [
        "a4 placed 3 @ 0.00",
        "a4 tpsl 115.00/0.00",
        "a4 x lp1 3 @ 100.00",
        "lp holds -3",
        "a holds 15",
        "a4 resolved 3 (0)",
        "a4.tp armed 3 @ 115.00",
    ];
    assert_eq!(rows, want);
    s.place("lp2", LP, &limit(M, SELL, px(101), 2, GTC, 0));
    let ioc = tpsl_order(M, BUY, px(101), 5, px(115), px(85));
    let ioc = placeOrderWithTpslCall { tif: IOC, flags: EXPIRE_TAKER, ..ioc };
    let (_, rows) = s.key().place("a5", A, &ioc.abi_encode());
    let want = [
        "a5 placed 5 @ 101.00",
        "a5 tpsl 115.00/85.00",
        "a5 x lp2 2 @ 101.00",
        "lp holds -5",
        "a holds 17",
        "a5 expired 2+3 (0)",
        "a5 resolved 2 (0)",
        "a5.tp armed 2 @ 115.00",
        "a5.sl armed 2 @ 85.00",
    ];
    assert_eq!(rows, want);
    for leg in super::rows::<I::AlgoOrderPlaced>(&s.logs) {
        let stored = s.r.view(&getAlgoOrderCall { algoId: leg.algoId });
        let modes = (leg.flags, stored.selfTradePreventionMode);
        assert_eq!(modes, (EXPIRE_TAKER | RO, 1), "both legs have a5's STP mode");
    }
    assert_eq!(s.algos(A, M), ["a1.tp", "a1.sl", "a3.sl", "a4.tp", "a5.tp", "a5.sl"]);
    s.r.checkpoint("A long 17: a2 cancelled unfilled, a3 with 2 filled; a4 and a5 filled at once");

    // ── Block 6: fills that the TP/SL do not protect ──
    //
    // a6 sells 5 of the long: it opened nothing. a7 had filled 2 before it got TP/SL. a8 filled 2,
    // lost its TP/SL, got others and filled 1: only that counts.
    s.block(15);
    s.place("lp3", LP, &limit(M, BUY, px(99), 5, GTC, 0));
    let (_, rows) = s.key().place("a6", A, &entry(M, SELL, px(99), 5, px(85), px(112)));
    let want = [
        "a6 placed 5 @ 99.00",
        "a6 tpsl 85.00/112.00",
        "a6 x lp3 5 @ 99.00",
        "lp holds 0",
        "a holds 12",
        "a6 resolved 0 (2)",
    ];
    assert_eq!(rows, want);
    let (a7, _) = s.place("a7", A, &limit(M, BUY, px(98), 5, GTC, 0));
    s.sell_into("t4", px(98), 2);
    let rows = s.ok(A, &set_tpsl(a7, px(98), 5, px(110), px(85)));
    assert_eq!((rows, s.tpsl(a7)), (vec!["a7 tpsl 110.00/85.00".into()], (px(110), px(85))));
    assert_eq!(s.key().ok(A, &cancel(M, a7)), ["a7 cancelled (0)", "a7 resolved 0 (2)"]);
    let a8 = s.enter("a8", A, px(98), 5, px(110), px(85));
    s.sell_into("t5", px(98), 2);
    let rows = s.key().ok(A, &set_tpsl(a8, px(98), 5, 0, 0));
    assert_eq!((rows, s.tpsl(a8)), (vec!["a8 resolved 0 (4)".into()], (0, 0)));
    let rows = s.ok(A, &set_tpsl(a8, px(98), 5, px(111), px(84)));
    assert_eq!(rows, ["a8 tpsl 111.00/84.00"]);
    s.sell_into("t6", px(98), 1);
    let rows = s.key().ok(A, &cancel(M, a8));
    let want = [
        "a8 cancelled (0)",
        "a8 resolved 1 (0)",
        "a8.tp armed 1 @ 111.00",
        "a8.sl armed 1 @ 84.00",
    ];
    assert_eq!(rows, want);

    // ── Block 7: the position of an open entry ends ──
    let a9 = s.enter("a9", A, px(98), 8, px(110), px(85));
    s.sell_into("t7", px(98), 3);
    s.r.checkpoint("a6 and a7 had nothing to protect, a8 its last fill; a9 rests, 3 of 8 filled");
    s.block(18);
    s.place("lp4", LP, &limit(M, BUY, px(99), 20, GTC, 0));
    let (_, rows) = s.key().place("a10", A, &market(M, SELL, 20, RO));
    let want = [
        "a10 placed 20 @ 0.00",
        "a10 x lp4 20 @ 99.00",
        "lp holds 20",
        "a1.tp ended (11)",
        "a1.sl ended (11)",
        "a3.sl ended (11)",
        "a4.tp ended (11)",
        "a5.tp ended (11)",
        "a5.sl ended (11)",
        "a8.tp ended (11)",
        "a8.sl ended (11)",
        "a holds 0",
    ];
    assert_eq!(rows, want);
    assert_eq!(s.tpsl(a9), (px(110), px(85)), "the entry goes on");
    s.place("lp5", LP, &limit(M, SELL, px(100), 4, GTC, 0));
    s.place("a11", A, &market(M, BUY, 4, 0));
    let rows = s.key().ok(A, &cancel(M, a9));
    assert_eq!(rows, ["a9 cancelled (0)", "a9 resolved 0 (2)"], "not a stop for a11's long");
    s.r.checkpoint("A sold its 20 (every leg ends), is long 4 again; a9's 3 belonged to the first");

    // ── Block 8: an entry its owner's own order meets, and a FOK through its owner's own ask ──
    s.block(21);
    s.enter("a12", A, px(99), 10, px(110), px(85));
    s.sell_into("t8", px(99), 4);
    s.place("lp6", LP, &limit(M, BUY, cents(98, 50), 1, GTC, 0));
    let (_, rows) = s.key().place("a13", A, &limit(M, SELL, cents(98, 50), 1, IOC, 0));
    let want = [
        "a13 placed 1 @ 98.50",
        "a12 cancelled (9)",
        "a13 x lp6 1 @ 98.50",
        "lp holds 17",
        "a12 resolved 4 (0)",
        "a12.tp armed 4 @ 110.00",
        "a12.sl armed 4 @ 85.00",
        "a holds 7",
    ];
    assert_eq!(rows, want);
    s.place("a14", A, &limit(M, SELL, px(101), 10, GTC, 0));
    s.place("lp7", LP, &limit(M, SELL, px(101), 10, GTC, 0));
    let fok = tpsl_order(M, BUY, px(101), 20, px(110), px(85));
    let fok = placeOrderWithTpslCall { tif: FOK, ..fok };
    let (_, rows) = s.key().place("a15", A, &fok.abi_encode());
    let want = [
        "a15 placed 20 @ 101.00",
        "a15 tpsl 110.00/85.00",
        "a15 x a14 10 @ 101.00",
        "a holds -3",
        "a15 x lp7 10 @ 101.00",
        "lp holds 7",
        "a holds 17",
        "a15 resolved 10 (0)", // 17 less the 7 it held
        "a15.tp armed 10 @ 110.00",
        "a15.sl armed 10 @ 85.00",
    ];
    assert_eq!(rows, want);
    assert_eq!(s.algos(A, M), ["a12.tp", "a12.sl", "a15.tp", "a15.sl"], "it passed through zero");
    s.r.checkpoint("a12 met by A's own sale, legs for 4 at its end; the FOK a15, legs for 10");

    // ── Block 9: cancelAllOrders makes no legs ──
    s.block(24);
    s.enter("a16", A, px(98), 6, px(110), px(85));
    let (a17, _) = s.place("a17", A, &limit(M, BUY, px(97), 1, GTC, 0));
    assert_eq!(s.ok(A, &set_tpsl(a17, px(97), 1, px(110), 0)), ["a17 tpsl 110.00/0.00"]);
    s.sell_into("t9", px(98), 2);
    let rows = s.key().ok(A, &cancel_all(M));
    let want = [
        "a16 cancelled (0)",
        "a16 resolved 0 (3)", // 2 had filled
        "a17 cancelled (0)",
        "a17 resolved 0 (3)",
        "a12.tp ended (0)",
        "a12.sl ended (0)",
        "a15.tp ended (0)",
        "a15.sl ended (0)",
    ];
    assert_eq!(rows, want);
    s.r.checkpoint("cancelAllOrders: no legs for a16, 2 filled, nor for a17; the older ones go");

    // ── Block 10: signed by B, relayed by T ──
    s.block(27);
    let ts = T0 + 27;
    let b1 = signed(&sk, B, &tpsl_order(M, SELL, px(101), 4, px(92), px(108)), ts);
    let (id, rows) = s.key().place("b1", T, &b1.abi_encode());
    assert_eq!(rows, ["b1 placed 4 @ 101.00", "b1 tpsl 92.00/108.00", "b1 rested 4 @ 101.00"]);
    assert_eq!(id, primitives::keccak256(&b1.signature).0);
    let duplicate = "placeOrderWithTpslSigned: duplicate signature (already submitted)";
    s.refused(T, &b1.abi_encode(), duplicate);
    let forged = placeOrderWithTpslSignedCall { slTriggerPrice: px(109), ..b1 };
    let unsigned = "placeOrderWithTpslSigned: signature verification failed";
    s.refused(T, &forged.abi_encode(), unsigned);
    let wrong_side = signed(&sk, B, &tpsl_order(M, SELL, px(101), 4, px(102), 0), ts).abi_encode();
    let below = "placeOrderWithTpsl: take-profit trigger must be below the order price";
    s.refused(T, &wrong_side, below);
    s.refused(T, &wrong_side, duplicate);
    let (_, rows) = s.key().place("t10", T, &limit(M, BUY, px(101), 4, IOC, 0));
    let want = [
        "t10 placed 4 @ 101.00",
        "t10 x b1 4 @ 101.00",
        "b holds -4",
        "b1 resolved 4 (0)",
        "b1.tp armed 4 @ 92.00",
        "b1.sl armed 4 @ 108.00",
        "t holds -22",
    ];
    assert_eq!(rows, want);
    s.r.checkpoint("B's signed ask, filled: a short's legs, the take-profit under the mark");

    // ── Block 11: three ISOLATED flips, 10 short to 2 long, and who pays the 12 USDC fee ──
    //
    // The new long's 200 of margin pays its share, 12 x 200 / 1200 = 2, and the wallet the rest,
    // unless the account has a conditional, or an entry that can become one, the flipping order
    // itself included: then the margin pays all 12.
    s.block(30);
    for (name, u) in [("f", F), ("g", G), ("h", H)] {
        s.place(&format!("lp_{name}1"), LP, &limit(M, BUY, px(100), 10, GTC, 0));
        s.place(&format!("{name}1"), u, &market(M, SELL, 10, 0));
        let fee = setUserFeeRatesCall { user: u, makerFeePpm: 0, takerFeePpm: 10_000 };
        s.r.ok(ADMIN, &fee.abi_encode());
    }
    s.place("f2", F, &limit(M, BUY, px(90), 1, GTC, 0));
    s.enter("g2", G, px(90), 1, 0, px(80));
    let plain = limit(M, BUY, px(100), 12, IOC, 0);
    let carries_tp = tpsl_order(M, BUY, px(100), 12, px(110), 0);
    let carries_tp = placeOrderWithTpslCall { tif: IOC, ..carries_tp }.abi_encode();
    for (name, u, flip, margin, wallet) in [
        ("f", F, &plain, 198, 4_790),
        ("g", G, &plain, 188, 4_800),
        ("h", H, &carries_tp, 188, 4_800),
    ] {
        s.place(&format!("lp_{name}2"), LP, &limit(M, SELL, px(100), 12, GTC, 0));
        s.key().place(&format!("{name}3"), u, flip);
        let p = s.r.view(&getPositionCall { user: u, marketId: M });
        assert_eq!((p.amount, p.margin), (2, margin * USD as i64), "{name}");
        assert_eq!(s.wallet(u), wallet * i128::from(USD), "{name}");
    }
    let want = [
        "h3 placed 12 @ 100.00",
        "h3 tpsl 110.00/0.00",
        "h3 x lp_h2 12 @ 100.00",
        "lp holds 1",
        "h holds 2",
        "h3 resolved 2 (0)", // of the 12 it bought
        "h3.tp armed 2 @ 110.00",
    ];
    assert_eq!(s.trace(), want);
    s.r.checkpoint("F, G, H from 10 short to 2 long: only F, without a trigger, has the headroom");

    // ── Block 12: 32 conditionals, 31 of them the triggers of entries that rest ──
    s.block(33);
    for n in 1..=PAIRS {
        s.enter(&format!("c{n}"), C, px(90), 1, px(110), px(80));
    }
    let stop = |trigger| algo(M, STOP_MARKET, SELL, trigger, 0, 1, RO);
    s.place("c_stop", C, &stop(px(80)));
    let full = |f| format!("{f}: too many open conditional orders in this market");
    s.refused(C, &entry(M, BUY, px(90), 1, px(110), px(80)), &full("placeOrderWithTpsl"));
    s.enter("c16", C, px(90), 1, px(110), 0);
    s.refused(C, &entry(M, BUY, px(90), 1, 0, px(80)), &full("placeOrderWithTpsl"));
    s.refused(C, &stop(px(81)), &full("placeAlgoOrder"));
    let (c17, _) = s.place("c17", C, &limit(M, BUY, px(90), 1, GTC, 0));
    s.refused(C, &set_tpsl(c17, px(90), 1, px(110), 0), &full("placeOrderWithTpsl"));
    let c1 = s.id("c1");
    let rows = s.ok(C, &set_tpsl(c1, px(90), 1, px(111), px(80)));
    assert_eq!(rows, ["c1 tpsl 111.00/80.00"], "in the two places it has");
    assert_eq!(s.algos(C, M), ["c_stop"], "one conditional exists");
    s.enter("a18", A, px(91), 3, px(110), px(85));
    s.sell_into("t11", px(91), 1);
    s.r.checkpoint("C: 15 entries with two triggers, one with one, one stop; a18, 1 of 3 filled");

    // ── Block 13: the market is cleared ──
    s.block(36);
    let status = |status| setMarketStatusCall { marketId: M, status }.abi_encode();
    s.r.ok(ADMIN, &status(HALTED));
    let rows = s.key().ok(ADMIN, &cancelMarketOrdersCall { marketId: M }.abi_encode());
    let mut want = vec!["f2 cancelled (13)".into()];
    for e in std::iter::once("g2".into()).chain((1..=PAIRS + 1).map(|n| format!("c{n}"))) {
        want.extend([format!("{e} cancelled (13)"), format!("{e} resolved 0 (3)")]);
    }
    want.push("c17 cancelled (13)".into());
    want.extend(["a18 cancelled (13)", "a18 resolved 0 (3)"].map(Into::into));
    want.extend(["b1.sl", "h3.tp", "b1.tp", "c_stop"].map(|leg| format!("{leg} ended (13)")));
    assert_eq!(rows, want);
    s.r.ok(ADMIN, &status(0));

    // ── Blocks 14 to 17: a maker that cannot afford its entry any more, then its liquidation ──
    //
    // 1 of d1 fills at $95; its $19 of margin and $1 more hold it at a mark of $84. 2 more at $95
    // would not be held: d1 is cancelled where T meets it, and resolves for the 1 when T has filled
    // LP's bid too. At $78 D is liquidated, which clears d2 and the legs.
    s.block(39);
    s.enter("d1", D, px(95), 4, px(130), px(50));
    s.enter("d2", D, px(60), 1, 0, px(50));
    s.sell_into("t12", px(95), 1);
    let add = addPositionMarginCall { marketId: M, amount: USD };
    s.r.ok(D, &add.abi_encode());
    s.r.checkpoint("the market cleared (13); D long 1 from d1, at 5x with $1 more, and d2 below");
    s.block(45);
    assert_eq!(s.push(M, px(84)), ["mark 120 84.00"]);
    s.place("lp8", LP, &limit(M, BUY, px(94), 2, GTC, 0));
    let rows = s.key().sell_into("t13", px(94), 2);
    let want = [
        "t13 placed 2 @ 94.00",
        "d1 cancelled (2)",
        "t13 x lp8 2 @ 94.00",
        "lp holds 3",
        "d1 resolved 1 (0)",
        "d1.tp armed 1 @ 130.00",
        "d1.sl armed 1 @ 50.00",
        "t holds -26",
    ];
    assert_eq!(rows, want);
    s.r.checkpoint("D's margin does not carry another fill at $95: d1 cancelled in T's match (2)");
    s.block(60);
    s.place("lp9", LP, &limit(M, BUY, px(77), 1, GTC, 0));
    let rows = s.key().push(M, px(78));
    let want = [
        "d2 cancelled (3)",
        "d2 resolved 0 (3)",
        "d1.tp ended (3)",
        "d1.sl ended (3)",
        "? placed 1 @ 0.00",
        "? x lp9 1 @ 77.00",
        "lp holds 4",
        "d holds 0",
        "d liquidated 1",
        "mark 120 78.00",
    ];
    assert_eq!(rows, want);
    s.finish(KEY_CALLS)
}
