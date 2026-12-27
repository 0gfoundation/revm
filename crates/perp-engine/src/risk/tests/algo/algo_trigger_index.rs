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

/// Every removal that takes a level's last id deletes the key (an empty value) and drops the price,
/// by one id or from the front: a market walks through many trigger prices, and each would leave a
/// row behind for ever otherwise.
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
