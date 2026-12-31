//! `attached_legs` — v47: the legs that an entry with TP/SL left behind
//! (`docs/perpdex-v47-attached-tpsl-spec.md` §6, §7), on one market (id 121, a 5x tier, no fees).
//! How they come to be is `attached_tpsl`.
//!
//! One cancels the other, by quantity. In the pushes of this scene:
//!
//! * at $110 A's take-profit closes its whole position: the stop-loss ends in that match (reason
//!   11). B's stop-loss, a short's, closes the 10 its entry sold, and 5 others stay: the
//!   take-profit ends after it (14);
//! * at $90 C's stop-loss finds 4 bids for 10. It is spent, and the take-profit is cut to the 6
//!   that are left (`AlgoOrderReduced`);
//! * at $88 the largest order is 6: D's stop-loss for 10 closes 6 and is re-armed for 4, the
//!   take-profit cut to 4. `drainDeferredWork` fires the rest, and D's 2 other contracts make it
//!   reason 14;
//! * at $94.50 A's take-profit is for 10 and A has sold 7 by hand: 2 of the 3 left are filled, and
//!   the stop-loss is cut to 8, more than the 1 that is open;
//! * at $80 that stop-loss closes the 1. C had cancelled its second take-profit by hand, which
//!   left the stop-loss alone; it fills 3 of 4 and has no other leg to cut. D's second stop-loss
//!   finds no bid any more: spent, and its take-profit stays as it is;
//! * B's entry at $105 carries a take-profit between its price and the mark. The leg is due when it
//!   is created and fires in the next push.
use super::*;

const LP: Address = address!("a400000000000000000000000000000000000001");
const T: Address = address!("a400000000000000000000000000000000000002");
/// Its first legs are for the whole position, its second ones for more than what is left.
const A: Address = address!("a40000000000000000000000000000000000000a");
/// Short, with 5 contracts that no leg is for.
const B: Address = address!("a40000000000000000000000000000000000000b");
/// Its stop-loss meets a thin book; it cancels the take-profit of the next pair.
const C: Address = address!("a40000000000000000000000000000000000000c");
/// Its stop-loss is larger than the largest order.
const D: Address = address!("a40000000000000000000000000000000000000d");
const M: u64 = 121;
/// KEY calls ([`Scene::key`]): the six pushes and the drain that fire legs, and the fill that
/// creates one already due.
pub(in crate::tests) const KEY_CALLS: u64 = 8;

/// The quantity `getAlgoOrder` reports for the conditional the asserts call `name`.
fn stored(s: &mut Scene, name: &str) -> u64 {
    let id = s.id(name);
    s.r.view(&getAlgoOrderCall { algoId: id.into() }).quantity
}

pub(in crate::tests) fn scenario() -> Recorder {
    let mut s = Scene::new(
        &[M],
        T,
        &[
            (LP, "lp", 1_000_000),
            (T, "t_taker", 100_000),
            (A, "a_long_sells_by_hand", 10_000),
            (B, "b_short", 10_000),
            (C, "c_long_thin_book", 10_000),
            (D, "d_long_in_tranches", 10_000),
        ],
    );
    s.push(M, px(100));
    s.r.checkpoint("setup: one market at $100, money in");

    // ── Blocks 2, 3: A's take-profit closes everything it holds, B's stop-loss does not ──
    s.block(3);
    s.place("lp1", LP, &limit(M, SELL, px(100), 10, GTC, 0));
    s.place("a1", A, &entry(M, BUY, px(100), 10, px(110), px(90)));
    s.place("lp2", LP, &limit(M, BUY, px(100), 15, GTC, 0));
    s.place("b1", B, &entry(M, SELL, px(100), 10, px(90), px(110)));
    s.place("b2", B, &market(M, SELL, 5, 0));
    assert_eq!((s.algos(A, M), s.amount(A, M)), (vec!["a1.tp".into(), "a1.sl".into()], 10));
    assert_eq!((s.algos(B, M), s.amount(B, M)), (vec!["b1.tp".into(), "b1.sl".into()], -15));
    s.r.checkpoint("A long 10 and B short 15, a pair of legs for 10 each");
    s.block(15);
    s.place("lp3", LP, &limit(M, BUY, px(109), 10, GTC, 0));
    s.place("lp4", LP, &limit(M, SELL, px(111), 10, GTC, 0));
    let rows = s.key().push(M, px(110));
    let want = [
        "a1.tp fired @ 110.00",
        "a1.tp placed 10 @ 0.00",
        "a1.tp x lp3 10 @ 109.00",
        "lp holds 15",
        "a1.sl ended (11)",
        "a holds 0",
        "b1.sl fired @ 110.00",
        "b1.sl placed 10 @ 0.00",
        "b1.sl x lp4 10 @ 111.00",
        "lp holds 5",
        "b holds -5",
        "b1.tp ended (14)",
        "mark 121 110.00",
    ];
    assert_eq!(rows, want);
    s.r.checkpoint("A's stop-loss gone with the position (11), B's take-profit with its pair (14)");

    // ── Blocks 4, 5: a thin book ──
    s.block(30);
    s.push(M, px(100));
    s.place("lp5", LP, &limit(M, SELL, px(100), 22, GTC, 0));
    s.place("c1", C, &entry(M, BUY, px(100), 10, px(120), px(90)));
    s.place("d1", D, &entry(M, BUY, px(100), 10, px(120), px(88)));
    s.place("d2", D, &market(M, BUY, 2, 0));
    s.block(45);
    s.place("lp6", LP, &limit(M, BUY, px(89), 4, GTC, 0));
    let rows = s.key().push(M, px(90));
    let want = [
        "c1.sl fired @ 90.00",
        "c1.sl placed 10 @ 0.00",
        "c1.sl x lp6 4 @ 89.00",
        "lp holds -13",
        "c holds 6",
        "c1.sl expired 4+6 (0)",
        "c1.tp cut to 6",
        "mark 121 90.00",
    ];
    assert_eq!(rows, want);
    assert_eq!((s.algos(C, M), stored(&mut s, "c1.tp")), (vec!["c1.tp".into()], 6));
    s.r.checkpoint("C's stop-loss is spent with 4 of 10 closed: its take-profit is for 6 now");

    // ── Blocks 6, 7: tranches ──
    s.block(60);
    s.update_market(M, 6, crate::math::MAX_PRICE_BAND_BPS);
    s.place("lp7", LP, &limit(M, BUY, px(87), 6, GTC, 0));
    s.place("lp8", LP, &limit(M, BUY, px(87), 4, GTC, 0));
    let rows = s.key().push(M, px(88));
    let want = [
        "d1.sl fired @ 88.00",
        "d1.sl placed 6 @ 0.00",
        "d1.sl x lp7 6 @ 87.00",
        "lp holds -7",
        "d holds 6",
        "d1.tp cut to 4",
        "mark 121 88.00",
        "backlog 121 more true legs 2",
    ];
    assert_eq!(rows, want);
    assert_eq!(s.algos(D, M), ["d1.tp", "d1.sl"]);
    let id = s.id("d1.sl");
    let v = s.r.view(&getAlgoOrderCall { algoId: id.into() });
    assert_eq!((v.quantity, v.triggerPrice), (4, px(88)), "re-armed at its trigger, no row");
    assert_eq!(stored(&mut s, "d1.tp"), 4);
    s.r.checkpoint("D's stop-loss closed 6 of 10: both legs are for 4");
    s.block(63);
    let rows = s.key().ok(T, &drainDeferredWorkCall { marketId: M }.abi_encode());
    let want = [
        "d1.sl fired @ 88.00",
        "d1.sl placed 4 @ 0.00",
        "d1.sl x lp8 4 @ 87.00",
        "lp holds -3",
        "d holds 2",
        "d1.tp ended (14)",
        "backlog 121 more false legs 0",
    ];
    assert_eq!(rows, want);
    s.update_market(M, 1_000_000, crate::math::MAX_PRICE_BAND_BPS);

    // ── Blocks 8, 9: what a leg is for, and what is open ──
    s.block(75);
    s.push(M, px(88));
    s.place("lp9", LP, &limit(M, SELL, px(88), 18, GTC, 0));
    s.place("a2", A, &entry(M, BUY, px(88), 10, px(94), px(80)));
    s.place("c2", C, &entry(M, BUY, px(88), 4, px(96), px(80)));
    s.place("d3", D, &entry(M, BUY, px(88), 4, px(110), px(80)));
    s.place("lp10", LP, &limit(M, BUY, px(87), 7, GTC, 0));
    s.place("a3", A, &market(M, SELL, 7, RO));
    let id = s.id("c2.tp");
    let by_hand = cancelAlgoOrderCall { algoId: id.into(), marketId: M };
    assert_eq!(s.ok(C, &by_hand.abi_encode()), ["c2.tp ended (0)"]);
    assert_eq!(s.algos(C, M), ["c1.tp", "c2.sl"]);
    s.r.checkpoint("A sold 7 of 10 by hand under two legs for 10; C cancelled one leg of a pair");
    s.block(90);
    s.place("lp11", LP, &limit(M, BUY, px(93), 2, GTC, 0));
    let rows = s.key().push(M, px(95));
    let want = [
        "a2.tp fired @ 94.00",
        "a2.tp placed 3 @ 0.00",
        "a2.tp x lp11 2 @ 93.00",
        "lp holds -12",
        "a holds 1",
        "a2.tp expired 2+1 (0)",
        "a2.sl cut to 8",
        "mark 121 94.50",
    ];
    assert_eq!(rows, want);
    assert_eq!((stored(&mut s, "a2.sl"), s.amount(A, M)), (8, 1));
    s.r.checkpoint("A's take-profit filled 2: its stop-loss is for 8, its position 1");

    // ── Block 10: three stop-losses and 4 bids ──
    s.block(105);
    s.place("lp12", LP, &limit(M, BUY, px(79), 4, GTC, 0));
    let rows = s.key().push(M, px(80));
    let want = [
        "a2.sl fired @ 80.00",
        "a2.sl placed 1 @ 0.00",
        "a2.sl x lp12 1 @ 79.00",
        "lp holds -11",
        "a holds 0",
        "c2.sl fired @ 80.00",
        "c2.sl placed 4 @ 0.00",
        "c2.sl x lp12 3 @ 79.00",
        "lp holds -8",
        "c holds 7",
        "c2.sl expired 3+1 (0)",
        "d3.sl fired @ 80.00",
        "d3.sl placed 4 @ 0.00",
        "d3.sl expired 0+4 (0)",
        "mark 121 80.00",
    ];
    assert_eq!(rows, want);
    assert_eq!((s.algos(C, M), s.algos(D, M)), (vec!["c1.tp".into()], vec!["d3.tp".into()]));
    s.r.checkpoint("three stop-losses spent: D's found no bid, its take-profit is still for 4");

    // ── Blocks 11, 12: a leg that is due when it is created ──
    s.block(120);
    assert_eq!(s.push(M, px(100)), ["mark 121 98.50"]);
    let (_, rows) = s.place("b3", B, &entry(M, SELL, px(105), 4, px(103), px(115)));
    assert_eq!(rows.len(), 3, "the mark has passed $103; the order has not filled: {rows:?}");
    let (_, rows) = s.key().place("t1", T, &limit(M, BUY, px(105), 4, IOC, 0));
    let want = [
        "t1 placed 4 @ 105.00",
        "t1 x b3 4 @ 105.00",
        "b holds -9",
        "b3 resolved 4 (0)",
        "b3.tp armed 4 @ 103.00",
        "b3.sl armed 4 @ 115.00",
        "t holds 4",
    ];
    assert_eq!(rows, want);
    s.r.checkpoint("B's second entry filled at $105: its take-profit at $103 is due already");
    s.block(135);
    s.place("lp13", LP, &limit(M, SELL, px(101), 4, GTC, 0));
    let rows = s.key().push(M, px(100));
    let want = [
        "b3.tp fired @ 103.00",
        "b3.tp placed 4 @ 0.00",
        "b3.tp x lp13 4 @ 101.00",
        "lp holds -12",
        "b holds -5",
        "b3.sl ended (14)",
        "mark 121 102.00",
    ];
    assert_eq!(rows, want);
    s.finish(KEY_CALLS)
}
