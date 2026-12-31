//! `batch_push` — v47's `updateIndexPrices` (`docs/perpdex-v47-batch-price-spec.md`) over six
//! markets (ids 130 to 135, 5x tiers, no fees). Every push of a price here is a batch, but for one.
//! M133 has windows of 30 s, the others of 15 s; M132 and M133 fund every 60 s.
//!
//! The order of the work shows in the logs: every market's price, every market's stops, every
//! market's liquidations.
//!
//! * One round takes M130 and M131 from $100 to $70. H, long the one and short the other, is
//!   judged on both new prices and keeps its positions; the two pushes one by one, run on a copy of
//!   the chain, liquidate it. S is long both and has a stop on M131, which fires before M130's
//!   liquidations and saves it; without the stop, on a copy, the same round liquidates it. L,
//!   ISOLATED on M130, is liquidated after that stop. M133's window is not newer: no row.
//! * A round with an item of every kind: price 0, not newer, above `maxPrice`, two good ones, a
//!   HALTED market (its index moves, its mark does not) and an unknown one. Sent again with prices
//!   that are in order, it works on the two refused markets alone; once more, on none.
//! * M134 is left out of a round that takes M132 down: K's leg in M134 is closed at the old mark,
//!   30 s old. In the same round both funding epochs end; and M135 being open again, T's stop
//!   fires, for 3 of its 5, the largest order there now, so that M135 has a `SweepBacklog` row.
//! * A round of M135 alone, HALTED again at $72.10: the 2 that T's stop has left are due at that
//!   mark and are not sold, because no stop of a halted market is looked at.
//! * The next round fires the 2, leaves M134 out again and takes M133 down: the mark of N's leg in
//!   M134 is past three intervals, so the leg stays open (`SweepBacklog` bit 5) and N stays in
//!   liquidation.
//! * M134's price is stale (an order that opens is refused) until a round has it again, with a
//!   stamp 60 s old: N's episode ends. In that round M131 rises and H's hedge breaks. The sweep of
//!   M130 closes both legs, M131's at a mark that is 60 s old as well: this call computed it.
//!
//! And the refusals of the whole call, in the order of the checks, and a round that is not newer.
use super::*;

const LP: Address = address!("a500000000000000000000000000000000000001");
/// Long on M135, with a stop, while that market is halted.
const T: Address = address!("a500000000000000000000000000000000000002");
/// Long M130, short M131, CROSSED.
const H: Address = address!("a50000000000000000000000000000000000000a");
/// Long M130 and M131, CROSSED, with a stop on M131.
const S: Address = address!("a50000000000000000000000000000000000000b");
/// Long M130, ISOLATED.
const L: Address = address!("a50000000000000000000000000000000000000c");
/// Long M132 and M134, CROSSED.
const K: Address = address!("a50000000000000000000000000000000000000d");
/// Long M133 and M134, CROSSED.
const N: Address = address!("a50000000000000000000000000000000000000e");
const M130: u64 = 130;
const M131: u64 = 131;
const M132: u64 = 132;
const M133: u64 = 133;
const M134: u64 = 134;
const M135: u64 = 135;
const MARKETS: [u64; 6] = [M130, M131, M132, M133, M134, M135];
const HALTED: u8 = 2;
/// KEY calls ([`Scene::key`]): the rounds that write a price.
pub(in crate::tests) const KEY_CALLS: u64 = 8;

/// A round: the six markets at these dollars.
fn round(dollars: [u64; 6]) -> Vec<(u64, u64)> {
    MARKETS.into_iter().zip(dollars.map(px)).collect()
}

/// The same without M134.
fn without_134(dollars: [u64; 6]) -> Vec<(u64, u64)> {
    round(dollars).into_iter().filter(|i| i.0 != M134).collect()
}

impl Scene {
    /// What `calls` would do here, on a copy of the chain that is then thrown away.
    fn what_if(&mut self, calls: &[(Address, Vec<u8>)]) -> Vec<String> {
        let logs = self.r.probe(|h| {
            for (from, input) in calls {
                let out = run_perp_dex_call(input, GAS, *from, U256::ZERO, false, h).unwrap();
                assert!(!out.reverted, "{}", revert_reason(&out.bytes));
                h.commit_tx();
            }
            std::mem::take(&mut h.logs)
        });
        let last = std::mem::replace(&mut self.logs, logs);
        let rows = self.trace();
        self.logs = last;
        rows
    }
}

pub(in crate::tests) fn scenario() -> Recorder {
    let mut s = Scene::new(
        &MARKETS,
        T,
        &[
            (LP, "lp", 1_000_000),
            (T, "t_stop_on_a_halted_market", 100_000),
            (H, "h_hedged", 405),
            (S, "s_saved_by_its_stop", 700),
            (L, "l_isolated_loser", 105),
            (K, "k_leg_in_a_missing_market", 405),
            (N, "n_leg_in_an_aged_market", 405),
        ],
    );

    // ── Block 1: windows and funding, the first round, the leverages ──
    for (m, interval) in [(M132, 15), (M133, 30)] {
        s.change_market(m, |u| {
            u.priceUpdateInterval = interval;
            u.fundingInterval = 60;
            u.interestRate = 500;
        });
    }
    let rows = s.key().push_all(T0, &round([100; 6]));
    assert_eq!(rows, MARKETS.map(|m| format!("mark {m} 100.00")));
    assert_eq!(s.r.calls.last().unwrap().gas, 320_000);
    s.r.ok(L, &setMarginTypeCall { marketId: M130, marginType: ISOLATED }.abi_encode());
    let legs = [(H, [M130, M131]), (S, [M130, M131]), (K, [M132, M134]), (N, [M133, M134])];
    for (u, markets) in legs {
        for m in markets {
            s.r.ok(u, &setLeverageCall { marketId: m, leverage: 5 }.abi_encode());
        }
    }
    s.r.ok(L, &setLeverageCall { marketId: M130, leverage: 5 }.abi_encode());
    s.r.checkpoint("setup: six markets at $100, money in, L ISOLATED on M130");

    // ── Block 2: the positions, all at $100 ──
    s.block(3);
    s.place("lp1", LP, &limit(M131, BUY, px(100), 10, GTC, 0));
    s.place("h1", H, &market(M131, SELL, 10, 0));
    for (name, m, qty) in [
        ("lp2", M130, 25),
        ("lp3", M131, 10),
        ("lp4", M132, 10),
        ("lp5", M133, 10),
        ("lp6", M134, 20),
        ("lp7", M135, 5),
    ] {
        s.place(name, LP, &limit(m, SELL, px(100), qty, GTC, 0));
    }
    for (name, u, m, qty) in [
        ("h2", H, M130, 10),
        ("s1", S, M130, 10),
        ("s2", S, M131, 10),
        ("l1", L, M130, 5),
        ("k1", K, M132, 10),
        ("k2", K, M134, 10),
        ("n1", N, M133, 10),
        ("n2", N, M134, 10),
        ("t1", T, M135, 5),
    ] {
        s.place(name, u, &market(m, BUY, qty, 0));
    }
    s.place("s_stop", S, &algo(M131, STOP_MARKET, SELL, px(90), 0, 10, RO));
    s.place("t_stop", T, &algo(M135, STOP_MARKET, SELL, px(90), 0, 5, RO));
    s.r.checkpoint("six markets at $100: H hedged, S and T with a stop, L ISOLATED, K and N");

    // ── Block 3: M130 and M131 fall together ──
    s.block(15);
    let ts = T0 + 15;
    s.place("lp8", LP, &limit(M130, BUY, px(70), 5, GTC, 0));
    s.place("lp9", LP, &limit(M131, BUY, px(70), 10, GTC, 0));
    let fall = round([70, 70, 100, 100, 100, 100]);
    let single = |m| {
        let u = updateIndexPriceCall { marketId: m, indexPrice: px(70), timestamp: ts };
        (ORACLE, u.abi_encode())
    };
    let rows = s.what_if(&[single(M130), single(M131)]);
    assert!(rows.contains(&"h liquidated 10 on m130".into()), "one by one: {rows:?}");
    let stop = cancelAlgoOrderCall { algoId: s.id("s_stop").into(), marketId: M131 };
    let rows = s.what_if(&[(S, stop.abi_encode()), (ORACLE, batch(ts, &fall))]);
    assert!(rows.contains(&"s liquidated 10 on m130".into()), "without its stop: {rows:?}");
    let rows = s.key().push_all(ts, &fall);
    let want = [
        "mark 130 70.00",
        "mark 131 70.00",
        "mark 132 100.00",
        "mark 134 100.00", // M133: its window is the old one
        "mark 135 100.00",
        "s_stop fired @ 90.00",
        "s_stop placed 10 @ 0.00",
        "s_stop x lp9 10 @ 70.00",
        "lp holds 10 on m131",
        "s holds 0 on m131",
        "? placed 5 @ 0.00",
        "? x lp8 5 @ 70.00",
        "lp holds -20 on m130",
        "l holds 0 on m130",
        "l liquidated 5 on m130",
    ];
    assert_eq!(rows, want);
    assert_eq!((s.amount(H, M130), s.amount(H, M131), s.amount(S, M130)), (10, -10, 10));
    s.r.checkpoint("$70 for M130 and M131 in one round: S's stop, then L; H and S keep the rest");

    // ── Block 4: refused rounds; one with every kind of item, and its resends ──
    s.block(30);
    let ts = T0 + 30;
    let raw = |ids: &[u64], prices: usize, timestamp| {
        let prices = vec![px(70); prices];
        updateIndexPricesCall { marketIds: ids.to_vec(), indexPrices: prices, timestamp }
            .abi_encode()
    };
    // Calldata that does not decode comes first. On a copy: the harness decodes every call here.
    let cut = &raw(&[M130, M131], 2, ts)[..100];
    let out = s.r.probe(|h| run_perp_dex_call(cut, GAS, T, U256::ZERO, false, h)).unwrap();
    assert_eq!(revert_reason(&out.bytes), "updateIndexPrices: invalid calldata");
    // Each has the mistakes that are judged after its own, too.
    s.refused(T, &raw(&[], 1, ts + 61), "not authorised: caller is not oracle");
    let seventeen: Vec<u64> = (1..=17).rev().collect();
    for (ids, prices, text) in [
        (&[][..], 1, "expected 1 to 16 markets"),
        (&seventeen, 1, "expected 1 to 16 markets"),
        (&[M131, M130], 1, "marketIds and indexPrices differ in length"),
        (&[M131, M130], 2, "marketIds must be strictly ascending"),
        (&[M130, M130], 2, "marketIds must be strictly ascending"),
        (&[M130, M131], 2, "timestamp is more than 60 s ahead of the block"),
    ] {
        s.refused(ORACLE, &raw(ids, prices, ts + 61), &format!("updateIndexPrices: {text}"));
    }
    assert_eq!(s.push_all(ts - 1, &fall), [""; 0], "the window of the last round: nothing");
    let status = |status| setMarketStatusCall { marketId: M135, status }.abi_encode();
    s.r.ok(ADMIN, &status(HALTED));
    assert_eq!(s.push(M131, px(70)), ["mark 131 70.00"]);
    let mut items = round([0, 65, 0, 100, 100, 70]);
    items[2].1 = 100_000_001;
    items.push((999, px(1)));
    let rows = s.key().push_all(ts, &items);
    let want = [
        "skipped 130 stage 0: updateIndexPrice: indexPrice must be > 0",
        "skipped 132 stage 0: updateIndexPrice: indexPrice exceeds market maximum",
        "mark 133 100.00",
        "mark 134 100.00",
        "mark 135 100.00", // frozen, whatever the index
        "skipped 999 stage 0: updateIndexPrice: unknown market",
    ];
    assert_eq!(rows, want);
    assert_eq!(s.algos(T, M135), ["t_stop"]);
    let again = round([70, 65, 100, 90, 90, 80]);
    assert_eq!(s.key().push_all(ts, &again), ["mark 130 70.00", "mark 132 100.00"]);
    assert_eq!(s.push_all(ts, &again), [""; 0]);
    s.r.checkpoint("a round of seven items, two of them priced by its resend; M135 halted");

    // ── Block 5: M134 is missing, its mark two intervals old ──
    s.block(60);
    s.r.ok(ADMIN, &status(0));
    s.place("lp10", LP, &limit(M132, BUY, px(62), 10, GTC, 0));
    s.place("lp11", LP, &limit(M134, BUY, px(99), 20, GTC, 0));
    s.place("lp12", LP, &limit(M135, BUY, px(70), 5, GTC, 0));
    s.update_market(M135, 3, crate::math::MAX_PRICE_BAND_BPS);
    let rows = s.key().push_all(T0 + 60, &without_134([70, 70, 62, 100, 0, 70]));
    let want = [
        "mark 130 70.00",
        "mark 131 70.00",
        "mark 132 62.00",
        "funding 132 500",
        "mark 133 100.00",
        "funding 133 500",
        "mark 135 72.10",
        "t_stop fired @ 90.00",
        "t_stop placed 3 @ 0.00",
        "t_stop x lp12 3 @ 70.00",
        "lp holds -2 on m135",
        "t holds 2 on m135",
        "k episode",
        "? placed 10 @ 61.06",
        "? x lp10 10 @ 62.00",
        "lp holds 0 on m132",
        "k holds 0 on m132",
        "k liquidated 10 on m132",
        "? placed 10 @ 97.54",
        "? x lp11 10 @ 99.00",
        "lp holds -10 on m134",
        "k holds 0 on m134",
        "k liquidated 10 on m134",
        "k episode over",
        "backlog 135 more true legs 2",
    ];
    assert_eq!(rows, want);
    s.r.checkpoint("M134 left out: K's leg there closed at its old mark by M132's sweep");

    // ── Block 6: M135 alone, HALTED, at a mark that T's stop is due at ──
    //
    // The 2 it still has to sell wait since block 5. A halted market is not swept.
    s.block(75);
    s.r.ok(ADMIN, &status(HALTED));
    assert_eq!(s.key().push_all(T0 + 75, &[(M135, px(70))]), ["mark 135 72.10"]);
    assert_eq!((s.algos(T, M135), s.amount(T, M135)), (vec!["t_stop".into()], 2));
    s.r.ok(ADMIN, &status(0));

    // ── Block 7: missing again, past three intervals ──
    s.block(90);
    s.place("lp13", LP, &limit(M133, BUY, px(61), 10, GTC, 0));
    let rows = s.key().push_all(T0 + 90, &without_134([70, 70, 62, 61, 0, 70]));
    let want = [
        "mark 130 70.00",
        "mark 131 70.00",
        "mark 132 62.00",
        "mark 133 61.01", // the last epoch's rate is in it
        "mark 135 70.00",
        "t_stop fired @ 90.00",
        "t_stop placed 2 @ 0.00",
        "t_stop x lp12 2 @ 70.00",
        "lp holds 0 on m135",
        "t holds 0 on m135",
        "n episode",
        "? placed 10 @ 60.46",
        "? x lp13 10 @ 61.00",
        "lp holds 0 on m133",
        "n holds 0 on m133",
        "n liquidated 10 on m133",
        "backlog 133 more false legs 32",
        "backlog 135 more false legs 0",
    ];
    assert_eq!(rows, want);
    assert_eq!(s.amount(N, M134), 10);
    s.r.checkpoint("M134's mark is 60 s old: N's leg there stays open, N stays in liquidation");

    // ── Block 8: M134's price is stale; a round with an old stamp brings it back ──
    //
    // M131 rises to $110 in it: H has lost $300 on the one leg and $100 on the other.
    s.block(165);
    let bid = limit(M134, BUY, px(50), 1, GTC, 0);
    let stale = "placeOrder: market price is stale; only reduce-only orders are accepted";
    s.refused(T, &bid, stale);
    // LP is short there as well, so it may only reduce, in every market.
    s.place("lp14", LP, &limit(M130, BUY, px(70), 10, GTC, RO));
    s.place("lp15", LP, &limit(M131, SELL, px(110), 10, GTC, RO));
    let rows = s.key().push_all(T0 + 105, &round([70, 110, 62, 61, 100, 70]));
    let want = [
        "mark 130 70.00",
        "mark 131 110.00",
        "mark 132 62.00",
        "mark 134 99.00", // M133: its window is the old one
        "mark 135 70.00",
        "h episode",
        "? placed 10 @ 69.81",
        "? x lp14 10 @ 70.00",
        "lp holds -10 on m130",
        "h holds 0 on m130",
        "h liquidated 10 on m130",
        "? placed 10 @ 110.50",
        "? x lp15 10 @ 110.00",
        "lp holds 0 on m131",
        "h holds 0 on m131",
        "h liquidated -10 on m131",
        "h episode over",
        "? placed 10 @ 98.55",
        "? x lp11 10 @ 99.00",
        "lp holds 0 on m134",
        "n holds 0 on m134",
        "n liquidated 10 on m134",
        "n episode over",
    ];
    assert_eq!(rows, want);
    let windows = super::rows::<I::MarkPriceUpdated>(&s.logs);
    assert!(windows.iter().all(|w| w.priceWindowTs == T0 + 105), "60 s old, every mark of it");
    assert_eq!(s.place("t2", T, &bid).1, ["t2 placed 1 @ 50.00", "t2 rested 1 @ 50.00"]);
    s.finish(KEY_CALLS)
}
