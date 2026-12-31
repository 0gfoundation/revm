//! `position_end_budget` — v47: matches that end more positions than they may look at the
//! conditionals of (`docs/perpdex-v47-attached-tpsl-spec.md` §7,
//! `MAX_DEAD_CONDITIONAL_SCANS_PER_MATCH`), on one market (id 112, a 5x tier, no fees).
//!
//! T is short 5 and buys them back from five makers that are long 1 each, so one match ends six
//! positions. It looks at 128 conditionals at most, the taker's first, a whole account at a time,
//! and stops at the first account whose list does not fit. What counts is the length of the list:
//! T, G and H hold 32 each and J 31, of which only the last of each is a `closePosition` stop and
//! goes (reason 11); the others are for a fixed quantity and stay. K has two, one more than the
//! match may still look at: it loses neither, and the match does not go on to L, whose single stop
//! would fit. A second match ends the positions of T, G, H and J with 32 each: 128 fit exactly.
//!
//! K's two and L's one are dead but still listed, and a new long of the same size does not wake
//! them. L's goes with the match that ends L's next position (11). K keeps its next one: its
//! `closePosition` stop fires and is spent with reason 11, nothing placed; its waiting trailing
//! stop is spent with reason 11 when its activation price is reached, with no `AlgoOrderTriggered`.
use super::*;

const LP: Address = address!("a200000000000000000000000000000000000001");
const T: Address = address!("a200000000000000000000000000000000000002");
const G: Address = address!("a20000000000000000000000000000000000000a");
const H: Address = address!("a20000000000000000000000000000000000000b");
const J: Address = address!("a20000000000000000000000000000000000000c");
const K: Address = address!("a20000000000000000000000000000000000000d");
const L: Address = address!("a20000000000000000000000000000000000000e");
const M: u64 = 112;
/// The most conditionals an account may hold in one market.
const FULL: usize = 32;
/// KEY calls ([`Scene::key`]): the two matches, the one that takes L's stop, and the two pushes
/// that spend K's.
pub(in crate::tests) const KEY_CALLS: u64 = 5;

pub(in crate::tests) fn scenario() -> Recorder {
    let mut s = Scene::new(
        &[M],
        LP,
        &[
            (LP, "lp", 1_000_000),
            (T, "t_short", 10_000),
            (G, "g_long", 10_000),
            (H, "h_long", 10_000),
            (J, "j_long", 10_000),
            (K, "k_long_list_does_not_fit", 10_000),
            (L, "l_long_behind_k", 10_000),
        ],
    );
    s.push(M, px(100));
    s.r.checkpoint("setup: one market at $100, money in");

    // ── Block 2: T short 5, the makers long 1 each ──
    s.block(3);
    s.place("lp1", LP, &limit(M, SELL, px(100), 5, GTC, 0));
    s.place("lp2", LP, &limit(M, BUY, cents(99, 90), 5, GTC, 0));
    s.place("t1", T, &market(M, SELL, 5, 0));
    let makers = [("g", G), ("h", H), ("j", J), ("k", K), ("l", L)];
    for (name, u) in makers {
        s.place(&format!("{name}1"), u, &market(M, BUY, 1, 0));
    }
    s.r.checkpoint("T short 5 and five longs of 1, no conditional yet");

    // ── Block 3: 130 conditionals, and the match that ends the six positions ──
    s.block(6);
    let bound = |u| {
        let (side, trigger) = if u == T { (BUY, px(130)) } else { (SELL, px(80)) };
        algo(M, STOP_MARKET, side, trigger, 0, 0, CLOSE_POSITION)
    };
    let fixed = |u| {
        let (side, trigger) = if u == T { (BUY, px(200)) } else { (SELL, px(50)) };
        algo(M, STOP_MARKET, side, trigger, 0, 1, RO)
    };
    let lists = [("t", T, FULL), ("g", G, FULL), ("h", H, FULL), ("j", J, FULL - 1)];
    for (name, u, list) in lists {
        for n in 1..list {
            s.place(&format!("{name}_fixed{n}"), u, &fixed(u));
        }
        s.place(&format!("{name}_stop"), u, &bound(u));
    }
    s.place("k_stop", K, &bound(K));
    s.place("k_wait", K, &algo(M, TRAILING, SELL, px(110), 500, 1, RO));
    s.place("l_stop", L, &bound(L));
    for (name, u) in makers {
        s.place(&format!("{name}2"), u, &limit(M, SELL, cents(100, 50), 1, GTC, 0));
    }
    let (_, rows) = s.key().place("t2", T, &limit(M, BUY, cents(100, 50), 5, IOC, 0));
    let mut want = vec!["t2 placed 5 @ 100.50".to_string()];
    for (name, _) in makers {
        want.extend([format!("t2 x {name}2 1 @ 100.50"), format!("{name} holds 0")]);
    }
    want.extend(["t", "g", "h", "j"].map(|name| format!("{name}_stop ended (11)")));
    want.push("t holds 0".into());
    assert_eq!(rows, want);
    assert_eq!((s.algos(T, M).len(), s.algos(J, M).len()), (FULL - 1, FULL - 2));
    assert_eq!(s.algos(K, M), ["k_stop", "k_wait"]);
    assert_eq!(s.algos(L, M), ["l_stop"]);
    s.r.checkpoint("one match ended six positions and looked at 127 conditionals: K's and L's stay");

    // ── Block 4: the same without K and L, and J's list full too: 128 ──
    s.block(9);
    s.place("lp3", LP, &limit(M, SELL, px(100), 3, GTC, 0));
    s.place("lp4", LP, &limit(M, BUY, cents(99, 90), 3, GTC, 0));
    s.place("t3", T, &market(M, SELL, 3, 0));
    for (name, u) in &makers[..3] {
        s.place(&format!("{name}3"), *u, &market(M, BUY, 1, 0));
    }
    let stops =
        [("t_stop_2", T), ("g_stop_2", G), ("h_stop_2", H), ("j_stop_2", J), ("j_stop_3", J)];
    for (name, u) in stops {
        s.place(name, u, &bound(u));
    }
    for (name, u) in &makers[..3] {
        assert_eq!(s.algos(*u, M).len(), FULL);
        s.place(&format!("{name}4"), *u, &limit(M, SELL, cents(100, 50), 1, GTC, 0));
    }
    let (_, rows) = s.key().place("t4", T, &limit(M, BUY, cents(100, 50), 3, IOC, 0));
    let mut want = vec!["t4 placed 3 @ 100.50".to_string()];
    for (name, _) in &makers[..3] {
        want.extend([format!("t4 x {name}4 1 @ 100.50"), format!("{name} holds 0")]);
    }
    want.extend(stops.map(|(name, _)| format!("{name} ended (11)")));
    want.push("t holds 0".into());
    assert_eq!(rows, want);

    // ── Blocks 5, 6: the three that were left close nothing of the next longs ──
    s.block(15);
    s.place("lp5", LP, &limit(M, SELL, px(100), 2, GTC, 0));
    s.place("k3", K, &market(M, BUY, 1, 0));
    s.place("l3", L, &market(M, BUY, 1, 0));
    s.place("lp6", LP, &limit(M, BUY, px(100), 1, GTC, 0));
    let (_, rows) = s.key().place("l4", L, &market(M, SELL, 1, RO));
    let want = [
        "l4 placed 1 @ 0.00",
        "l4 x lp6 1 @ 100.00",
        "lp holds -1",
        "l_stop ended (11)",
        "l holds 0",
    ];
    assert_eq!(rows, want);
    let rows = s.key().push(M, px(79));
    assert_eq!(rows, ["k_stop fired @ 80.00", "k_stop ended (11)", "mark 112 79.05"]);
    s.block(30);
    let rows = s.key().push(M, px(112));
    assert_eq!(rows, ["k_wait ended (11)", "mark 112 112.00"], "never activated, never triggered");
    assert_eq!((s.algos(K, M), s.amount(K, M)), (vec![], 1));
    s.finish(KEY_CALLS)
}
