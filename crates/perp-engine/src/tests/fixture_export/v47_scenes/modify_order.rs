//! `modify_order` — v47's `modifyOrder` / `modifyOrderSigned`
//! (`docs/perpdex-v47-modify-order-spec.md`) on one market (id 100, a 5x tier, 200 / 500 ppm fees):
//! an order keeps its id, its fills and its TP/SL while its price, its total or its TP/SL change.
//!
//! * a move to another price, and back to the end of the queue it had left; the quantity as a
//!   TOTAL up and down at the unchanged price, last in the queue each time, as the next fill shows;
//!   a total below what has filled, which ends the order at a price nobody looks at;
//! * a crossing move that fills in part and rests, and the next one, which fills the order;
//! * the maker fee rate and the assuming price of the move, not of the placement;
//! * TP/SL: one trigger changed in place (no `OrderModified`, the place in the queue kept: the next
//!   taker meets the order first), both kept over a move, one replaced in a move, both removed; a
//!   total equal to the fills while the market is HALTED, with another stop-loss in the same call,
//!   and the legs that come out of it (refused with a take-profit under the mark);
//! * refusals, each with the order where it was: those that need only the arguments or the target,
//!   a trigger on the wrong side of the new price, a PostOnly order that would cross, a halted
//!   market, the reduce-only capacity, an available balance that stays below zero, and self-trade
//!   prevention ending the order before a fill (after one it is accepted);
//! * reduce-only orders: cut to the position, evicted by a move of the owner's own order in front
//!   of them (7), and evicted (5) from a maker by a stranger's move. A reduce-only order nearer
//!   the mark than the maker's other one would be filled first, so this one stands below the price
//!   band, which `updateMarket` narrows for the move;
//! * `modifyOrderSigned` relayed by an EOA: one that brings TP/SL, its resend a duplicate, one
//!   refused after the burn, and one that crosses and fills an ISOLATED account's order whole, the
//!   legs for all it opened;
//! * a sub-account's order through `asSubAccount`, which its master cannot modify directly;
//! * the child of a fired limit stop, filled in part when it fired, moved twice.
use super::*;

const LP: Address = address!("a000000000000000000000000000000000000001");
/// The taker, and the EOA that relays the signed calls and sends the recorded getters.
const T: Address = address!("a000000000000000000000000000000000000002");
/// The orders under test, and the master of the sub-account.
const A: Address = address!("a00000000000000000000000000000000000000a");
/// ISOLATED, with API key 0.
const B: Address = address!("a00000000000000000000000000000000000000b");
/// Long: reduce-only orders, the evicted one among them, and the limit stop.
const C: Address = address!("a00000000000000000000000000000000000000c");
/// Holds nearly all the position its wallet allows at 5x.
const N: Address = address!("a00000000000000000000000000000000000000d");
const M: u64 = 100;
const SET_TP: u8 = crate::interface::MODIFY_TPSL_SET_TP;
const SET_SL: u8 = crate::interface::MODIFY_TPSL_SET_SL;
const HALTED: u8 = 2;
const E_CAPACITY: &str = "modifyOrder: reduce-only capacity is smaller than the order";
const E_MARGIN: &str =
    "placeOrder: -2019 Margin is insufficient. The available balance does not cover the order";
/// KEY calls ([`Scene::key`]): every accepted modify that is not the repeat of another one's path.
pub(in crate::tests) const KEY_CALLS: u64 = 24;

/// [`to`] with a new take-profit (0 = none).
fn tp(c: modifyOrderCall, trigger: u64) -> modifyOrderCall {
    modifyOrderCall { tpslMode: c.tpslMode | SET_TP, tpTriggerPrice: trigger, ..c }
}

/// [`to`] with a new stop-loss (0 = none).
fn sl(c: modifyOrderCall, trigger: u64) -> modifyOrderCall {
    modifyOrderCall { tpslMode: c.tpslMode | SET_SL, slTriggerPrice: trigger, ..c }
}

/// `account`'s signed `c` at `(ts, RECV)`, key 0 (134-byte message).
fn signed(sk: &SigningKey, account: Address, c: &modifyOrderCall, ts: u64) -> Vec<u8> {
    let mut msg = [0u8; 134];
    let mut n = write_signed_header(&mut msg, b"perpdex_v1_single_modify", CHAIN_ID);
    n = put(&mut msg, n, account.as_slice());
    n = put(&mut msg, n, c.orderId.as_slice());
    n = put(&mut msg, n, &c.price.to_be_bytes());
    n = put(&mut msg, n, &c.totalQuantity.to_be_bytes());
    n = put(&mut msg, n, &[c.tpslMode]);
    n = put(&mut msg, n, &c.tpTriggerPrice.to_be_bytes());
    n = put(&mut msg, n, &c.slTriggerPrice.to_be_bytes());
    n = put(&mut msg, n, &ts.to_be_bytes());
    n = put(&mut msg, n, &RECV.to_be_bytes());
    n = put(&mut msg, n, &[0]);
    assert_eq!(n, msg.len(), "the 134-byte layout");
    modifyOrderSignedCall {
        account,
        orderId: c.orderId,
        price: c.price,
        totalQuantity: c.totalQuantity,
        tpslMode: c.tpslMode,
        tpTriggerPrice: c.tpTriggerPrice,
        slTriggerPrice: c.slTriggerPrice,
        timestamp: ts,
        recvWindow: RECV,
        keyId: 0,
        signature: sk.sign(&msg).to_bytes().to_vec().into(),
    }
    .abi_encode()
}

impl Scene {
    /// `u` modifies an order of its own: a flat price in gas, and nothing returned.
    #[track_caller]
    fn modify(&mut self, u: Address, c: &modifyOrderCall) -> Vec<String> {
        let rows = self.ok(u, &c.abi_encode());
        let call = self.r.calls.last().unwrap();
        assert_eq!((call.gas, call.ret.len()), (680_000, 0));
        rows
    }

    /// A resting GTC order.
    #[track_caller]
    fn rest(&mut self, name: &str, u: Address, side: u8, price: u64, qty: u64, flags: u8) -> Id {
        let (id, rows) = self.place(name, u, &limit(M, side, price, qty, GTC, flags));
        assert_eq!(rows.len(), 2, "{name} rests whole: {rows:?}");
        id
    }

    /// The taker trades `qty` within `price`; `(maker order, quantity)` of each fill.
    #[track_caller]
    fn take(&mut self, name: &str, side: u8, price: u64, qty: u64) -> Vec<(String, u64)> {
        self.place(name, T, &limit(M, side, price, qty, IOC, 0));
        let fills = rows::<I::Trade>(&self.logs);
        fills.iter().map(|f| (self.names[&f.makerOrderId.0].clone(), f.quantity)).collect()
    }
}

fn fills(expected: &[(&str, u64)]) -> Vec<(String, u64)> {
    expected.iter().map(|(n, q)| (n.to_string(), *q)).collect()
}

pub(in crate::tests) fn scenario() -> Recorder {
    let mut s = Scene::new(
        &[M],
        T,
        &[
            (LP, "lp", 1_000_000),
            (T, "t_taker_and_relayer", 100_000),
            (A, "a_modifies", 20_000),
            (B, "b_isolated_signs", 10_000),
            (C, "c_reduce_only_and_limit_stop", 10_000),
            (N, "n_short_of_margin", 1_000),
        ],
    );
    let sk = SigningKey::from_bytes(&[0xb7; 32]);

    // ── Block 1: the fees, B's key, A's sub-account, the first push ──
    let fees = setMarketFeeRatesCall { marketId: M, makerFeePpm: 200, takerFeePpm: 500 };
    s.r.ok(ADMIN, &fees.abi_encode());
    s.r.ok(B, &setMarginTypeCall { marketId: M, marginType: ISOLATED }.abi_encode());
    let reg = registerApiKeyCall {
        keyId: 0,
        pubkey: FixedBytes(sk.verifying_key().to_bytes()),
        expiry: 0,
    };
    s.r.ok(B, &reg.abi_encode());
    s.r.ok(A, &createSubAccountCall { name: "desk".into() }.abi_encode());
    let sub = createSubAccountCall::abi_decode_returns(&s.r.last_ret).unwrap();
    s.r.actor(sub, "s_sub_account_of_a");
    let give = internalTransferCall { to: sub, fromWallet: 1, toWallet: 1, amount: 5_000 * USD };
    s.r.ok(A, &give.abi_encode());
    s.push(M, px(100));
    s.r.ok(N, &setLeverageCall { marketId: M, leverage: 5 }.abi_encode());
    s.r.checkpoint("setup: one market at $100, money in, B's API key, A's sub-account");

    // ── Block 2: an order leaves for another price ──
    s.block(3);
    s.rest("lp1", LP, BUY, px(99), 3, 0);
    let client = FixedBytes([0xc1; 16]);
    let with_client_id = placeOrderCall {
        clientOrderId: client,
        ..placeOrderCall::abi_decode(&limit(M, BUY, px(99), 5, GTC, 0)).unwrap()
    };
    let (a1, _) = s.place("a1", A, &with_client_id.abi_encode());
    assert_eq!(rows::<I::OrderRested>(&s.logs)[0].clientOrderId, client);
    s.rest("lp2", LP, BUY, px(99), 2, 0);
    let same = to(a1, px(99), 5);
    s.refused(A, &to([9; 32], px(98), 5).abi_encode(), "modifyOrder: order not found");
    s.refused(LP, &to(a1, px(98), 5).abi_encode(), "modifyOrder: not owner");
    s.refused(A, &same.abi_encode(), "modifyOrder: nothing to change");
    s.refused(A, &to(a1, px(99), 0).abi_encode(), "modifyOrder: totalQuantity must be > 0");
    let mode_4 = modifyOrderCall { tpslMode: 4, ..same.clone() };
    s.refused(A, &mode_4.abi_encode(), "modifyOrder: invalid tpslMode");
    let no_bit = modifyOrderCall { tpslMode: SET_SL, tpTriggerPrice: px(110), ..same };
    s.refused(A, &no_bit.abi_encode(), "modifyOrder: a trigger price needs its tpslMode bit");
    assert_eq!(s.queue(M, BUY, px(99)), ["lp1", "a1", "lp2"], "no refusal cost a1 its place");
    let moved = s.key().modify(A, &to(a1, cents(98, 50), 5));
    assert_eq!(moved, ["a1 modified 0/5 @ 98.50", "a1 rested 5 @ 98.50"]);
    assert!(rows::<I::OrderRested>(&s.logs)[0].clientOrderId.is_zero(), "it is not stored");
    assert_eq!(s.queue(M, BUY, px(99)), ["lp1", "lp2"]);
    assert_eq!(s.queue(M, BUY, cents(98, 50)), ["a1"]);
    s.r.checkpoint("a1 moved from $99 to $98.50, after six refusals that left it in its place");

    // ── Block 3: and comes back, behind the order that had been behind it ──
    s.block(6);
    let moved = s.key().modify(A, &to(a1, px(99), 5));
    assert_eq!(moved, ["a1 modified 0/5 @ 99.00", "a1 rested 5 @ 99.00"]);
    assert_eq!(s.queue(M, BUY, cents(98, 50)), [""; 0]);
    assert_eq!(s.queue(M, BUY, px(99)), ["lp1", "lp2", "a1"]);
    assert_eq!(s.take("t1", SELL, px(99), 4), fills(&[("lp1", 3), ("lp2", 1)]));
    s.r.checkpoint("a1 back at $99, last in the queue: a taker of 4 does not reach it");

    // ── Block 4: the quantity is the order's total, whatever it has filled ──
    s.block(9);
    assert_eq!(s.take("t2", SELL, px(99), 3), fills(&[("lp2", 1), ("a1", 2)]));
    s.rest("lp3", LP, BUY, px(99), 2, 0);
    let moved = s.modify(A, &to(a1, px(99), 8));
    assert_eq!(moved, ["a1 modified 2/8 @ 99.00", "a1 rested 6 @ 99.00"]);
    assert_eq!(s.queue(M, BUY, px(99)), ["lp3", "a1"]);

    // ── Block 5: less of it, at the same price, loses its place all the same ──
    s.block(12);
    s.rest("lp4", LP, BUY, px(99), 1, 0);
    assert_eq!(s.queue(M, BUY, px(99)), ["lp3", "a1", "lp4"]);
    let moved = s.key().modify(A, &to(a1, px(99), 4));
    assert_eq!(moved, ["a1 modified 2/4 @ 99.00", "a1 rested 2 @ 99.00"]);
    assert_eq!(s.queue(M, BUY, px(99)), ["lp3", "lp4", "a1"]);
    assert_eq!(s.take("t3", SELL, px(99), 4), fills(&[("lp3", 2), ("lp4", 1), ("a1", 1)]));
    assert_eq!(s.order(a1), (4, 3, px(99)));
    s.r.checkpoint("a1's total from 5 to 8, then to 4: last in the queue each time, 3 of 4 filled");

    // ── Block 6: a total below the fills ends the order; a move that crosses ──
    s.block(15);
    let ended = s.key().modify(A, &to(a1, 0, 2));
    assert_eq!(ended, ["a1 cancelled (0)"], "3 have filled; the price is not looked at");
    assert_eq!(s.amount(A, M), 3);
    s.refused(A, &to(a1, px(99), 9).abi_encode(), "modifyOrder: order not found");
    let a2 = s.rest("a2", A, BUY, px(98), 5, 0);
    s.rest("lp5", LP, SELL, px(101), 2, 0);
    s.rest("lp6", LP, SELL, px(102), 2, 0);
    let moved = s.key().modify(A, &to(a2, px(101), 5));
    let want = [
        "a2 modified 0/5 @ 101.00",
        "a2 x lp5 2 @ 101.00",
        "lp holds 6",
        "a holds 5",
        "a2 rested 3 @ 101.00",
    ];
    assert_eq!(moved, want);
    assert_eq!(s.queue(M, BUY, px(98)), [""; 0]);
    assert_eq!(s.queue(M, BUY, px(101)), ["a2"]);
    s.r.checkpoint("a1 ended by a total of 2 with 3 filled; a2 across the book: 2 filled, 3 rest");

    // ── Block 7: a move that fills the rest: no terminal row ──
    s.block(18);
    let moved = s.key().modify(A, &to(a2, px(102), 4));
    let want =
        ["a2 modified 2/4 @ 102.00", "a2 x lp6 2 @ 102.00", "lp holds 4", "a holds 7"];
    assert_eq!(moved, want);
    s.refused(A, &to(a2, px(102), 9).abi_encode(), "modifyOrder: order not found");
    assert_eq!(s.queue(M, BUY, px(101)), [""; 0]);
    assert_eq!(s.queue(M, BUY, px(102)), [""; 0]);

    // The maker rate is that of the move; so is a sell's assuming price.
    let a3 = s.rest("a3", A, BUY, px(97), 4, 0);
    let rates = setUserFeeRatesCall { user: A, makerFeePpm: 100, takerFeePpm: 300 };
    s.r.ok(ADMIN, &rates.abi_encode());
    let wallet = s.wallet(A);
    s.take("t4", SELL, px(97), 1);
    assert_eq!(rows::<I::Trade>(&s.logs)[0].makerFee, 19_400, "$97 at 200 ppm, as it was placed");
    s.key().modify(A, &to(a3, cents(96, 50), 4));
    s.take("t5", SELL, cents(96, 50), 1);
    assert_eq!(rows::<I::Trade>(&s.logs)[0].makerFee, 9_650, "$96.50 at 100 ppm, as it was moved");
    assert_eq!(s.wallet(A), wallet - 19_400 - 9_650, "both add to A's long: only the fees leave");
    let a4 = s.rest("a4", A, SELL, px(103), 2, 0);
    assert_eq!(rows::<I::OrderRested>(&s.logs)[0].assumingPrice, px(103));
    s.modify(A, &to(a4, cents(99, 90), 2));
    assert_eq!(rows::<I::OrderRested>(&s.logs)[0].assumingPrice, px(100), "the mark, above it");
    s.r.checkpoint("a2 filled by its second move; a3 at the maker rate of its move; a4, a sell");

    // ── Block 8: only the take-profit changes: in place, the next taker still meets a5 first ──
    s.block(21);
    assert_eq!(s.ok(A, &cancel_all(M)), ["a3 cancelled (0)", "a4 cancelled (0)"]);
    s.rest("lp7", LP, BUY, px(98), 1, 0);
    let (a5, rows) = s.place("a5", A, &entry(M, BUY, px(98), 4, px(110), px(90)));
    assert_eq!(rows, ["a5 placed 4 @ 98.00", "a5 tpsl 110.00/90.00", "a5 rested 4 @ 98.00"]);
    s.rest("lp8", LP, BUY, px(98), 2, 0);
    let wrong_side = "placeOrderWithTpsl: take-profit trigger must be above the order price";
    s.refused(A, &to(a5, px(111), 4).abi_encode(), wrong_side);
    let changed = s.key().modify(A, &tp(to(a5, px(98), 4), px(112)));
    assert_eq!(changed, ["a5 tpsl 112.00/90.00"]);
    assert_eq!(s.queue(M, BUY, px(98)), ["lp7", "a5", "lp8"]);
    assert_eq!(s.take("t6", SELL, px(98), 3), fills(&[("lp7", 1), ("a5", 2)]));
    s.r.checkpoint("a5's take-profit from $110 to $112 in place: a5 fills before lp8");

    // ── Blocks 9, 10: a move keeps both triggers; the next one replaces the stop-loss ──
    s.block(24);
    let moved = s.key().modify(A, &to(a5, px(97), 6));
    assert_eq!(moved, ["a5 modified 2/6 @ 97.00", "a5 rested 4 @ 97.00"], "no TP/SL row");
    assert_eq!(s.tpsl(a5), (px(112), px(90)));
    assert_eq!(s.algos(A, M), [""; 0], "no leg while it rests");
    assert_eq!(s.queue(M, BUY, px(98)), ["lp8"]);
    assert_eq!(s.queue(M, BUY, px(97)), ["a5"]);
    s.block(27);
    let moved = s.key().modify(A, &sl(to(a5, cents(97, 50), 5), px(91)));
    let want = ["a5 modified 2/5 @ 97.50", "a5 tpsl 112.00/91.00", "a5 rested 3 @ 97.50"];
    assert_eq!(moved, want);
    assert_eq!(s.queue(M, BUY, px(97)), [""; 0]);
    assert_eq!(s.queue(M, BUY, cents(97, 50)), ["a5"]);

    // ── … and a total equal to the fills ends it, also on a halted market ──
    let status = |status| setMarketStatusCall { marketId: M, status }.abi_encode();
    s.r.ok(ADMIN, &status(HALTED));
    let in_place = tp(to(a5, cents(97, 50), 5), px(113));
    s.refused(A, &in_place.abi_encode(), "modifyOrder: market halted");
    s.refused(A, &to(a5, px(97), 5).abi_encode(), "placeOrder: market halted");
    // $99 is above the order's price, $97.50, but a leg is judged by the mark, $100.
    let ends = to(a5, cents(97, 50), 2);
    let due = "placeOrderWithTpsl: take-profit trigger must be above the mark price";
    s.refused(A, &tp(ends.clone(), px(99)).abi_encode(), due);
    let ended = s.key().modify(A, &sl(ends, px(92)));
    let want = [
        "a5 tpsl 112.00/92.00",
        "a5 cancelled (0)",
        "a5 resolved 2 (0)",
        "a5.tp armed 2 @ 112.00",
        "a5.sl armed 2 @ 92.00",
    ];
    assert_eq!(ended, want);
    assert_eq!((s.tpsl(a5), s.algos(A, M)), ((0, 0), vec!["a5.tp".into(), "a5.sl".into()]));
    s.r.ok(ADMIN, &status(0));
    s.refused(A, &to(leg_ids(a5).0, px(97), 2).abi_encode(), "modifyOrder: order not modifiable");
    // Both triggers of another entry removed: outcome 4, and nothing more when it is cancelled.
    let (a6, _) = s.place("a6", A, &entry(M, BUY, px(96), 3, px(110), px(90)));
    let removed = s.key().modify(A, &sl(tp(to(a6, px(96), 3), 0), 0));
    assert_eq!((removed, s.tpsl(a6)), (vec!["a6 resolved 0 (4)".into()], (0, 0)));
    assert_eq!(s.ok(A, &cancel(M, a6)), ["a6 cancelled (0)"]);
    s.r.checkpoint("a5 moved twice, ended while halted with legs for 2; a6 without TP/SL");

    // ── Block 11: refused moves leave the order where it is ──
    s.block(30);
    let post_only = limit(M, BUY, px(98), 2, POST_ONLY, 0);
    let (a7, _) = s.place("a7", A, &post_only);
    s.rest("lp9", LP, BUY, px(98), 1, 0);
    s.rest("lp10", LP, SELL, px(101), 1, 0);
    s.refused(A, &to(a7, px(101), 2).abi_encode(), "placeOrder: PostOnly order would match");
    assert_eq!(s.queue(M, BUY, px(98)), ["lp8", "a7", "lp9"]);
    assert_eq!(s.take("t7", SELL, px(98), 3), fills(&[("lp8", 2), ("a7", 1)]));
    // Self-trade prevention: with nothing filled it would only lose a9; after a fill it ends it.
    let a8 = s.rest("a8", A, SELL, cents(100, 50), 1, 0);
    let a9 = s.rest("a9", A, BUY, px(96), 4, EXPIRE_TAKER);
    let own = "modifyOrder: the order would meet your own order";
    s.refused(A, &to(a9, cents(100, 50), 4).abi_encode(), own);
    s.modify(A, &to(a8, cents(101, 50), 1));
    let moved = s.key().modify(A, &to(a9, cents(101, 50), 4));
    let want = [
        "a9 modified 0/4 @ 101.50",
        "a9 x lp10 1 @ 101.00",
        "lp holds 6",
        "a holds 13",
        "a9 expired 1+3 (9)",
    ];
    assert_eq!(moved, want);
    // The default mode gives up the resting order instead.
    let a10 = s.rest("a10", A, BUY, px(96), 2, 0);
    let moved = s.key().modify(A, &to(a10, cents(101, 50), 2));
    let want = ["a10 modified 0/2 @ 101.50", "a8 cancelled (9)", "a10 rested 2 @ 101.50"];
    assert_eq!(moved, want);
    assert_eq!(s.queue(M, SELL, cents(101, 50)), [""; 0]);
    s.r.checkpoint("a7 (PostOnly) refused in its place; a9 ended by its owner's own ask, a10 not");

    // ── Blocks 12, 13: reduce-only orders move as far as the position goes ──
    s.block(33);
    s.ok(A, &cancel_all(M));
    s.ok(LP, &cancel_all(M));
    s.rest("lp11", LP, SELL, cents(100, 10), 10, 0);
    s.place("c0", C, &market(M, BUY, 10, 0));
    let c1 = s.rest("c1", C, SELL, px(105), 6, RO);
    let c2 = s.rest("c2", C, SELL, px(107), 6, 0);
    s.refused(C, &to(c1, px(108), 6).abi_encode(), E_CAPACITY);
    assert_eq!(s.order(c1), (6, 0, px(105)));
    let no_tpsl = "placeOrderWithTpsl: a reduce-only order cannot carry TP/SL";
    s.refused(C, &sl(to(c1, px(105), 6), px(110)).abi_encode(), no_tpsl);
    let moved = s.key().modify(C, &to(c1, px(108), 4));
    assert_eq!(moved, ["c1 modified 0/4 @ 108.00", "c1 rested 4 @ 108.00"], "4 behind c2's 6");
    let moved = s.key().modify(C, &to(c1, px(105), 20));
    assert_eq!(moved, ["c1 modified 0/10 @ 105.00", "c1 rested 10 @ 105.00"], "cut to 10");
    s.r.checkpoint("c1 (reduce-only): 6 refused behind c2, 4 accepted, 20 in front cut to 10");
    // A plain order of its owner that moves in front of it leaves it no room.
    s.block(36);
    let moved = s.key().modify(C, &to(c2, px(104), 6));
    assert_eq!(moved, ["c2 modified 0/6 @ 104.00", "c2 rested 6 @ 104.00", "c1 cancelled (7)"]);

    // ── … and a stranger's move evicts one from a maker ──
    //
    // c3 rests at $95, and `updateMarket` narrows the band to 4%: a buyer's walk now begins at $96,
    // passes c3 by and fills c2. C holds 4 then, less than the 5 of c3.
    s.rest("c3", C, SELL, px(95), 5, RO);
    let a11 = s.rest("a11", A, BUY, px(94), 8, 0);
    s.update_market(M, 1_000_000, 400);
    let moved = s.key().modify(A, &to(a11, px(104), 8));
    let want = [
        "a11 modified 0/8 @ 104.00",
        "a11 x c2 6 @ 104.00",
        "c holds 4",
        "c3 cancelled (5)",
        "a holds 19",
        "a11 rested 2 @ 104.00",
    ];
    assert_eq!(moved, want);
    s.update_market(M, 1_000_000, crate::math::MAX_PRICE_BAND_BPS);
    s.r.checkpoint("c1 evicted by c2's move (7); c3 by a11's, which fills c2 past it (5)");

    // ── Block 14: signed by B, relayed by T ──
    s.block(39);
    let ts = T0 + 39;
    let b1 = s.rest("b1", B, BUY, px(97), 4, 0);
    let input = signed(&sk, B, &sl(tp(to(b1, cents(97, 50), 5), px(110)), px(90)), ts);
    let moved = s.key().ok(T, &input);
    let want = ["b1 modified 0/5 @ 97.50", "b1 tpsl 110.00/90.00", "b1 rested 5 @ 97.50"];
    assert_eq!(moved, want);
    let duplicate = "modifyOrderSigned: duplicate signature (already submitted)";
    s.refused(T, &input, duplicate);
    // Refused for its arguments nothing is burned; from the target on the signature is spent.
    let zero = signed(&sk, B, &to(b1, cents(97, 50), 0), ts);
    for _ in 0..2 {
        s.refused(T, &zero, "modifyOrder: totalQuantity must be > 0");
    }
    let not_own = signed(&sk, B, &to(a11, px(95), 2), ts);
    s.refused(T, &not_own, "modifyOrder: not owner");
    s.refused(T, &not_own, duplicate);
    assert_eq!(s.take("t8", SELL, cents(97, 50), 3), fills(&[("a11", 2), ("b1", 1)]));
    s.rest("lp12", LP, SELL, px(101), 2, 0);
    let filled = s.key().ok(T, &signed(&sk, B, &to(b1, px(101), 3), ts));
    let want = [
        "b1 modified 1/3 @ 101.00",
        "b1 x lp12 2 @ 101.00",
        "lp holds -6",
        "b holds 3",
        "b1 resolved 3 (0)",
        "b1.tp armed 3 @ 110.00",
        "b1.sl armed 3 @ 90.00",
    ];
    assert_eq!(filled, want);

    // ── … and for a sub-account, through its master ──
    let as_sub =
        |data: Vec<u8>| asSubAccountCall { subAccount: sub, data: data.into() }.abi_encode();
    let (s1, _) = s.place("s1", A, &as_sub(limit(M, BUY, px(96), 3, GTC, 0)));
    s.refused(A, &to(s1, cents(96, 50), 4).abi_encode(), "modifyOrder: not owner");
    let refused = "asSubAccount: inner selector is not allowed for a sub-account";
    s.refused(A, &as_sub(input), refused);
    let moved = s.key().ok(A, &as_sub(to(s1, cents(96, 50), 4).abi_encode()));
    assert_eq!(moved, ["s1 modified 0/4 @ 96.50", "s1 rested 4 @ 96.50"]);
    assert_eq!(s.queue(M, BUY, px(96)), [""; 0]);
    s.r.checkpoint("b1 modified, then filled, by signed calls; s1 (a sub-account's) by its master");

    // ── Blocks 15 to 17: a limit stop fires, fills in part and rests; its owner moves the rest ──
    s.block(42);
    let stop = algo(M, STOP, SELL, cents(97, 50), cents(96, 80), 4, RO);
    let (c4, _) = s.place("c4", C, &stop);
    s.refused(C, &to(c4, px(98), 4).abi_encode(), "modifyOrder: order not modifiable");
    s.rest("lp13", LP, BUY, px(97), 1, 0);
    s.block(45);
    let fired = s.key().push(M, px(97));
    let want = [
        "c4 fired @ 97.50",
        "c4 placed 4 @ 96.80",
        "c4 x lp13 1 @ 97.00",
        "lp holds -5",
        "c holds 3",
        "c4 rested 3 @ 96.80",
        "mark 100 97.00",
    ];
    assert_eq!(fired, want);
    s.block(48);
    let moved = s.key().modify(C, &to(c4, px(98), 4));
    assert_eq!(moved, ["c4 modified 1/4 @ 98.00", "c4 rested 3 @ 98.00"]);
    assert_eq!(s.take("t9", BUY, px(98), 1), fills(&[("c4", 1)]));
    let moved = s.modify(C, &to(c4, cents(97, 90), 3));
    assert_eq!(moved, ["c4 modified 2/3 @ 97.90", "c4 rested 1 @ 97.90"]);
    assert_eq!(s.queue(M, SELL, cents(96, 80)), [""; 0]);
    assert_eq!(s.queue(M, SELL, px(98)), [""; 0]);
    assert_eq!(s.queue(M, SELL, cents(97, 90)), ["c4"]);
    s.r.checkpoint("C's limit stop fired, 1 of 4 filled; its order moved with 1 and with 2 filled");

    // ── Blocks 18 to 20: an available balance below zero ──
    //
    // N, at 5x, is long 40 and bids for 10 more, $19 of margin each at $95. The mark falls by $2
    // and leaves it $39.94 short. A smaller total, or a cheaper price, is judged like a new order,
    // so it is refused until it brings the available balance back to 0: 8 would leave it $1.94
    // short.
    s.block(51);
    s.rest("lp14", LP, SELL, cents(97, 20), 40, 0);
    s.place("n0", N, &market(M, BUY, 40, 0));
    let n1 = s.rest("n1", N, BUY, px(95), 10, 0);
    s.block(60);
    assert_eq!(s.push(M, px(95)), ["mark 100 95.00"]);
    assert_eq!(s.available(N), -39_944_000);
    s.refused(N, &to(n1, px(95), 8).abi_encode(), E_MARGIN);
    s.refused(N, &to(n1, px(94), 10).abi_encode(), E_MARGIN);
    assert_eq!(s.order(n1), (10, 0, px(95)));
    s.r.checkpoint("N short of margin after the push to $95: 8 of 10 refused, and $94 too");
    s.block(63);
    let moved = s.key().modify(N, &to(n1, px(95), 7));
    assert_eq!(moved, ["n1 modified 0/7 @ 95.00", "n1 rested 7 @ 95.00"]);
    assert_eq!(s.available(N), 17_056_000);
    s.finish(KEY_CALLS)
}
