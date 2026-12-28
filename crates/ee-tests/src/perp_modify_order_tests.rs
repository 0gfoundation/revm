//! `modifyOrder` end to end: transactions through the real revm handler
//! (`docs/perpdex-v47-modify-order-spec.md`) — one that moves an order, one that is refused, and a
//! contract that modifies its order several times in one transaction.

use alloy_sol_types::{SolCall, SolEventInterface};
use perp_engine::{
    interface::IPerpDex::{
        getBookLevelCall, getOrderCall, getOrderReturn, modifyOrderCall, placeOrderWithTpslCall,
        IPerpDexEvents,
    },
    PERP_DEX_ADDRESS,
};
use revm::{
    context_interface::result::ExecutionResult,
    primitives::{address, keccak256, Address, FixedBytes},
};

use crate::{
    perp_contract_caller_tests::{deploy, forwarder, poke, poke_ok, OnFail, Op, Then},
    perp_undo_tests::{
        ok, place, print, revert_reason, send, world, PerpEvm, ALICE, BOB, MARKET_ID, PRICE, USD,
    },
};

const C1: Address = address!("c000000000000000000000000000000000000001");
const C2: Address = address!("c000000000000000000000000000000000000002");

fn modify(id: FixedBytes<32>, price: u64, total: u64) -> Vec<u8> {
    modifyOrderCall {
        orderId: id,
        price,
        totalQuantity: total,
        tpslMode: 0,
        tpTriggerPrice: 0,
        slTriggerPrice: 0,
    }
    .abi_encode()
}

fn order(evm: &mut PerpEvm, id: FixedBytes<32>) -> getOrderReturn {
    let r = ok(evm, BOB, &getOrderCall { orderId: id, marketId: MARKET_ID }.abi_encode());
    getOrderCall::abi_decode_returns(r.output().expect("return data")).unwrap()
}

/// The ids at a bid level.
fn bids_at(evm: &mut PerpEvm, price: u64) -> Vec<FixedBytes<32>> {
    let call = getBookLevelCall { marketId: MARKET_ID, side: 0, price };
    let r = ok(evm, BOB, &call.abi_encode());
    getBookLevelCall::abi_decode_returns(r.output().expect("return data")).unwrap()
}

/// The order events of a receipt, in order.
fn story(r: &ExecutionResult) -> Vec<String> {
    use IPerpDexEvents as E;
    r.logs()
        .iter()
        .filter(|l| l.address == PERP_DEX_ADDRESS)
        .filter_map(|l| {
            Some(match IPerpDexEvents::decode_raw_log(l.data.topics(), &l.data.data).unwrap() {
                E::OrderModified(e) => {
                    format!("modified {}/{} @ {}", e.filledQuantity, e.quantity, e.price)
                }
                E::Trade(e) => format!("trade {}", e.quantity),
                E::OrderPlaced(e) => format!("placed {}", e.quantity),
                E::OrderRested(e) => format!("rested {}", e.quantity),
                E::OrderCancelled(e) => format!("cancelled ({})", e.reason),
                E::OrderTpslResolved(e) => format!("resolved {} ({})", e.quantity, e.outcome),
                E::AlgoOrderPlaced(e) => format!("leg {}", e.quantity),
                _ => return None,
            })
        })
        .collect()
}

/// A refused modify is a reverted transaction that leaves the block's state, and the order's place
/// in the queue, as they were; an accepted one moves the order, which fills as the taker and ends
/// with the legs for everything it opened.
#[test]
fn perp_modify_order_as_a_transaction() {
    let mut evm = world();
    // Behind BOB's bid.
    let at = PRICE - 100;
    ok(&mut evm, BOB, &place(0, at, 2, 0));
    let entry = placeOrderWithTpslCall {
        marketId: MARKET_ID,
        side: 0,
        price: at,
        quantity: 6,
        orderType: 0,
        tif: 0,
        clientOrderId: FixedBytes::default(),
        flags: 0,
        tpTriggerPrice: PRICE + 5_000,
        slTriggerPrice: PRICE - 5_000,
    };
    let r = ok(&mut evm, ALICE, &entry.abi_encode());
    let id = placeOrderWithTpslCall::abi_decode_returns(r.output().unwrap()).unwrap();
    let queue = bids_at(&mut evm, at);
    assert_eq!((queue.len(), queue[1]), (2, id));

    let before = print(&evm);
    for (from, input, why) in [
        (ALICE, modify(id, 0, 6), "placeOrder: limit order price must be > 0"),
        (
            ALICE,
            modify(id, PRICE + 5_000, 6),
            "placeOrderWithTpsl: take-profit trigger must be above the order price",
        ),
        (ALICE, modify(id, at, 6), "modifyOrder: nothing to change"),
        (BOB, modify(id, at, 5), "modifyOrder: not owner"),
    ] {
        let r = send(&mut evm, from, &input).unwrap();
        assert_eq!(revert_reason(&r), why);
        assert!(r.logs().is_empty());
        assert_eq!(print(&evm), before, "{why}: a trace");
    }
    assert_eq!(bids_at(&mut evm, at), queue);

    // Into BOB's ask of 3, and four rest.
    let r = ok(&mut evm, ALICE, &modify(id, PRICE, 7));
    assert_eq!(story(&r), ["modified 0/7 @ 50000", "trade 3", "rested 4"]);
    assert_eq!(bids_at(&mut evm, at), queue[..1]);
    assert_eq!(bids_at(&mut evm, PRICE), [id]);
    let o = order(&mut evm, id);
    assert_eq!((o.price, o.quantity, o.filled, o.status), (PRICE, 7, 3, 1));
    // A total that has filled ends it.
    let r = ok(&mut evm, ALICE, &modify(id, PRICE, 3));
    assert_eq!(story(&r), ["cancelled (0)", "resolved 3 (0)", "leg 3", "leg 3"]);
    assert!(bids_at(&mut evm, PRICE).is_empty());
}

/// A contract modifies its own order twice in one transaction, and catches a refusal in between:
/// that call alone is undone. A frame above that reverts afterwards undoes all of them.
#[test]
fn perp_modify_order_twice_from_a_contract() {
    use perp_engine::interface::IPerpDex::{internalTransferCall, transferToPerpCall};

    let calls = |who: Address| {
        // Its first order: `keccak256(account || nonce)`.
        let id = keccak256([who.as_slice(), &0u64.to_be_bytes()].concat());
        let calls = vec![
            transferToPerpCall { amount: 400 * USD }.abi_encode(),
            place(0, PRICE - 200, 2, 0),
            modify(id, PRICE - 300, 3),
            // Refused with the order taken out.
            modify(id, 0, 3),
            modify(id, PRICE - 400, 1),
        ];
        (id, calls)
    };
    let mut evm = world();
    for c in [C1, C2] {
        let gift = internalTransferCall { to: c, fromWallet: 0, toWallet: 0, amount: 500 * USD };
        ok(&mut evm, ALICE, &gift.abi_encode());
    }
    let (id, payloads) = calls(C1);
    deploy(&mut evm, C1, forwarder(Op::Call, &payloads, OnFail::Ignore, Then::Stop));
    let r = poke_ok(&mut evm, ALICE, C1);
    let want =
        ["placed 2", "rested 2", "modified 0/3 @ 49700", "rested 3", "modified 0/1 @ 49600", "rested 1"];
    assert_eq!(story(&r), want);
    let o = order(&mut evm, id);
    assert_eq!((o.owner, o.price, o.quantity, o.filled), (C1, PRICE - 400, 1, 0));
    assert_eq!(bids_at(&mut evm, PRICE - 400), [id]);
    for price in [PRICE - 200, PRICE - 300] {
        assert!(bids_at(&mut evm, price).is_empty());
    }

    let (_, payloads) = calls(C2);
    deploy(&mut evm, C2, forwarder(Op::Call, &payloads, OnFail::Ignore, Then::Revert));
    let before = print(&evm);
    assert!(!poke(&mut evm, ALICE, C2).unwrap().is_success());
    assert_eq!(print(&evm), before, "the reverted modifies left a trace");
}
