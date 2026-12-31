//! `batch_faults` — v47: `updateIndexPrices` over four markets (ids 140 to 143, 5x tiers, no fees)
//! of which three meet an engine fault, one in each stage
//! (`docs/perpdex-v47-batch-price-spec.md` §5).
//!
//! No call can produce such a fault, so the vehicles are those of `engine_faults`: between two
//! blocks three COMMITTED records are replaced by the byte 0xc1, and restored after the next block.
//! The round of that block takes all four markets from $100 to $80:
//!
//! * M140, stage 0: its premium accumulator does not decode. No price;
//! * M141, stage 1: its list of trigger prices does not decode. The price stands, A's stop there
//!   does not run, and the market has no liquidation sweep. A push of M141 alone reverts whole;
//! * M142, stage 2: the list of accounts with a position there does not decode. B's stop has fired
//!   and stands; B, under its maintenance, is not looked at;
//! * M143 is sound. Its sweep finds A, long there too, under its maintenance: the episode begins
//!   with A's orders, meets M141's list and is rolled back, and A is QUARANTINED (kind 1).
//!
//! The round is sent again with the records restored: only M140 has something to do. The next round
//! runs what M141 and M142 had missed, and passes A over until the admin re-arms it.
//!
//! A's bid with TP/SL on M143, filled in part before, is still in the book of a quarantined
//! account. T meets it: cancelled with reason 3, and resolved at the end of T's match with legs for
//! what had filled, unlike the entries that a liquidation's cancel-all removes.
//!
//! Not swept by `tests::fault_sweep`: its faults are on purpose.
use super::*;
use crate::interface::IPerpDex::{getLiquidationQuarantineCall, rearmLiquidationCall};
use perp_core::keys::{algo_down_prices_key, position_registry_key, premium_accumulator_key};

const LP: Address = address!("a600000000000000000000000000000000000001");
const T: Address = address!("a600000000000000000000000000000000000002");
/// CROSSED: long M141 with a stop, and long M143 with an entry that carries TP/SL.
const A: Address = address!("a60000000000000000000000000000000000000a");
/// ISOLATED: long M142, with a stop for a part.
const B: Address = address!("a60000000000000000000000000000000000000b");
const M140: u64 = 140;
const M141: u64 = 141;
const M142: u64 = 142;
const M143: u64 = 143;
const MARKETS: [u64; 4] = [M140, M141, M142, M143];
/// The vehicle: no msgpack value starts with this byte, and no list of prices or of accounts is one
/// byte long.
const CORRUPT: u8 = 0xc1;

/// A round: the four markets at one price.
fn round(dollars: u64) -> [(u64, u64); 4] {
    MARKETS.map(|m| (m, px(dollars)))
}

/// `(inLiquidation, crossQuarantined)` of A, read by T in a recorded call.
fn quarantine(s: &mut Scene) -> (bool, bool) {
    s.r.ok(T, &getLiquidationQuarantineCall { user: A }.abi_encode());
    let q = getLiquidationQuarantineCall::abi_decode_returns(&s.r.last_ret).unwrap();
    assert!(q.isolatedMarketIds.is_empty());
    (q.inLiquidation, q.crossQuarantined)
}

pub(in crate::tests) fn scenario() -> Recorder {
    let mut s = Scene::new(
        &MARKETS,
        T,
        &[
            (LP, "lp", 1_000_000),
            (T, "t_taker", 100_000),
            (A, "a_cross_quarantined", 500),
            (B, "b_isolated_not_looked_at", 105),
        ],
    );

    // ── Block 1: M140 funds, so that it has a premium accumulator; the first round ──
    s.change_market(M140, |u| {
        u.fundingInterval = 60;
        u.interestRate = 500;
    });
    s.push_all(T0, &round(100));
    s.r.ok(B, &setMarginTypeCall { marketId: M142, marginType: ISOLATED }.abi_encode());
    for (u, m) in [(A, M141), (A, M143), (B, M142)] {
        s.r.ok(u, &setLeverageCall { marketId: m, leverage: 5 }.abi_encode());
    }
    s.r.checkpoint("setup: four markets at $100, money in, B ISOLATED on M142");

    // ── Block 2: A long 10 on M141 and 11 on M143, B long 5 on M142 ──
    s.block(3);
    for (name, m, qty) in [("lp1", M141, 10), ("lp2", M142, 5), ("lp3", M143, 10)] {
        s.place(name, LP, &limit(m, SELL, px(100), qty, GTC, 0));
    }
    for (name, u, m, qty) in [("a1", A, M141, 10), ("b1", B, M142, 5), ("a2", A, M143, 10)] {
        s.place(name, u, &market(m, BUY, qty, 0));
    }
    s.place("a_stop", A, &algo(M141, STOP_MARKET, SELL, px(90), 0, 10, RO));
    s.place("b_stop", B, &algo(M142, STOP_MARKET, SELL, px(90), 0, 2, RO));
    s.place("a3", A, &entry(M143, BUY, px(95), 4, px(130), px(50)));
    s.place("t1", T, &limit(M143, SELL, px(95), 1, IOC, 0));
    for (name, m, qty) in [("lp4", M141, 10), ("lp5", M142, 5), ("lp6", M143, 14)] {
        s.place(name, LP, &limit(m, BUY, px(79), qty, GTC, 0));
    }
    s.r.checkpoint("A long on M141 and M143, its entry a3 with 1 of 4 filled; B long on M142");

    // ── Block 3: the vehicles, a single push of M141, and the round ──
    assert_eq!(s.r.open_calls, 0, "the vehicles go in at a block boundary");
    let keys =
        [premium_accumulator_key(M140), algo_down_prices_key(M141), position_registry_key(M142)];
    let vehicle = || (vec![CORRUPT], None);
    let saved = keys.map(|k| s.r.h.committed.insert(k, vehicle()).expect("a committed record"));
    s.block(15);
    let ts = T0 + 15;
    s.r.faults = true;
    let single = updateIndexPriceCall { marketId: M141, indexPrice: px(80), timestamp: ts };
    let reverted = s.r.send(ORACLE, &single.abi_encode()).expect_err("it reverts whole");
    assert_eq!(reverted, "corrupt trigger-price list blob");
    let rows = s.push_all(ts, &round(80));
    s.r.faults = false;
    let want = [
        "skipped 140 stage 0: msgpack decode error",
        "mark 141 80.00",
        "mark 142 80.00",
        "mark 143 80.00",
        "skipped 141 stage 1: corrupt trigger-price list blob",
        "b_stop fired @ 90.00",
        "b_stop placed 2 @ 0.00",
        "b_stop x lp5 2 @ 79.00",
        "lp holds -3 on m142",
        "b holds 3 on m142",
        "skipped 142 stage 2: corrupt position-registry blob",
        "a skipped on m143 kind 1 quarantined true: corrupt trigger-price list blob",
    ];
    assert_eq!(rows, want);
    // M141's price is fresh: the market takes an order that opens.
    let (_, rows) = s.place("t2", T, &limit(M141, BUY, px(70), 1, GTC, 0));
    assert_eq!(rows, ["t2 placed 1 @ 70.00", "t2 rested 1 @ 70.00"]);
    s.r.end_block();
    for (key, was) in keys.into_iter().zip(saved) {
        let (left, _) = s.r.h.committed.insert(key, was).unwrap();
        assert_eq!(left, [CORRUPT], "nothing of the block wrote it");
    }
    s.r.checkpoint("a fault in each stage of the round; read with the three records restored");

    // ── Block 4: the round again; a quarantined account's entry in the book ──
    s.block(18);
    assert_eq!(s.push_all(ts, &round(80)), ["mark 140 80.00"]);
    assert_eq!(quarantine(&mut s), (false, true));
    let (_, rows) = s.place("t3", T, &limit(M143, SELL, px(79), 3, IOC, 0));
    let want = [
        "t3 placed 3 @ 79.00",
        "a3 cancelled (3)",
        "t3 x lp6 3 @ 79.00",
        "lp holds -7 on m143",
        "a3 resolved 1 (0)",
        "a3.tp armed 1 @ 130.00",
        "a3.sl armed 1 @ 50.00",
        "t holds -4 on m143",
    ];
    assert_eq!(rows, want);
    s.r.checkpoint("M140 caught up; A's entry cancelled in T's match (3), legs for the 1 filled");

    // ── Blocks 5 to 7: the next round, the re-arm, the round after it ──
    s.block(30);
    let rows = s.push_all(T0 + 30, &round(80));
    let want = [
        "mark 140 80.00",
        "mark 141 82.40",
        "mark 142 80.00",
        "mark 143 80.00",
        "a_stop fired @ 90.00",
        "a_stop placed 10 @ 0.00",
        "a_stop x lp4 10 @ 79.00",
        "lp holds 0 on m141",
        "a holds 0 on m141",
        "? placed 3 @ 0.00",
        "? x lp5 3 @ 79.00",
        "lp holds 0 on m142",
        "b holds 0 on m142",
        "b liquidated 3 on m142",
    ];
    assert_eq!(rows, want);
    let a = s.r.view(&getAccountMarginCall { user: A, marketIds: MARKETS.to_vec() });
    assert!(a.crossMarginBalance < i128::from(a.totalMaintMargin), "A is due, and passed over");
    s.r.checkpoint("M141's stop and M142's liquidation, a round late; A is passed over");
    s.block(33);
    let rearm = rearmLiquidationCall { user: A, marketId: M143, kind: 1 };
    s.r.ok(ADMIN, &rearm.abi_encode());
    assert_eq!(quarantine(&mut s), (false, false));
    s.block(45);
    let rows = s.push_all(T0 + 45, &round(80));
    let want = [
        "mark 140 80.00",
        "mark 141 80.00",
        "mark 142 80.00",
        "mark 143 80.00",
        "a episode",
        "a3.tp ended (3)",
        "a3.sl ended (3)",
        "? placed 11 @ 73.19",
        "? x lp6 11 @ 79.00",
        "lp holds 4 on m143",
        "a holds 0 on m143",
        "a liquidated 11 on m143",
        "a episode over",
    ];
    assert_eq!(rows, want);
    s.finish(0)
}
