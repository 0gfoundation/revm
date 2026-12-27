use super::*;

fn id(n: u8) -> [u8; 32] {
    [n; 32]
}

#[test]
fn up_prices_are_ascending_and_down_prices_descending() {
    let mut ctx = make_ctx();
    for (p, n) in [(300u64, 1u8), (100, 2), (200, 3)] {
        storage::algo_index_insert(&mut ctx, MARKET_ID, true, p, id(n)).unwrap();
        storage::algo_index_insert(&mut ctx, MARKET_ID, false, p, id(n)).unwrap();
    }
    assert_eq!(
        storage::load_algo_up_prices(&mut ctx, MARKET_ID).unwrap(),
        vec![100, 200, 300],
        "up list ASC — fires on mark >= trigger, so the LOWEST trigger fires first"
    );
    assert_eq!(
        storage::load_algo_down_prices(&mut ctx, MARKET_ID).unwrap(),
        vec![300, 200, 100],
        "down list DESC — fires on mark <= trigger, so the HIGHEST trigger fires first"
    );
}

#[test]
fn a_price_leaves_the_sorted_list_only_when_its_level_empties() {
    let mut ctx = make_ctx();
    storage::algo_index_insert(&mut ctx, MARKET_ID, true, 100, id(1)).unwrap();
    storage::algo_index_insert(&mut ctx, MARKET_ID, true, 100, id(2)).unwrap();
    assert_eq!(storage::load_algo_up_prices(&mut ctx, MARKET_ID).unwrap(), vec![100]);

    storage::algo_index_remove(&mut ctx, MARKET_ID, true, 100, &id(1)).unwrap();
    assert_eq!(
        storage::load_algo_up_prices(&mut ctx, MARKET_ID).unwrap(),
        vec![100],
        "one order left at this price — the price must stay, or the sweep would skip it"
    );
    assert_eq!(storage::load_algo_level(&mut ctx, MARKET_ID, true, 100).unwrap(), vec![id(2)]);

    storage::algo_index_remove(&mut ctx, MARKET_ID, true, 100, &id(2)).unwrap();
    assert!(
        storage::load_algo_up_prices(&mut ctx, MARKET_ID).unwrap().is_empty(),
        "level empty — the price must go, or the sweep walks a price with nothing behind it"
    );
}

#[test]
fn removing_an_unindexed_order_is_a_no_op() {
    let mut ctx = make_ctx();
    storage::algo_index_insert(&mut ctx, MARKET_ID, true, 100, id(1)).unwrap();
    // Idempotent on purpose: cancel, liquidation cancel-all and the sweep can all reach the
    // same order, and the second remover must not corrupt the price list.
    storage::algo_index_remove(&mut ctx, MARKET_ID, true, 100, &id(9)).unwrap();
    storage::algo_index_remove(&mut ctx, MARKET_ID, true, 100, &id(1)).unwrap();
    storage::algo_index_remove(&mut ctx, MARKET_ID, true, 100, &id(1)).unwrap();
    assert!(storage::load_algo_up_prices(&mut ctx, MARKET_ID).unwrap().is_empty());
}

#[test]
fn the_two_directions_are_independent_at_the_same_price() {
    let mut ctx = make_ctx();
    storage::algo_index_insert(&mut ctx, MARKET_ID, true, 100, id(1)).unwrap();
    storage::algo_index_insert(&mut ctx, MARKET_ID, false, 100, id(2)).unwrap();
    storage::algo_index_remove(&mut ctx, MARKET_ID, true, 100, &id(1)).unwrap();
    assert!(storage::load_algo_up_prices(&mut ctx, MARKET_ID).unwrap().is_empty());
    assert_eq!(
        storage::load_algo_down_prices(&mut ctx, MARKET_ID).unwrap(),
        vec![100],
        "a STOP and a TAKE_PROFIT can share a trigger price and must not evict each other"
    );
}

#[test]
fn orders_at_one_trigger_price_keep_placement_order() {
    let mut ctx = make_ctx();
    for n in [5u8, 3, 9] {
        storage::algo_index_insert(&mut ctx, MARKET_ID, true, 100, id(n)).unwrap();
    }
    assert_eq!(
        storage::load_algo_level(&mut ctx, MARKET_ID, true, 100).unwrap(),
        vec![id(5), id(3), id(9)],
        "FIFO by placement, mirroring the book's level queue"
    );
}

/// The stored bytes of the up (`true`) or down trigger level at `price`.
fn level_blob(ctx: &mut TestCtx, trigger_up: bool, price: u64) -> Vec<u8> {
    storage::load_blob(ctx, level_key(trigger_up, price)).unwrap()
}

fn level_key(trigger_up: bool, price: u64) -> primitives::B256 {
    if trigger_up {
        storage::keys::algo_up_level_key(MARKET_ID, price)
    } else {
        storage::keys::algo_down_level_key(MARKET_ID, price)
    }
}

/// A level is the ids' own bytes, one after the other, and nothing else (v47).
#[test]
fn a_level_is_stored_as_raw_concatenated_ids() {
    let mut ctx = make_ctx();
    for trigger_up in [true, false] {
        for n in [5u8, 3, 9] {
            storage::algo_index_insert(&mut ctx, MARKET_ID, trigger_up, 100, id(n)).unwrap();
        }
        assert_eq!(level_blob(&mut ctx, trigger_up, 100), [id(5), id(3), id(9)].concat());
        storage::algo_index_remove(&mut ctx, MARKET_ID, trigger_up, 100, &id(3)).unwrap();
        assert_eq!(level_blob(&mut ctx, trigger_up, 100), [id(5), id(9)].concat());
    }
}

fn prices_key(trigger_up: bool) -> primitives::B256 {
    if trigger_up {
        storage::keys::algo_up_prices_key(MARKET_ID)
    } else {
        storage::keys::algo_down_prices_key(MARKET_ID)
    }
}

/// The stored bytes of the up (`true`) or down price list.
fn prices_blob(ctx: &mut TestCtx, trigger_up: bool) -> Vec<u8> {
    storage::load_blob(ctx, prices_key(trigger_up)).unwrap()
}

/// A price list is 8 big-endian bytes per price, in walk order, and nothing else (v47).
#[test]
fn a_price_list_is_stored_as_raw_big_endian_prices() {
    let mut ctx = make_ctx();
    for (trigger_up, prices) in [(true, [100, 0x1234, 1 << 40]), (false, [1 << 40, 0x1234, 100])] {
        for (n, p) in [(1u8, 0x1234u64), (2, 1 << 40), (3, 100)] {
            storage::algo_index_insert(&mut ctx, MARKET_ID, trigger_up, p, id(n)).unwrap();
        }
        let bytes = |prices: &[u64]| prices.iter().map(|p| p.to_be_bytes()).collect::<Vec<_>>().concat();
        assert_eq!(prices_blob(&mut ctx, trigger_up), bytes(&prices), "up {trigger_up}");
        storage::algo_index_remove(&mut ctx, MARKET_ID, trigger_up, 0x1234, &id(1)).unwrap();
        assert_eq!(prices_blob(&mut ctx, trigger_up), bytes(&[prices[0], prices[2]]));
    }
    assert_eq!(
        prices_blob(&mut ctx, true),
        [0, 0, 0, 0, 0, 0, 0, 100, 0, 0, 1, 0, 0, 0, 0, 0],
        "big-endian, as the other packed blobs"
    );
}

/// A price list that is not whole 8-byte prices is refused by its reader and by every edit that
/// has to change it, and is not written over. An edit that leaves the prices as they are does not
/// read it.
#[test]
fn a_misaligned_price_list_is_refused_and_left_alone() {
    for bad_len in [1usize, 7, 9, 15] {
        let bad = vec![0xab; bad_len];
        for trigger_up in [true, false] {
            let mut ctx = make_ctx();
            storage::algo_index_insert(&mut ctx, MARKET_ID, trigger_up, 100, id(1)).unwrap();
            storage::store_blob(&mut ctx, prices_key(trigger_up), &bad).unwrap();
            storage::algo_index_insert(&mut ctx, MARKET_ID, trigger_up, 100, id(2)).unwrap();
            storage::algo_index_remove(&mut ctx, MARKET_ID, trigger_up, 100, &id(2)).unwrap();
            let load = if trigger_up {
                storage::load_algo_up_prices(&mut ctx, MARKET_ID)
            } else {
                storage::load_algo_down_prices(&mut ctx, MARKET_ID)
            };
            // Each edit under a checkpoint of its own, as in a call: the level goes back with it.
            let mut edit = |f: &dyn Fn(&mut TestCtx) -> Result<(), PerpError>| {
                let cp = JournalTr::checkpoint(ctx.journal_mut());
                let r = f(&mut ctx);
                JournalTr::checkpoint_revert(ctx.journal_mut(), cp);
                r
            };
            let results = [
                load.map(|_| ()),
                edit(&|c| storage::algo_index_insert(c, MARKET_ID, trigger_up, 200, id(3))),
                edit(&|c| storage::algo_index_remove(c, MARKET_ID, trigger_up, 100, &id(1))),
                edit(&|c| storage::algo_index_remove_front(c, MARKET_ID, trigger_up, 100, 1)),
            ];
            for r in results {
                let e = format!("{:?}", r.unwrap_err());
                assert!(e.contains("corrupt trigger-price list blob"), "{bad_len}: {e}");
            }
            assert_eq!(prices_blob(&mut ctx, trigger_up), bad);
        }
    }
}

/// Every removal that takes a level's last id deletes the key (an empty value) and drops the price,
/// by one id or from the front: a market walks through many trigger prices, and each would leave a
/// row behind for ever otherwise. With the last price goes the price list's key.
#[test]
fn an_emptied_level_is_deleted_by_either_removal() {
    let mut ctx = make_ctx();
    for trigger_up in [true, false] {
        for by_front in [true, false] {
            storage::algo_index_insert(&mut ctx, MARKET_ID, trigger_up, 100, id(1)).unwrap();
            assert_eq!(level_blob(&mut ctx, trigger_up, 100).len(), 32);
            if by_front {
                storage::algo_index_remove_front(&mut ctx, MARKET_ID, trigger_up, 100, 1).unwrap();
            } else {
                storage::algo_index_remove(&mut ctx, MARKET_ID, trigger_up, 100, &id(1)).unwrap();
            }
            assert!(level_blob(&mut ctx, trigger_up, 100).is_empty(), "the key is deleted");
            assert!(prices_blob(&mut ctx, trigger_up).is_empty(), "the price list's too");
        }
    }
    assert!(storage::load_algo_up_prices(&mut ctx, MARKET_ID).unwrap().is_empty());
    assert!(storage::load_algo_down_prices(&mut ctx, MARKET_ID).unwrap().is_empty());
}

/// A level that is not whole 32-byte ids is refused by the reader and by every edit, with the book
/// level's own text, and no edit writes over it.
#[test]
fn a_misaligned_level_is_refused_and_left_alone() {
    let mut ctx = make_ctx();
    for bad_len in [1usize, 31, 33, 63] {
        let bad = vec![0xab; bad_len];
        storage::store_blob(&mut ctx, level_key(false, 100), &bad).unwrap();
        let ctx = &mut ctx;
        let results = [
            storage::load_algo_level(ctx, MARKET_ID, false, 100).map(|_| ()),
            storage::algo_index_insert(ctx, MARKET_ID, false, 100, id(1)),
            storage::algo_index_remove(ctx, MARKET_ID, false, 100, &id(0xab)),
            storage::algo_index_remove_front(ctx, MARKET_ID, false, 100, 1),
        ];
        for r in results {
            let e = format!("{:?}", r.unwrap_err());
            assert!(e.contains("corrupt order-id queue blob"), "{bad_len}: {e}");
        }
        assert_eq!(level_blob(ctx, false, 100), bad);
    }
    assert!(storage::load_algo_down_prices(&mut ctx, MARKET_ID).unwrap().is_empty());
}

/// The sweep passes over an id of its snapshot whose order is gone and does not edit the index for
/// it: every path that deletes a conditional takes it out of its level itself. The id here is
/// planted, which no engine path does, so that the index shows whether the sweep touched it.
#[test]
fn the_sweep_passes_over_an_id_without_an_order_and_leaves_the_index_alone() {
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    seed_position_account(&mut ctx, ALICE, QTY, -ENTRY_VALUE, MARGIN, 5, USER_WALLET as i64);
    place_order(&mut ctx, MAKER, Side::Buy as u8, 9_400, QTY as u64);
    storage::algo_index_insert(&mut ctx, MARKET_ID, false, 9_500, id(0xee)).unwrap();
    crate::trading::algo::run_place_algo_order(
        &crate::interface::IPerpDex::placeAlgoOrderCall {
            algoType: 0,
            marketId: MARKET_ID,
            side: Side::Sell as u8,
            orderType: crate::types::AlgoOrderType::StopMarket as u8,
            triggerPrice: 9_500,
            price: 0,
            quantity: QTY as u64,
            tif: 0,
            workingType: 0,
            clientAlgoId: FixedBytes::default(),
            flags: 1,
        }
        .abi_encode(),
        ALICE,
        &mut ctx,
    )
    .unwrap();

    oracle_tick(&mut ctx, 9_500, 31);

    assert_eq!(position(&mut ctx, ALICE).amount, 0, "the stop behind it fired");
    assert_eq!(level_blob(&mut ctx, false, 9_500), id(0xee), "the planted id is still listed");
    assert_eq!(storage::load_algo_down_prices(&mut ctx, MARKET_ID).unwrap(), vec![9_500]);
}

// ── The grouped edits (v47) ──────────────────────────────────────────────────────────────────

use storage::AlgoIndexSlot;

fn slot(trigger_up: bool, trigger_price: u64, n: u8) -> AlgoIndexSlot {
    AlgoIndexSlot { trigger_up, trigger_price, order_id: id(n) }
}

fn writes(ctx: &mut TestCtx) -> u64 {
    JournalTr::perp_write_count(ctx.journal_mut())
}

/// Several orders at one price, in both directions at once: one write per level, one per price
/// list, and each level in the order given.
#[test]
fn a_grouped_insert_writes_each_level_and_each_price_list_once() {
    let mut ctx = make_ctx();
    storage::algo_index_insert(&mut ctx, MARKET_ID, true, 200, id(1)).unwrap();
    let w = writes(&mut ctx);
    let slots = [
        slot(true, 300, 2),
        slot(false, 200, 3),
        slot(true, 200, 4),
        slot(true, 100, 5),
        slot(false, 200, 6),
        slot(true, 300, 7),
        slot(false, 400, 8),
        slot(true, 300, 9),
    ];
    storage::algo_index_insert_many(&mut ctx, MARKET_ID, &slots).unwrap();
    assert_eq!(writes(&mut ctx) - w, 3 + 1 + 2 + 1, "3 up levels, 2 down levels, 2 price lists");
    assert_eq!(storage::load_algo_up_prices(&mut ctx, MARKET_ID).unwrap(), vec![100, 200, 300]);
    assert_eq!(storage::load_algo_down_prices(&mut ctx, MARKET_ID).unwrap(), vec![400, 200]);
    for (trigger_up, price, ids) in [
        (true, 100, vec![id(5)]),
        (true, 200, vec![id(1), id(4)]),
        (true, 300, vec![id(2), id(7), id(9)]),
        (false, 200, vec![id(3), id(6)]),
        (false, 400, vec![id(8)]),
    ] {
        let level = storage::load_algo_level(&mut ctx, MARKET_ID, trigger_up, price).unwrap();
        assert_eq!(level, ids, "up {trigger_up} at {price}");
    }

    // Prices that are all listed already: the price lists are not rewritten.
    let w = writes(&mut ctx);
    let slots = [slot(true, 100, 10), slot(false, 400, 11), slot(true, 100, 12)];
    storage::algo_index_insert_many(&mut ctx, MARKET_ID, &slots).unwrap();
    assert_eq!(writes(&mut ctx) - w, 2);

    let w = writes(&mut ctx);
    storage::algo_index_insert_many(&mut ctx, MARKET_ID, &[]).unwrap();
    storage::algo_index_remove_many(&mut ctx, MARKET_ID, &[]).unwrap();
    assert_eq!(writes(&mut ctx) - w, 0);
}

/// The removal's counterpart: one write per level that held one of the ids, one per price list that
/// lost a price; what is not indexed (an unknown id, a wrong price or direction, an id named twice)
/// costs nothing and changes nothing.
#[test]
fn a_grouped_removal_writes_each_level_and_each_price_list_once() {
    let mut ctx = make_ctx();
    let slots: Vec<_> = (1..=4)
        .map(|n| slot(true, 100, n))
        .chain((5..=6).map(|n| slot(true, 200, n)))
        .chain((7..=8).map(|n| slot(false, 100, n)))
        .collect();
    storage::algo_index_insert_many(&mut ctx, MARKET_ID, &slots).unwrap();

    let w = writes(&mut ctx);
    let gone = [
        slot(true, 200, 6),
        slot(true, 100, 3),
        slot(true, 200, 5),
        slot(true, 100, 1),
        slot(true, 100, 1),   // named twice
        slot(true, 100, 7),   // indexed on the other side
        slot(false, 300, 8),  // indexed at another price
        slot(false, 100, 99), // unknown
    ];
    storage::algo_index_remove_many(&mut ctx, MARKET_ID, &gone).unwrap();
    assert_eq!(writes(&mut ctx) - w, 3, "the two up levels and the up price list");
    assert_eq!(level_blob(&mut ctx, true, 100), [id(2), id(4)].concat(), "the order is kept");
    assert!(level_blob(&mut ctx, true, 200).is_empty(), "the emptied level's key is deleted");
    assert_eq!(level_blob(&mut ctx, false, 100), [id(7), id(8)].concat());
    assert_eq!(storage::load_algo_up_prices(&mut ctx, MARKET_ID).unwrap(), vec![100]);
    assert_eq!(storage::load_algo_down_prices(&mut ctx, MARKET_ID).unwrap(), vec![100]);

    let w = writes(&mut ctx);
    storage::algo_index_remove_many(&mut ctx, MARKET_ID, &gone).unwrap();
    assert_eq!(writes(&mut ctx) - w, 0, "idempotent, without a write");
}

/// A corrupt level stops a grouped edit before that level is written.
#[test]
fn a_grouped_edit_refuses_a_misaligned_level() {
    let mut ctx = make_ctx();
    storage::store_blob(&mut ctx, level_key(false, 100), &[7; 33]).unwrap();
    let slots = [slot(false, 100, 1), slot(false, 100, 2)];
    for r in [
        storage::algo_index_insert_many(&mut ctx, MARKET_ID, &slots),
        storage::algo_index_remove_many(&mut ctx, MARKET_ID, &slots),
    ] {
        let e = format!("{:?}", r.unwrap_err());
        assert!(e.contains("corrupt order-id queue blob"), "{e}");
    }
    assert_eq!(level_blob(&mut ctx, false, 100), [7; 33]);
}

/// Over random sequences of groups — several orders at one price, both directions, ids named twice
/// or not indexed at all — a grouped edit leaves the index a model built one order at a time
/// predicts, and the block delta (keys and bytes) that one-by-one edits leave.
#[test]
fn grouped_edits_equal_one_by_one_edits() {
    /// splitmix64, as in the other seeded suites.
    struct Rng(u64);
    impl Rng {
        fn below(&mut self, n: u64) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            (z ^ (z >> 31)) % n
        }
    }
    const PRICES: u64 = 5;
    let (mut emptied, mut shared, mut idle) = (0u32, 0u32, 0u32);
    for seed in 0..150u64 {
        let mut rng = Rng(seed);
        let (mut grouped, mut single) = (make_ctx(), make_ctx());
        // Every live order, in the order it was inserted: the model of all the levels at once.
        let mut live: Vec<AlgoIndexSlot> = Vec::new();
        let mut next_id = 0u64;
        for _ in 0..16 {
            let n = rng.below(9) as usize;
            let what = format!("seed {seed}, {n} slots");
            if rng.below(2) == 0 {
                let slots: Vec<_> = (0..n)
                    .map(|_| {
                        next_id += 1;
                        // Ids that do not sort in insertion order.
                        AlgoIndexSlot {
                            trigger_up: rng.below(2) == 0,
                            trigger_price: 100 + rng.below(PRICES),
                            order_id: primitives::keccak256(next_id.to_be_bytes()).0,
                        }
                    })
                    .collect();
                storage::algo_index_insert_many(&mut grouped, MARKET_ID, &slots).unwrap();
                for s in &slots {
                    let (up, price) = (s.trigger_up, s.trigger_price);
                    storage::algo_index_insert(&mut single, MARKET_ID, up, price, s.order_id)
                        .unwrap();
                }
                live.extend(&slots);
            } else {
                let slots: Vec<_> = (0..n)
                    .map(|_| {
                        let mut s = match rng.below(live.len() as u64 + 1) as usize {
                            0 => slot(rng.below(2) == 0, 100 + rng.below(PRICES), 1),
                            i => live[i - 1],
                        };
                        if rng.below(10) == 0 {
                            s.trigger_price = 100 + rng.below(PRICES + 1);
                        }
                        s
                    })
                    .collect();
                let w = writes(&mut grouped);
                storage::algo_index_remove_many(&mut grouped, MARKET_ID, &slots).unwrap();
                idle += u32::from(n > 0 && writes(&mut grouped) == w);
                for s in &slots {
                    let (up, price) = (s.trigger_up, s.trigger_price);
                    storage::algo_index_remove(&mut single, MARKET_ID, up, price, &s.order_id)
                        .unwrap();
                }
                live.retain(|s| !slots.contains(s));
            }
            for trigger_up in [true, false] {
                let mut listed = Vec::new();
                for price in 100..=100 + PRICES {
                    let ids: Vec<_> = live
                        .iter()
                        .filter(|s| (s.trigger_up, s.trigger_price) == (trigger_up, price))
                        .map(|s| s.order_id)
                        .collect();
                    shared += u32::from(ids.len() > 1);
                    if !ids.is_empty() {
                        listed.push(price);
                    }
                    assert_eq!(level_blob(&mut grouped, trigger_up, price), ids.concat(), "{what}");
                }
                let prices = if trigger_up {
                    storage::load_algo_up_prices(&mut grouped, MARKET_ID).unwrap()
                } else {
                    listed.reverse();
                    storage::load_algo_down_prices(&mut grouped, MARKET_ID).unwrap()
                };
                assert_eq!(prices, listed, "{what}");
            }
        }
        let delta = |ctx: &mut TestCtx| -> std::collections::BTreeMap<primitives::B256, Vec<u8>> {
            let delta = JournalTr::take_perp_delta(ctx.journal_mut());
            delta.into_iter().map(|(k, e)| (k, e.bytes.to_vec())).collect()
        };
        let (grouped, single) = (delta(&mut grouped), delta(&mut single));
        emptied += grouped.values().filter(|v| v.is_empty()).count() as u32;
        assert_eq!(grouped, single, "seed {seed}: the block deltas");
    }
    // Not vacuous: levels were deleted, prices were shared, and some removals found nothing.
    assert!(emptied > 50 && shared > 1_000 && idle > 10, "{emptied} {shared} {idle}");
}
