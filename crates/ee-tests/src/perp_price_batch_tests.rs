//! `updateIndexPrices` end to end: the batch price update as a transaction through the real revm
//! handler (`docs/perpdex-v47-batch-price-spec.md`) — its receipt, its state, a contract as the oracle,
//! and what a fault inside it leaves of the transaction.

use alloy_sol_types::{SolCall, SolEvent};
use perp_engine::{
    fault::{self, FaultKind},
    interface::IPerpDex::{
        addMarketCall, getMarkPriceCall, placeOrderCall, setLeverageCall, setOracleAddressCall,
        updateIndexPriceCall, updateIndexPricesCall, IndexPriceStepSkipped, Liquidation,
        MarkPriceUpdated, SweepItemSkipped,
    },
    PERP_DEX_ADDRESS,
};
use revm::{
    context::ContextTr,
    context_interface::result::{EVMError, ExecutionResult},
    primitives::{FixedBytes, U256},
    MainBuilder,
};

use crate::perp_undo_tests::{
    ok, print, revert_reason, send, via_vault, world, PerpEvm, PerpPrecompiles, ADMIN, ALICE, BOB,
    MARKET_ID, NOW, PRICE, VAULT,
};

const M2: u64 = MARKET_ID + 1;
/// The round's window.
const ROUND: u64 = NOW + 10;
/// $200, from $500.
const CRASH: u64 = 20_000;

fn order(market: u64, side: u8, qty: u64, tif: u8) -> Vec<u8> {
    placeOrderCall {
        marketId: market,
        side,
        price: PRICE,
        quantity: qty,
        orderType: 0,
        tif,
        clientOrderId: FixedBytes::default(),
        flags: 0,
    }
    .abi_encode()
}

/// [`world`] with a second market, and a full hedge of ALICE's against BOB: 100 steps ($5,000) long
/// in the first market and short in the second, CROSSED at 3x on $4,000. The block is one price
/// interval later.
fn hedged() -> PerpEvm {
    let mut evm = world();
    let add = addMarketCall {
        marketId: M2,
        baseDecimals: 1,
        priceDecimals: 2,
        tickSize: 10,
        stepSize: 1,
        minQuantity: 1,
        maxQuantity: 1_000_000,
        maxPrice: 1_000_000_000,
        priceUpdateInterval: 15,
        fundingInterval: 3_600,
        interestRate: 0,
        liquidationFeeRateBps: 0,
        initialMarkPrice: PRICE,
        priceBandBps: 5_000,
    };
    ok(&mut evm, ADMIN, &add.abi_encode());
    let first = updateIndexPriceCall { marketId: M2, indexPrice: PRICE, timestamp: NOW };
    ok(&mut evm, ADMIN, &first.abi_encode());
    for user in [ALICE, BOB] {
        for m in [MARKET_ID, M2] {
            ok(&mut evm, user, &setLeverageCall { marketId: m, leverage: 3 }.abi_encode());
        }
    }
    // BOB already rests an ask of 3 in the first market.
    ok(&mut evm, BOB, &order(MARKET_ID, 1, 97, 0));
    ok(&mut evm, ALICE, &order(MARKET_ID, 0, 100, 1));
    ok(&mut evm, BOB, &order(M2, 0, 100, 0));
    ok(&mut evm, ALICE, &order(M2, 1, 100, 1));
    evm.ctx.modify_block(|b| b.timestamp = U256::from(ROUND + 5));
    evm
}

fn round(ids: &[u64], prices: &[u64]) -> Vec<u8> {
    updateIndexPricesCall {
        marketIds: ids.to_vec(),
        indexPrices: prices.to_vec(),
        timestamp: ROUND,
    }
    .abi_encode()
}

/// Every `E` in the receipt.
fn rows<E: SolEvent>(r: &ExecutionResult) -> Vec<E> {
    r.logs()
        .iter()
        .filter(|l| l.address == PERP_DEX_ADDRESS)
        .filter_map(|l| E::decode_log_data(&l.data).ok())
        .collect()
}

fn mark(evm: &mut PerpEvm, m: u64) -> u64 {
    let r = ok(evm, ADMIN, &getMarkPriceCall { marketId: m }.abi_encode());
    getMarkPriceCall::abi_decode_returns(r.output().expect("return data")).unwrap()
}

/// The round as one transaction leaves the hedge alone; as two transactions it liquidates it.
#[test]
fn perp_price_batch_one_transaction_prices_the_whole_round() {
    let mut single = hedged();
    let push = updateIndexPriceCall { marketId: MARKET_ID, indexPrice: CRASH, timestamp: ROUND };
    let r = ok(&mut single, ADMIN, &push.abi_encode());
    assert!(rows::<Liquidation>(&r).iter().any(|l| l.user == ALICE), "{r:?}");

    let mut evm = hedged();
    let r = ok(&mut evm, ADMIN, &round(&[MARKET_ID, M2, 9], &[CRASH, CRASH, CRASH]));
    let marks: Vec<u64> = rows::<MarkPriceUpdated>(&r).iter().map(|e| e.marketId).collect();
    assert_eq!(marks, [MARKET_ID, M2]);
    assert!(rows::<Liquidation>(&r).is_empty());
    let skipped: Vec<_> =
        rows::<IndexPriceStepSkipped>(&r).into_iter().map(|e| (e.marketId, e.stage, e.reason)).collect();
    assert_eq!(skipped, [(9, 0, "updateIndexPrice: unknown market".to_string())]);
    assert_eq!(r.logs().len(), 3, "no funding epoch ended and no sweep had work: {r:?}");
    let got = (mark(&mut evm, MARKET_ID), mark(&mut evm, M2));
    assert!(got.0 < 21_000 && got.1 < 21_000, "both marks followed: {got:?}");

    // The same round again is accepted and does nothing.
    let before = print(&evm);
    assert!(ok(&mut evm, ADMIN, &round(&[MARKET_ID, M2], &[CRASH, CRASH])).logs().is_empty());
    assert_eq!(print(&evm), before);
}

/// The oracle may be a contract: its CALL is admitted, and the EOA that was the oracle is refused.
#[test]
fn perp_price_batch_may_be_sent_by_a_contract() {
    let mut evm = hedged();
    ok(&mut evm, ADMIN, &setOracleAddressCall { oracle: VAULT }.abi_encode());
    let input = round(&[MARKET_ID, M2], &[CRASH, CRASH]);
    let before = print(&evm);
    let r = send(&mut evm, ADMIN, &input).unwrap();
    assert_eq!(revert_reason(&r), "not authorised: caller is not oracle");
    assert_eq!(print(&evm), before);
    let r = via_vault(&mut evm, ALICE, &input);
    assert!(rows::<MarkPriceUpdated>(&r).iter().all(|e| e.updater == VAULT));
    assert_eq!(rows::<MarkPriceUpdated>(&r).len(), 2);
}

/// A fault after every write of the transaction in turn. A reject costs one step or one item and
/// the receipt succeeds, naming it once; a fatal error discards the transaction. The writes of this
/// scene are those of the two price steps and of ALICE's liquidation, an item; the engine's own
/// suite has faults in the stops and liquidations steps too.
#[test]
fn perp_price_batch_a_fault_after_any_write_costs_one_step_or_the_transaction() {
    // Only the first market falls: ALICE is liquidated, so the last stage writes too.
    let input = round(&[MARKET_ID, M2], &[CRASH, PRICE]);
    let base = hedged();
    let pre = print(&base);
    let mut by_stage = [0u32; 3];
    let mut items = 0;
    for kind in [FaultKind::Reject, FaultKind::Fatal] {
        for k in 1u64.. {
            assert!(k < 10_000, "runaway sweep");
            let mut evm =
                base.ctx.clone().build_mainnet().with_precompiles(PerpPrecompiles::default());
            let (r, tripped) = {
                let _armed = fault::arm(k, kind);
                (send(&mut evm, ADMIN, &input), fault::take_tripped())
            };
            assert_eq!(evm.ctx.journal_ref().depth, 0, "{kind:?} at write {k}");
            if !tripped {
                let r = r.expect("the un-faulted transaction");
                assert!(rows::<Liquidation>(&r).iter().any(|l| l.user == ALICE));
                assert!(rows::<IndexPriceStepSkipped>(&r).is_empty());
                break;
            }
            match (kind, r) {
                (FaultKind::Reject, Ok(r)) => {
                    assert!(r.is_success(), "Reject at write {k}: {r:?}");
                    let steps = rows::<IndexPriceStepSkipped>(&r);
                    let skips = rows::<SweepItemSkipped>(&r);
                    assert_eq!(steps.len() + skips.len(), 1, "Reject at write {k}: {r:?}");
                    if let Some(s) = steps.first() {
                        assert_eq!(s.reason, fault::FAULT_REASON);
                        by_stage[s.stage as usize] += 1;
                    } else {
                        items += 1;
                    }
                    assert_ne!(print(&evm), pre, "the other market's price stands");
                }
                (FaultKind::Fatal, Err(EVMError::Custom(e))) => {
                    assert!(e.contains(fault::FAULT_REASON), "Fatal at write {k}: {e}");
                    assert_eq!(print(&evm), pre, "Fatal at write {k}: a trace");
                    assert!(evm.ctx.journal_ref().logs.is_empty());
                }
                (kind, other) => panic!("{kind:?} at write {k}: unexpected {other:?}"),
            }
        }
    }
    assert!(by_stage[0] > 0 && by_stage[1..] == [0, 0] && items > 0, "{by_stage:?}, items {items}");
}
