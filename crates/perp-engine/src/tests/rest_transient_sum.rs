//! T2, RS11: a resting order's PHASE 2 aggregate add is decided in PHASE 1.
//!
//! PHASE 2 of `trading::resting::rest_in_book` adds the new order's quantity and notional onto the
//! STORED per-side aggregates — `pos_basis`'s, which still hold the reduce-only orders the overtake
//! pass evicts only afterwards. PHASE 1 used to check only the post-eviction sum it measures the
//! gate on, so a rest that overtakes reduce-only orders worth nearly `u64::MAX` reached PHASE 2's
//! `add_decided_aggregate` behind the write barrier: an `[INVARIANT]` after the match's flush (on
//! the standalone host the strict cfg(test) backstop panics on it). PHASE 1 now checks the
//! transient pre-eviction sum too, so the order is refused before its first write.
//!
//! The vehicle (`bd 18`, `pd 0`, `maxQuantity 9.2e18`): ALICE is short `9e18` with a reduce-only buy
//! of `8e18` @ 50 and a normal buy of `9.2e18` @ 10 resting (`Σ buy qty = 17.2e18`). MAKER rests a
//! sell of `1e18` @ 55. ALICE's GTC buy of `3e18` @ 60 fills `1e18` and would rest `2e18` ahead of the
//! reduce-only order, which then no longer fits her short of `8e18` and is evicted: the end state
//! (`11.2e18`) fits, the transient `17.2e18 + 2e18` does not.

use alloy_sol_types::SolCall;
use primitives::{address, Address, FixedBytes};

use super::tx_frame::reason;
use super::undo_backstop::{batch_statuses, print, tx, ADMIN, ALICE, MARKET_ID};
use crate::{
    batch::{PerpBatchReason, PerpBatchTag},
    host::InMemoryHost,
    interface::IPerpDex::{batchPlaceOrdersCall, placeOrderCall, PlaceItem},
    storage,
    trading::ORDER_FLAG_REDUCE_ONLY,
    types::{AccountUpdateReason, MarginTiers, Market, PerpPosition, UserAccount},
};

const MAKER: Address = address!("2000000000000000000000000000000000000003");
const E18: u64 = 1_000_000_000_000_000_000;
const MARK: u64 = 50;

fn item(side: u8, price: u64, qty: u64, flags: u8) -> PlaceItem {
    PlaceItem {
        marketId: MARKET_ID,
        side,
        price,
        quantity: qty,
        orderType: 0,
        tif: 0,
        clientOrderId: FixedBytes::default(),
        flags,
    }
}

fn place(side: u8, price: u64, qty: u64, flags: u8) -> Vec<u8> {
    let i = item(side, price, qty, flags);
    placeOrderCall {
        marketId: i.marketId,
        side: i.side,
        price: i.price,
        quantity: i.quantity,
        orderType: i.orderType,
        tif: i.tif,
        clientOrderId: i.clientOrderId,
        flags: i.flags,
    }
    .abi_encode()
}

/// The world up to ALICE's crossing order: her short, her two resting buys, MAKER's ask.
fn world() -> InMemoryHost {
    let mut h = InMemoryHost::new(1_700_000_000);
    storage::save_admin(&mut h, ADMIN).unwrap();
    storage::save_market(
        &mut h,
        &Market {
            market_id: MARKET_ID,
            base_decimals: 18,
            price_decimals: 0,
            tick_size: 1,
            step_size: 1,
            min_quantity: 1,
            max_quantity: 9_200_000_000_000_000_000,
            max_price: 100,
            price_update_interval: 15,
            active: true,
            funding_interval: 0,
            interest_rate: 0,
            liquidation_fee_rate_bps: 0,
            price_band_bps: 9_000,
            mark_price: MARK,
            tiers: MarginTiers::default(),
            basis_mode: 0,
            deferred_work: 0,
            cumulative_funding_index: 0,
        },
    )
    .unwrap();
    storage::save_mark_price(&mut h, MARKET_ID, MARK).unwrap();
    for user in [ALICE, MAKER] {
        storage::save_account(
            &mut h,
            user,
            UserAccount { perp_wallet_balance: 1_000_000_000_000, ..UserAccount::default() },
            AccountUpdateReason::Adjustment,
        )
        .unwrap();
    }
    // ALICE short 9e18 @ 50 (`vQuote` = 4.5e8).
    storage::save_position(
        &mut h,
        ALICE,
        MARKET_ID,
        &PerpPosition {
            amount: -9_000_000_000_000_000_000,
            v_quote_balance: 450_000_000,
            leverage: 1,
            ..crate::margin::margin_type::never_set_position()
        },
        AccountUpdateReason::Adjustment,
    )
    .unwrap();
    h.commit_tx();
    for (who, input) in [
        (ALICE, place(0, 50, 8 * E18, ORDER_FLAG_REDUCE_ONLY)),
        (ALICE, place(0, 10, 9_200_000_000_000_000_000, 0)),
        (MAKER, place(1, 55, E18, 0)),
    ] {
        let (o, _) = tx(&mut h, who, &input);
        assert!(!o.reverted, "{}", reason(&o));
    }
    let p = storage::load_position(&mut h, ALICE, MARKET_ID).unwrap();
    assert_eq!(p.total_buy_qty, 17_200_000_000_000_000_000);
    h.end_block();
    h
}

/// The user order: a clean revert before its first write. Before T2 it was
/// "[INVARIANT] rest apply: total buy qty overflowed a sum the decision phase had already
/// checked", after the match's flush (on this host, the strict backstop's panic).
#[test]
fn a_rest_whose_transient_pre_eviction_sum_overflows_is_refused_write_clean() {
    let mut h = world();
    let before = print(&h);
    let (out, logs) = tx(&mut h, ALICE, &place(0, 60, 3 * E18, 0));
    assert!(out.reverted);
    assert_eq!(reason(&out), "arithmetic overflow (placeOrder: total buy qty)");
    assert!(logs.is_empty());
    assert_eq!(print(&h), before, "nothing of the match was flushed");

    // Without the overtake (the same order at 45, behind the reduce-only buy, crossing nothing)
    // the stored sum is the decided one, and it fits: the order rests.
    let (out, _) = tx(&mut h, ALICE, &place(0, 45, E18, 0));
    assert!(!out.reverted, "{}", reason(&out));
}

/// The same order as item 2 of a batch, after a benign item 1: a write-clean per-item
/// `Rejected(ArithmeticGuard)`, and the batch goes on (before T2, a whole-tx revert after the
/// item's flush).
#[test]
fn as_a_batch_item_it_is_a_per_item_reject() {
    let mut h = world();
    let input = batchPlaceOrdersCall {
        orders: vec![item(0, 9, 1, 0), item(0, 60, 3 * E18, 0)],
    }
    .abi_encode();
    let (out, _) = tx(&mut h, ALICE, &input);
    assert!(!out.reverted, "{}", reason(&out));
    let tags: Vec<(u8, u8)> = batch_statuses(&out).iter().map(|s| (s.0, s.2)).collect();
    assert_eq!(
        tags,
        [
            (PerpBatchTag::Accepted as u8, 0),
            (PerpBatchTag::Rejected as u8, PerpBatchReason::ArithmeticGuard as u8)
        ]
    );
    // The reduce-only buy is still there, MAKER's ask unfilled, ALICE still short 9e18.
    let p = storage::load_position(&mut h, ALICE, MARKET_ID).unwrap();
    assert_eq!(p.amount, -9_000_000_000_000_000_000);
    assert_eq!(p.total_buy_qty, 17_200_000_000_000_000_001);
    assert_eq!(storage::book_order_count(&mut h, MAKER, MARKET_ID).unwrap(), 1);
}
