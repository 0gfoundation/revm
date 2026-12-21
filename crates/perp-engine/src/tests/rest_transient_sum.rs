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
//! The QUANTITY vehicle (`bd 18`, `pd 0`, `maxQuantity 9.2e18`): ALICE is short `9e18` with a
//! reduce-only buy of `8e18` @ 50 and a normal buy of `9.2e18` @ 10 resting (`Σ buy qty =
//! 17.2e18`). MAKER rests a sell of `1e18` @ 55. ALICE's GTC buy of `3e18` @ 60 fills `1e18` and
//! would rest `2e18` ahead of the reduce-only order, which then no longer fits her short of `8e18`
//! and is evicted: the end state (`11.2e18`) fits, the transient `17.2e18 + 2e18` does not.
//!
//! The NOTIONAL vehicle is the same shape in quote units, with every quantity small (`bd 0`,
//! `pd 0`, so a value is `price · qty · 1e6`): short `9e5` @ 5e6, a reduce-only buy of `8e5` @ 5e6
//! (`4e18`) and a normal buy of `1.4e7` @ 1e6 (`1.4e19`) resting — `Σ buy notional = 1.8e19`, just
//! under `u64::MAX`. MAKER's ask of `1e5` @ 5.2e6; ALICE's GTC buy of `3e5` @ 6e6 fills `1e5` and
//! would rest `2e5` (`1.2e18`) ahead of the reduce-only buy, evicting it: the end state (`1.52e19`)
//! fits, the transient `1.8e19 + 1.2e18` does not — while every quantity sum is far inside `u64`.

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

/// One RS11 vehicle: the market's decimals and bounds, ALICE's short, her two resting buys and
/// MAKER's ask — everything up to ALICE's crossing order.
struct Vehicle {
    base_decimals: u32,
    max_quantity: u64,
    max_price: u64,
    mark: u64,
    wallet: i128,
    short: i64,
    short_vquote: i64,
    reduce_only_buy: (u64, u64),
    normal_buy: (u64, u64),
    maker_ask: (u64, u64),
}

/// The quantity vehicle (module docs).
const QTY_VEHICLE: Vehicle = Vehicle {
    base_decimals: 18,
    max_quantity: 9_200_000_000_000_000_000,
    max_price: 100,
    mark: MARK,
    wallet: 1_000_000_000_000,
    short: -9_000_000_000_000_000_000,
    short_vquote: 450_000_000,
    reduce_only_buy: (50, 8 * E18),
    normal_buy: (10, 9_200_000_000_000_000_000),
    maker_ask: (55, E18),
};

/// The notional vehicle (module docs).
const NOTIONAL_VEHICLE: Vehicle = Vehicle {
    base_decimals: 0,
    max_quantity: 20_000_000,
    max_price: 10_000_000,
    mark: 5_000_000,
    wallet: 100_000_000_000_000_000_000,
    short: -900_000,
    short_vquote: 4_500_000_000_000_000_000,
    reduce_only_buy: (5_000_000, 800_000),
    normal_buy: (1_000_000, 14_000_000),
    maker_ask: (5_200_000, 100_000),
};

/// The world up to ALICE's crossing order: her short, her two resting buys, MAKER's ask.
fn world() -> InMemoryHost {
    world_of(&QTY_VEHICLE)
}

fn world_of(v: &Vehicle) -> InMemoryHost {
    let mut h = InMemoryHost::new(1_700_000_000);
    storage::save_admin(&mut h, ADMIN).unwrap();
    crate::tests::save_live_market(
        &mut h,
        &Market {
            market_id: MARKET_ID,
            base_decimals: v.base_decimals,
            price_decimals: 0,
            tick_size: 1,
            step_size: 1,
            min_quantity: 1,
            max_quantity: v.max_quantity,
            max_price: v.max_price,
            price_update_interval: 15,
            status: 0,
            funding_interval: 0,
            interest_rate: 0,
            liquidation_fee_rate_bps: 0,
            price_band_bps: 9_000,
            mark_price: v.mark,
            tiers: MarginTiers::default(),
            basis_mode: 0,
            deferred_work: 0,
            cumulative_funding_index: 0,
            maker_fee_ppm: 0,
            taker_fee_ppm: 0,
            min_notional: 0,
            mark_ts: 0,
        },
    )
    .unwrap();
    storage::save_mark_price(&mut h, MARKET_ID, v.mark).unwrap();
    for user in [ALICE, MAKER] {
        storage::save_account(
            &mut h,
            user,
            UserAccount { perp_wallet_balance: v.wallet, ..UserAccount::default() },
            AccountUpdateReason::Adjustment,
        )
        .unwrap();
    }
    storage::save_position(
        &mut h,
        ALICE,
        MARKET_ID,
        &PerpPosition {
            amount: v.short,
            v_quote_balance: v.short_vquote,
            leverage: 1,
            ..crate::margin::margin_type::never_set_position()
        },
        AccountUpdateReason::Adjustment,
    )
    .unwrap();
    h.commit_tx();
    let ((ro_px, ro_qty), (nb_px, nb_qty), (ask_px, ask_qty)) =
        (v.reduce_only_buy, v.normal_buy, v.maker_ask);
    for (who, input) in [
        (ALICE, place(0, ro_px, ro_qty, ORDER_FLAG_REDUCE_ONLY)),
        (ALICE, place(0, nb_px, nb_qty, 0)),
        (MAKER, place(1, ask_px, ask_qty, 0)),
    ] {
        let (o, _) = tx(&mut h, who, &input);
        assert!(!o.reverted, "{}", reason(&o));
    }
    let p = storage::load_position(&mut h, ALICE, MARKET_ID).unwrap();
    assert_eq!(p.total_buy_qty, ro_qty + nb_qty);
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

/// **The NOTIONAL half of the hoist** (module docs, the notional vehicle): every quantity sum is
/// far inside `u64`, so only the transient pre-eviction NOTIONAL sum overflows — a clean revert
/// before the first write, with the notional's own text. The same order at a price behind the
/// reduce-only buy evicts nothing and rests.
#[test]
fn a_rest_whose_transient_notional_sum_overflows_is_refused_write_clean() {
    let mut h = world_of(&NOTIONAL_VEHICLE);
    let p = storage::load_position(&mut h, ALICE, MARKET_ID).unwrap();
    assert_eq!(p.total_buy_notional, 18_000_000_000_000_000_000, "fixture: just under u64::MAX");
    let before = print(&h);
    let (out, logs) = tx(&mut h, ALICE, &place(0, 6_000_000, 300_000, 0));
    assert!(out.reverted);
    assert_eq!(reason(&out), "arithmetic overflow (placeOrder: total buy notional)");
    assert!(logs.is_empty());
    assert_eq!(print(&h), before, "nothing of the match was flushed");

    // Behind the reduce-only buy, crossing nothing: no eviction, and `1.8e19 + 2.25e17` fits.
    let (out, _) = tx(&mut h, ALICE, &place(0, 4_500_000, 50_000, 0));
    assert!(!out.reverted, "{}", reason(&out));
}

/// …and as item 2 of a batch: a write-clean per-item `Rejected(ArithmeticGuard)`.
#[test]
fn the_notional_overflow_as_a_batch_item_is_a_per_item_reject() {
    let mut h = world_of(&NOTIONAL_VEHICLE);
    let input = batchPlaceOrdersCall {
        orders: vec![item(0, 1_000_000, 1, 0), item(0, 6_000_000, 300_000, 0)],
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
    let p = storage::load_position(&mut h, ALICE, MARKET_ID).unwrap();
    assert_eq!(p.amount, -900_000, "MAKER's ask unfilled");
    assert_eq!(p.total_buy_notional, 18_000_001_000_000_000_000, "item 1 rested, item 2 did not");
    assert_eq!(storage::book_order_count(&mut h, MAKER, MARKET_ID).unwrap(), 1);
}
