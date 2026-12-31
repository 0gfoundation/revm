//! `attached_quantity` — v47: how much the legs of an entry with TP/SL are for
//! (`docs/perpdex-v47-attached-tpsl-spec.md` §4), on one market (id 122, a 5x tier, no fees).
//!
//! What the entry filled is not it. It is what the entry OPENED, in the position that is open now,
//! and no more than that position still is:
//!
//! * a1 fills 3 as it is placed, rests with the other 3 and fills 1 more: 4 opened. A sells 1 with
//!   another order, and a1 is cancelled: legs for 3;
//! * a3 has opened 2 when A closes that position. In A's next one it opens 3; a move to another
//!   price changes nothing of that; cancelled with 5 filled of its 9: legs for 3, next to 4 that
//!   another order opened;
//! * a6 is an ask for 10 against a long of 7: one match ends that long, and with it a3's legs (11),
//!   and fills a6: legs for the 3 it opened, after those rows;
//! * a7 buys the short of 3 back and opens 2, one fill for both: legs for 2, though A holds 6 when
//!   it is cancelled;
//! * b2 is an ask with TP/SL for 15, and its owner, short 5, buys 10 of it with a FOK. The two
//!   sides of that fill leave the position as it was: b2 has opened nothing (outcome 2).
use super::*;

const LP: Address = address!("a700000000000000000000000000000000000001");
const T: Address = address!("a700000000000000000000000000000000000002");
/// One entry after the other, in four position lives.
const A: Address = address!("a70000000000000000000000000000000000000a");
/// Short: buys from its own ask.
const B: Address = address!("a70000000000000000000000000000000000000b");
const M: u64 = 122;
const FOK: u8 = 2;
/// KEY calls ([`Scene::key`]): the calls that end the five entries, the move of a3, the fill that
/// closes and opens, and the FOK.
pub(in crate::tests) const KEY_CALLS: u64 = 8;

pub(in crate::tests) fn scenario() -> Recorder {
    let mut s = Scene::new(
        &[M],
        T,
        &[
            (LP, "lp", 1_000_000),
            (T, "t_taker", 100_000),
            (A, "a_entries", 10_000),
            (B, "b_buys_its_own_ask", 10_000),
        ],
    );
    s.push(M, px(100));
    s.r.checkpoint("setup: one market at $100, money in");

    // ── Block 2: 3 as a taker, 1 as a maker, 1 of them sold ──
    s.block(3);
    s.place("lp1", LP, &limit(M, SELL, px(99), 3, GTC, 0));
    let (a1, rows) = s.place("a1", A, &entry(M, BUY, px(99), 6, px(110), px(85)));
    let want = [
        "a1 placed 6 @ 99.00",
        "a1 tpsl 110.00/85.00",
        "a1 x lp1 3 @ 99.00",
        "lp holds -3",
        "a holds 3",
        "a1 rested 3 @ 99.00",
    ];
    assert_eq!(rows, want);
    s.place("t1", T, &limit(M, SELL, px(99), 1, IOC, 0));
    s.place("lp2", LP, &limit(M, BUY, cents(99, 50), 1, GTC, 0));
    s.place("a2", A, &market(M, SELL, 1, RO));
    assert_eq!((s.order(a1), s.amount(A, M)), ((6, 4, px(99)), 3));
    assert_eq!((s.tpsl(a1), s.algos(A, M)), ((px(110), px(85)), vec![]));
    s.r.checkpoint("a1 filled 3 as it was placed and 1 since; A has sold 1 of the 4");

    // ── Block 3: its legs; an entry that fills in two positions ──
    s.block(6);
    let rows = s.key().ok(A, &cancel(M, a1));
    let want = [
        "a1 cancelled (0)",
        "a1 resolved 3 (0)",
        "a1.tp armed 3 @ 110.00",
        "a1.sl armed 3 @ 85.00",
    ];
    assert_eq!(rows, want);
    let (a3, _) = s.place("a3", A, &entry(M, BUY, px(98), 9, px(110), px(85)));
    s.place("t2", T, &limit(M, SELL, px(98), 2, IOC, 0));
    s.place("lp3", LP, &limit(M, BUY, px(99), 5, GTC, 0));
    let (_, rows) = s.place("a4", A, &market(M, SELL, 5, RO));
    let want = [
        "a4 placed 5 @ 0.00",
        "a4 x lp3 5 @ 99.00",
        "lp holds 3",
        "a1.tp ended (11)",
        "a1.sl ended (11)",
        "a holds 0",
    ];
    assert_eq!(rows, want);
    s.place("lp4", LP, &limit(M, SELL, px(100), 4, GTC, 0));
    s.place("a5", A, &market(M, BUY, 4, 0));
    s.place("t3", T, &limit(M, SELL, px(98), 3, IOC, 0));
    let rows = s.key().ok(A, &to(a3, px(97), 9).abi_encode());
    assert_eq!(rows, ["a3 modified 5/9 @ 97.00", "a3 rested 4 @ 97.00"]);
    assert_eq!((s.tpsl(a3), s.amount(A, M)), ((px(110), px(85)), 7));
    s.r.checkpoint("a3 filled 2 in A's first long and 3 in this one of 7, and has moved to $97");

    // ── Block 4: the legs of the second position, and the match that ends it ──
    s.block(9);
    let rows = s.key().ok(A, &cancel(M, a3));
    let want = [
        "a3 cancelled (0)",
        "a3 resolved 3 (0)",
        "a3.tp armed 3 @ 110.00",
        "a3.sl armed 3 @ 85.00",
    ];
    assert_eq!(rows, want);
    s.place("a6", A, &entry(M, SELL, px(101), 10, px(92), px(108)));
    let (_, rows) = s.key().place("t4", T, &limit(M, BUY, px(101), 10, IOC, 0));
    let want = [
        "t4 placed 10 @ 101.00",
        "t4 x a6 10 @ 101.00",
        "a holds -3",
        "a3.tp ended (11)",
        "a3.sl ended (11)",
        "a6 resolved 3 (0)",
        "a6.tp armed 3 @ 92.00",
        "a6.sl armed 3 @ 108.00",
        "t holds 4",
    ];
    assert_eq!(rows, want);
    assert_eq!(s.algos(A, M), ["a6.tp", "a6.sl"]);
    s.r.checkpoint("T bought a6 whole: A from 7 long to 3 short, a3's legs gone, a6's for 3");

    // ── Block 5: a fill that closes 3 and opens 2 ──
    s.block(12);
    let (a7, _) = s.place("a7", A, &entry(M, BUY, px(98), 8, px(110), px(85)));
    let (_, rows) = s.key().place("t5", T, &limit(M, SELL, px(98), 5, IOC, 0));
    let want = [
        "t5 placed 5 @ 98.00",
        "t5 x a7 5 @ 98.00",
        "a holds 2",
        "a6.tp ended (11)",
        "a6.sl ended (11)",
        "t holds -1",
    ];
    assert_eq!(rows, want);
    s.place("lp5", LP, &limit(M, SELL, px(100), 4, GTC, 0));
    s.place("a8", A, &market(M, BUY, 4, 0));
    assert_eq!(s.amount(A, M), 6);
    let rows = s.key().ok(A, &cancel(M, a7));
    let want = [
        "a7 cancelled (0)",
        "a7 resolved 2 (0)",
        "a7.tp armed 2 @ 110.00",
        "a7.sl armed 2 @ 85.00",
    ];
    assert_eq!(rows, want);
    s.r.checkpoint("a7 bought 5, 3 of them to close: legs for 2, A long 6");

    // ── Block 6: a FOK that buys a part of its owner's ask ──
    s.block(15);
    s.place("lp6", LP, &limit(M, BUY, px(100), 5, GTC, 0));
    s.place("b1", B, &market(M, SELL, 5, 0));
    let (b2, _) = s.place("b2", B, &entry(M, SELL, px(101), 15, px(92), px(108)));
    let (_, rows) = s.key().place("b3", B, &limit(M, BUY, px(101), 10, FOK, 0));
    assert_eq!(rows[..2], ["b3 placed 10 @ 101.00", "b3 x b2 10 @ 101.00"]);
    assert_eq!((s.order(b2), s.amount(B, M)), ((15, 10, px(101)), -5));
    assert_eq!(s.tpsl(b2), (px(92), px(108)));
    s.r.checkpoint("B, short 5, has bought 10 of its own ask b2, which rests with 5");
    s.block(18);
    let rows = s.key().ok(B, &cancel(M, b2));
    assert_eq!(rows, ["b2 cancelled (0)", "b2 resolved 0 (2)"]);
    assert_eq!(s.algos(B, M), [""; 0]);
    s.finish(KEY_CALLS)
}
