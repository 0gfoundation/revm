//! `position_end` — v47: what the end of a position does to its owner's conditional orders
//! (`docs/perpdex-v47-attached-tpsl-spec.md` §7), on two markets (ids 110 / 111, 5x tiers, no
//! fees).
//!
//! A `closePosition` order and a trailing stop are bound to the position they were placed on: the
//! match that ends it cancels them at once (`AlgoOrderCancelled` 11), in the order of their owner's
//! list. A conditional for a fixed quantity, and any on another market, is not and stays. The ends:
//!
//! * A sells its long: a stop and a take-profit with `closePosition`, a trailing stop that trails
//!   and one that waits for its activation price go;
//! * B buys more than its short: the same of the other side, by a flip;
//! * C's resting ask is filled in T's call. One of C's trailing stops had fired before and was
//!   re-armed as a fixed stop for the rest (an `updateMarket` had made the largest order 4): it
//!   goes too;
//! * A's fixed stop, left from the first position, fires on its next one and closes it whole: what
//!   was bound to that goes in the same push, after the `AlgoOrderTriggered`, a stop included that
//!   the mark has reached too;
//! * the liquidations of D (ISOLATED) and E (CROSSED) in that push cancel with reason 3, the
//!   fixed-quantity ones as well: D's on the market, E's on every market.
use super::*;

const LP: Address = address!("a100000000000000000000000000000000000001");
const T: Address = address!("a100000000000000000000000000000000000002");
/// Long: closes with its own sale.
const A: Address = address!("a10000000000000000000000000000000000000a");
/// Short: buys more than it owes.
const B: Address = address!("a10000000000000000000000000000000000000b");
/// Long: its resting ask is filled in T's call.
const C: Address = address!("a10000000000000000000000000000000000000c");
/// Long at 5x, ISOLATED on M110 and CROSSED on M111: liquidated on M110.
const D: Address = address!("a10000000000000000000000000000000000000d");
/// Long at 5x, CROSSED: its account is liquidated.
const E: Address = address!("a10000000000000000000000000000000000000e");
const M110: u64 = 110;
const M111: u64 = 111;
/// KEY calls ([`Scene::key`]): the three matches that end a position, the fire that re-arms a
/// trailing stop, and the push that ends A's second position, D's and E's.
pub(in crate::tests) const KEY_CALLS: u64 = 5;

pub(in crate::tests) fn scenario() -> Recorder {
    let mut s = Scene::new(
        &[M110, M111],
        T,
        &[
            (LP, "lp", 1_000_000),
            (T, "t_taker", 100_000),
            (A, "a_long_closes_itself", 10_000),
            (B, "b_short_flips", 10_000),
            (C, "c_long_resting_ask", 10_000),
            (D, "d_isolated_liquidated", 1_000),
            (E, "e_crossed_liquidated", 105),
        ],
    );
    s.r.ok(D, &setMarginTypeCall { marketId: M110, marginType: ISOLATED }.abi_encode());
    s.push(M110, px(100));
    s.push(M111, px(100));
    for u in [D, E] {
        s.r.ok(u, &setLeverageCall { marketId: M110, leverage: 5 }.abi_encode());
    }
    s.r.checkpoint("setup: two markets at $100, money in, D ISOLATED on M110");

    // ── Block 2: the positions, and the conditionals on them ──
    s.block(3);
    s.place("lp1", LP, &limit(M110, SELL, px(100), 30, GTC, 0));
    for (name, u, qty) in [("a1", A, 10), ("c1", C, 10), ("d1", D, 5), ("e1", E, 5)] {
        s.place(name, u, &market(M110, BUY, qty, 0));
    }
    s.place("lp2", LP, &limit(M110, BUY, px(100), 10, GTC, 0));
    s.place("b1", B, &market(M110, SELL, 10, 0));
    s.place("lp3", LP, &limit(M111, SELL, px(100), 4, GTC, 0));
    for (name, u) in [("a2", A), ("d2", D)] {
        s.place(name, u, &market(M111, BUY, 2, 0));
    }
    let close = |m, kind, side, trigger| algo(m, kind, side, trigger, 0, 0, CLOSE_POSITION);
    let fixed = |m, kind, side, trigger, qty| algo(m, kind, side, trigger, 0, qty, RO);
    let trail = |side, activation, bps, qty| algo(M110, TRAILING, side, activation, bps, qty, RO);
    for (name, u, input) in [
        ("a_stop", A, close(M110, STOP_MARKET, SELL, px(80))),
        ("a_profit", A, close(M110, TAKE_PROFIT_MARKET, SELL, px(130))),
        ("a_trail", A, trail(SELL, 0, 1_000, 10)),
        ("a_wait", A, trail(SELL, px(120), 500, 10)),
        ("a_fixed", A, fixed(M110, STOP_MARKET, SELL, px(90), 4)),
        ("a_other", A, close(M111, STOP_MARKET, SELL, px(80))),
        ("b_stop", B, close(M110, STOP_MARKET, BUY, px(125))),
        ("b_trail", B, trail(BUY, 0, 1_000, 10)),
        ("b_wait", B, trail(BUY, px(85), 500, 10)),
        ("b_fixed", B, fixed(M110, TAKE_PROFIT_MARKET, BUY, px(88), 3)),
        ("c_trail", C, trail(SELL, 0, 100, 10)),
        ("c_wait", C, trail(SELL, px(120), 500, 10)),
        ("c_stop", C, close(M110, STOP_MARKET, SELL, px(80))),
        ("c_fixed", C, fixed(M110, TAKE_PROFIT_MARKET, SELL, px(130), 2)),
        ("d_profit", D, close(M110, TAKE_PROFIT_MARKET, SELL, px(130))),
        ("d_wait", D, trail(SELL, px(125), 500, 5)),
        ("d_fixed", D, fixed(M110, TAKE_PROFIT_MARKET, SELL, px(130), 2)),
        ("d_other", D, close(M111, TAKE_PROFIT_MARKET, SELL, px(130))),
        ("e_profit", E, close(M110, TAKE_PROFIT_MARKET, SELL, px(130))),
        ("e_other", E, fixed(M111, TAKE_PROFIT_MARKET, SELL, px(130), 1)),
    ] {
        s.place(name, u, &input);
    }
    let c_trail = s.id("c_trail");
    s.r.checkpoint("the positions and their conditionals: closePosition, trailing, fixed quantity");

    // ── Block 3: closed by its owner's own trade, and by a flip ──
    s.block(6);
    s.place("lp4", LP, &limit(M110, BUY, px(100), 10, GTC, 0));
    let (_, rows) = s.key().place("a3", A, &market(M110, SELL, 10, RO));
    let want = [
        "a3 placed 10 @ 0.00",
        "a3 x lp4 10 @ 100.00",
        "lp holds -10 on m110",
        "a_stop ended (11)",
        "a_profit ended (11)",
        "a_trail ended (11)",
        "a_wait ended (11)",
        "a holds 0 on m110",
    ];
    assert_eq!(rows, want);
    assert_eq!(s.algos(A, M110), ["a_fixed"]);
    assert_eq!(s.algos(A, M111), ["a_other"]);
    s.place("lp5", LP, &limit(M110, SELL, cents(100, 50), 15, GTC, 0));
    let (_, rows) = s.key().place("b2", B, &limit(M110, BUY, cents(100, 50), 15, IOC, 0));
    let want = [
        "b2 placed 15 @ 100.50",
        "b2 x lp5 15 @ 100.50",
        "lp holds -25 on m110",
        "b_stop ended (11)",
        "b_trail ended (11)",
        "b_wait ended (11)",
        "b holds 5 on m110",
    ];
    assert_eq!(rows, want);
    assert_eq!(s.algos(B, M110), ["b_fixed"]);
    s.r.checkpoint("A sold its 10, B bought 15 against 10: reason 11 for all but the fixed ones");

    // ── Block 4: a trailing stop closes a first part and is re-armed as a fixed stop ──
    //
    // The largest order is 4 now: C's trailing stop for 10 fires for 4 and waits, at the stop that
    // fired it, for the rest.
    s.block(15);
    s.update_market(M110, 4, crate::math::MAX_PRICE_BAND_BPS);
    s.place("lp6", LP, &limit(M110, BUY, cents(98, 50), 4, GTC, 0));
    let rows = s.key().push(M110, cents(98, 90));
    let want = [
        "c_trail fired @ 99.00",
        "c_trail placed 4 @ 0.00",
        "c_trail x lp6 4 @ 98.50",
        "lp holds -21 on m110",
        "c holds 6 on m110",
        "mark 110 98.90",
        "backlog 110 more true legs 4",
    ];
    assert_eq!(rows, want);
    let v = s.r.view(&getAlgoOrderCall { algoId: c_trail.into() });
    assert_eq!((v.orderType, v.quantity, v.triggerPrice), (TRAILING, 6, px(99)));
    assert_eq!((v.activated, v.peakPrice, v.currentStop), (true, 0, px(99)), "it trails no more");
    s.update_market(M110, 1_000_000, crate::math::MAX_PRICE_BAND_BPS);
    s.r.checkpoint("C's trailing stop closed 4 of 10 and is re-armed as a fixed stop for 6 at $99");

    // ── Block 5: C's own ask is filled in T's call ──
    s.block(18);
    s.place("c2", C, &limit(M110, SELL, cents(99, 50), 6, GTC, 0));
    let (_, rows) = s.key().place("t1", T, &limit(M110, BUY, cents(99, 50), 6, IOC, 0));
    let want = [
        "t1 placed 6 @ 99.50",
        "t1 x c2 6 @ 99.50",
        "c holds 0 on m110",
        "c_wait ended (11)",
        "c_stop ended (11)",
        "c_trail ended (11)", // re-armed, it is the last of C's list
        "t holds 6 on m110",
    ];
    assert_eq!(rows, want);
    assert_eq!(s.algos(C, M110), ["c_fixed"]);
    s.r.checkpoint("T bought the 6 C still held: C's re-armed, waiting and closePosition ones end");

    // ── Block 6: A's fixed stop belongs to no position: it works on the next one ──
    s.block(21);
    s.place("lp7", LP, &limit(M110, SELL, cents(99, 50), 3, GTC, 0));
    s.place("a4", A, &market(M110, BUY, 3, 0));
    s.place("a_stop_2", A, &close(M110, STOP_MARKET, SELL, px(89)));
    s.place("a_wait_2", A, &trail(SELL, px(120), 500, 3));
    s.r.checkpoint("A long 3 again, with two conditionals bound to it next to the old fixed stop");

    // ── Block 7: a push ends positions through a fire and through two liquidations ──
    //
    // The mark falls to $87.20. A's fixed stop closes its 3, and that match ends the two bound to
    // them: the stop at $89, due as well, does not fire any more. B's take-profit, a fixed one,
    // finds a long where it wanted to reduce a short (6). Then D and E, both under their
    // maintenance: the cancel-all before the close takes everything of D on M110 and of E on both
    // markets, the fixed ones too, with its own reason (3).
    s.block(30);
    s.place("lp8", LP, &limit(M110, BUY, cents(86, 90), 13, GTC, 0));
    let rows = s.key().push(M110, px(87));
    let want = [
        "a_fixed fired @ 90.00",
        "a_fixed placed 3 @ 0.00",
        "a_fixed x lp8 3 @ 86.90",
        "lp holds -21 on m110",
        "a_stop_2 ended (11)",
        "a_wait_2 ended (11)",
        "a holds 0 on m110",
        "b_fixed fired @ 88.00",
        "b_fixed ended (6)",
        "d_profit ended (3)",
        "d_wait ended (3)",
        "d_fixed ended (3)",
        "? placed 5 @ 0.00",
        "? x lp8 5 @ 86.90",
        "lp holds -16 on m110",
        "d holds 0 on m110",
        "d liquidated 5 on m110",
        "e episode",
        "e_profit ended (3)",
        "e_other ended (3)",
        "? placed 5 @ 79.00",
        "? x lp8 5 @ 86.90",
        "lp holds -11 on m110",
        "e holds 0 on m110",
        "e liquidated 5 on m110",
        "e episode over",
        "mark 110 87.20",
        "backlog 110 more false legs 0", // block 4 had left the deferred-work bit set
    ];
    assert_eq!(rows, want);
    let left = [(A, M111, "a_other"), (C, M110, "c_fixed"), (D, M111, "d_other")];
    for u in [A, B, C, D, E] {
        for m in [M110, M111] {
            let want: Vec<&str> =
                left.iter().filter(|x| (x.0, x.1) == (u, m)).map(|x| x.2).collect();
            assert_eq!(s.algos(u, m), want, "{u} on m{m}");
        }
    }
    s.finish(KEY_CALLS)
}
