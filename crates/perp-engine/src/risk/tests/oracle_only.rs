//! v44 V2b (`docs/perpdex-v44-spec.md` Q10-Q12, §5.3, §6.3, §7.2 V2b item 1): `updateIndexPrice`,
//! `updateIndexPriceFromBook` and v47's `updateIndexPrices` are ORACLE-ONLY — the admin is refused
//! like anyone else, on a HALTED market too. The role is checked before the market is read: `not
//! authorised: oracle not set` while no oracle is set (whoever calls, the zero address and the
//! admin included), then `not authorised: caller is not oracle`. The admin may make itself the
//! oracle (Q12).

use super::*;
use alloy_sol_types::SolError;
use crate::interface::IPerpDex::{
    setMarketStatusCall, setOracleAddressCall, updateIndexPriceFromBookCall, updateIndexPricesCall,
};
use crate::types::{TRADING_STATUS_HALTED, TRADING_STATUS_NORMAL};

const NOT_SET: &str = "not authorised: oracle not set";
const NOT_ORACLE: &str = "not authorised: caller is not oracle";

fn from_book_input(m: u64) -> Vec<u8> {
    updateIndexPriceFromBookCall { marketId: m }.abi_encode()
}

fn push_input(m: u64, index: u64, ts: u64) -> Vec<u8> {
    updateIndexPriceCall { marketId: m, indexPrice: index, timestamp: ts }.abi_encode()
}

fn batch_input(m: u64, index: u64, ts: u64) -> Vec<u8> {
    updateIndexPricesCall { marketIds: vec![m], indexPrices: vec![index], timestamp: ts }.abi_encode()
}

/// `input` from `caller` must be refused with exactly `reason`, writing and logging nothing.
#[track_caller]
fn refused(ctx: &mut TestCtx, caller: Address, input: &[u8], reason: &str) {
    let _ = JournalTr::take_logs(ctx.journal_mut());
    let writes = JournalTr::perp_write_count(ctx.journal_mut());
    let index = storage::load_index_price_state(ctx, MARKET_ID).unwrap();
    let index = (index.index_price, index.timestamp);
    let out = run_perp_dex_call(input, ROLE_GAS, caller, U256::ZERO, false, ctx).unwrap();
    assert!(out.reverted, "{caller}: accepted, want {reason:?}");
    assert_eq!(
        alloy_sol_types::Revert::abi_decode(&out.bytes).map(|r| r.reason).unwrap(),
        reason,
        "{caller}"
    );
    let wrote = JournalTr::perp_write_count(ctx.journal_mut()) != writes;
    assert!(!wrote, "{caller}: a refusal wrote");
    assert!(JournalTr::take_logs(ctx.journal_mut()).is_empty(), "{caller}: a refusal logged");
    let after = storage::load_index_price_state(ctx, MARKET_ID).unwrap();
    assert_eq!((after.index_price, after.timestamp), index, "{caller}");
}

/// `input` from `caller` must succeed; returns its logs.
#[track_caller]
fn accepted(ctx: &mut TestCtx, caller: Address, input: &[u8]) -> Vec<primitives::Log> {
    let _ = JournalTr::take_logs(ctx.journal_mut());
    let (reverted, reason) = role_call(ctx, caller, input);
    assert!(!reverted, "{caller}: {reason}");
    JournalTr::take_logs(ctx.journal_mut())
}

/// `setup_market` with the oracle REVOKED (`setOracleAddress(0)` by the admin): the state of a
/// fresh chain before provisioning grants the role.
fn no_oracle() -> TestCtx {
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    for a in [ORACLE, MANAGER] {
        JournalTr::load_account(ctx.journal_mut(), a).unwrap();
    }
    accepted(&mut ctx, ADMIN, &setOracleAddressCall { oracle: Address::ZERO }.abi_encode());
    assert_eq!(storage::load_oracle(&mut ctx).unwrap(), Address::ZERO);
    ctx
}

/// No oracle: every push selector refuses EVERY caller — the admin, a stranger, the zero address —
/// with `oracle not set`, before the market is read (an unknown market gets the same answer).
/// Granting the role through `setOracleAddress` takes effect at once (§5.3).
#[test]
fn with_no_oracle_set_every_push_is_refused_first_with_oracle_not_set() {
    let mut ctx = no_oracle();
    for caller in [ADMIN, ALICE, MANAGER, Address::ZERO] {
        for m in [MARKET_ID, MARKET_ID + 7] {
            refused(&mut ctx, caller, &push_input(m, ENTRY_PRICE, 30), NOT_SET);
            refused(&mut ctx, caller, &from_book_input(m), NOT_SET);
            refused(&mut ctx, caller, &batch_input(m, ENTRY_PRICE, 30), NOT_SET);
        }
    }
    accepted(&mut ctx, ADMIN, &setOracleAddressCall { oracle: ORACLE }.abi_encode());
    accepted(&mut ctx, ORACLE, &push_input(MARKET_ID, ENTRY_PRICE, 30));
    let state = storage::load_index_price_state(&mut ctx, MARKET_ID).unwrap();
    assert_eq!(state.index_price, ENTRY_PRICE);
}

/// An oracle set: the admin is refused like any other non-oracle caller (`caller is not oracle`),
/// the zero address too; the oracle passes. The role comes before the market: a non-oracle caller
/// naming an unknown market is told it is not the oracle, the oracle that the market is unknown.
#[test]
fn the_admin_is_refused_and_the_oracle_passes_on_both_selectors() {
    let mut ctx = roles_fixture();
    for caller in [ADMIN, ALICE, MANAGER, Address::ZERO] {
        refused(&mut ctx, caller, &push_input(MARKET_ID, ENTRY_PRICE, 30), NOT_ORACLE);
        refused(&mut ctx, caller, &from_book_input(MARKET_ID), NOT_ORACLE);
        refused(&mut ctx, caller, &push_input(MARKET_ID + 7, ENTRY_PRICE, 30), NOT_ORACLE);
        refused(&mut ctx, caller, &from_book_input(MARKET_ID + 7), NOT_ORACLE);
        refused(&mut ctx, caller, &batch_input(MARKET_ID, ENTRY_PRICE, 30), NOT_ORACLE);
        refused(&mut ctx, caller, &batch_input(MARKET_ID + 7, ENTRY_PRICE, 30), NOT_ORACLE);
    }
    refused(
        &mut ctx,
        ORACLE,
        &push_input(MARKET_ID + 7, ENTRY_PRICE, 30),
        "updateIndexPrice: unknown market",
    );
    refused(
        &mut ctx,
        ORACLE,
        &from_book_input(MARKET_ID + 7),
        "updateIndexPriceFromBook: unknown market",
    );

    let logs = accepted(&mut ctx, ORACLE, &push_input(MARKET_ID, ENTRY_PRICE, 30));
    let ev = mark_price_events(&logs);
    assert_eq!((ev.len(), ev[0].updater), (1, ORACLE), "the oracle is the updater");
    advance_block_to(&mut ctx, 45);
    let logs = accepted(&mut ctx, ORACLE, &from_book_input(MARKET_ID));
    assert_eq!(mark_price_events(&logs)[0].updater, ORACLE);
    assert_eq!(storage::load_index_price_state(&mut ctx, MARKET_ID).unwrap().timestamp, 45);
    advance_block_to(&mut ctx, 60);
    let logs = accepted(&mut ctx, ORACLE, &batch_input(MARKET_ID, ENTRY_PRICE, 60));
    assert_eq!(mark_price_events(&logs)[0].updater, ORACLE);
}

/// Q11: the rule covers the HALTED paths too — both selectors check the role before reading the
/// market, so the admin cannot push the index of a halted market either, and the oracle can.
#[test]
fn a_halted_market_is_oracle_only_too() {
    let mut ctx = roles_fixture();
    accepted(&mut ctx, ORACLE, &push_input(MARKET_ID, ENTRY_PRICE, 30));
    let halt = setMarketStatusCall { marketId: MARKET_ID, status: TRADING_STATUS_HALTED };
    accepted(&mut ctx, ADMIN, &halt.abi_encode());
    advance_block_to(&mut ctx, 60);
    for caller in [ADMIN, ALICE, Address::ZERO] {
        refused(&mut ctx, caller, &push_input(MARKET_ID, ENTRY_PRICE + 50, 60), NOT_ORACLE);
        refused(&mut ctx, caller, &from_book_input(MARKET_ID), NOT_ORACLE);
        refused(&mut ctx, caller, &batch_input(MARKET_ID, ENTRY_PRICE + 50, 60), NOT_ORACLE);
    }
    // The oracle's halted push records the index only (the mark stays frozen).
    let mark = storage::load_mark_price(&mut ctx, MARKET_ID).unwrap();
    accepted(&mut ctx, ORACLE, &push_input(MARKET_ID, ENTRY_PRICE + 50, 60));
    let state = storage::load_index_price_state(&mut ctx, MARKET_ID).unwrap();
    assert_eq!((state.index_price, state.timestamp), (ENTRY_PRICE + 50, 60));
    assert_eq!(storage::load_mark_price(&mut ctx, MARKET_ID).unwrap(), mark, "frozen");
    // Its book-derived twin re-records the stored index at the next window.
    advance_block_to(&mut ctx, 75);
    accepted(&mut ctx, ORACLE, &from_book_input(MARKET_ID));
    let state = storage::load_index_price_state(&mut ctx, MARKET_ID).unwrap();
    assert_eq!((state.index_price, state.timestamp), (ENTRY_PRICE + 50, 75));

    // Revoked while halted: `oracle not set` for everyone, the halted path included.
    accepted(&mut ctx, ADMIN, &setOracleAddressCall { oracle: Address::ZERO }.abi_encode());
    advance_block_to(&mut ctx, 90);
    for caller in [ADMIN, ORACLE] {
        refused(&mut ctx, caller, &push_input(MARKET_ID, ENTRY_PRICE, 90), NOT_SET);
        refused(&mut ctx, caller, &from_book_input(MARKET_ID), NOT_SET);
        refused(&mut ctx, caller, &batch_input(MARKET_ID, ENTRY_PRICE, 90), NOT_SET);
    }
    let resume = setMarketStatusCall { marketId: MARKET_ID, status: TRADING_STATUS_NORMAL };
    accepted(&mut ctx, ADMIN, &resume.abi_encode());
}

/// Q12: `setOracleAddress` accepts the admin's own address — separation of duties, not admin
/// containment; the switch is one visible `OracleAddressUpdated` — and the admin then pushes AS the
/// oracle. Rotating the role away takes the admin's pushes with it at once.
#[test]
fn the_admin_may_make_itself_the_oracle_and_loses_it_on_rotation() {
    let mut ctx = roles_fixture();
    refused(&mut ctx, ADMIN, &push_input(MARKET_ID, ENTRY_PRICE, 30), NOT_ORACLE);
    accepted(&mut ctx, ADMIN, &setOracleAddressCall { oracle: ADMIN }.abi_encode());
    refused(&mut ctx, ORACLE, &push_input(MARKET_ID, ENTRY_PRICE, 30), NOT_ORACLE);
    let logs = accepted(&mut ctx, ADMIN, &push_input(MARKET_ID, ENTRY_PRICE, 30));
    assert_eq!(mark_price_events(&logs)[0].updater, ADMIN);
    accepted(&mut ctx, ADMIN, &setOracleAddressCall { oracle: ORACLE }.abi_encode());
    advance_block_to(&mut ctx, 45);
    refused(&mut ctx, ADMIN, &push_input(MARKET_ID, ENTRY_PRICE, 45), NOT_ORACLE);
    accepted(&mut ctx, ORACLE, &push_input(MARKET_ID, ENTRY_PRICE, 45));
}
