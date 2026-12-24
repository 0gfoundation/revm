//! Crossing a fork (hardfork spec §8.3–8.6), on the test-only [`PerpFork::TestNext`].
//!
//! The baseline scenario is a chain in the middle of everything at every block: resting and
//! conditional orders, open positions of both margin types, deferred sweeps, spent signatures,
//! pending timelocks. Activating a fork at many different blocks of it crosses the switch with each
//! of those in flight.

use alloy_sol_types::SolCall;
use primitives::{address, Address, U256};

use super::fork_baseline::{run_on, Decoded};
use crate::{
    fork::{
        test_rules::{testForkNoteCall, NOTE_KEY},
        testing, PerpFork,
    },
    host::{InMemoryHost, PerpHost},
    interface::IPerpDex::{
        asSubAccountCall, createSubAccountCall, Adl, CrossLiquidationEnded, FundingSettled,
        Liquidation, Trade,
    },
    run_perp_dex_call, storage, PerpError, PerpOutput,
};

const NEVER: u64 = u64::MAX;
const USER: Address = address!("1111111111111111111111111111111111111111");

fn timestamp(line: &str) -> u64 {
    line.split(' ').nth(1).unwrap().parse().unwrap()
}

fn writes(line: &str) -> bool {
    line.split(' ').nth(2).unwrap() != "0"
}

/// Every block before T is the launch chain's, byte for byte; the first block at or after T that
/// writes perp state is not (the commitment byte moves with the version, and an empty delta folds
/// nothing); nothing breaks on the way; and a node that kept
/// its decoded structs agrees with one that re-reads the bytes at every block.
#[test]
fn a_chain_in_flight_crosses_the_fork_at_any_block() {
    let (launch, base) = run_on(&[(PerpFork::TestNext, NEVER)], Decoded::Kept);
    base.assert_healthy();
    assert_eq!(launch, run_on(&[], Decoded::Alternating).0, "a fork that never comes");

    // Debug builds run the scenario a hundred times slower.
    let crossings = if cfg!(debug_assertions) { 2 } else { 60 };
    let mut traded_after = 0;
    for i in 0..crossings {
        let at = launch.len() * (2 * i + 1) / (2 * crossings);
        let t = timestamp(&launch[at]);
        // T is the time of a block, so "exactly T" is always among the crossed blocks; blocks that
        // share its second before it switch with it.
        let first = launch.iter().position(|l| timestamp(l) >= t).unwrap();
        let schedule = [(PerpFork::TestNext, t)];
        let (kept, chain) = run_on(&schedule, Decoded::Kept);
        chain.assert_healthy();
        assert_eq!(kept[..first], launch[..first], "T = {t}: a block before the fork moved");
        let first_write = (first..launch.len()).find(|j| writes(&kept[*j])).unwrap();
        assert_ne!(kept[first_write], launch[first_write], "T = {t}: the fork did not show");
        let (dropped, _) = run_on(&schedule, Decoded::Dropped);
        assert_eq!(kept, dropped, "T = {t}: a restarted node disagrees with a running one");
        for n in [
            chain.count::<Trade>(),
            chain.count::<Liquidation>(),
            chain.count::<CrossLiquidationEnded>(),
            chain.count::<Adl>(),
            chain.count::<FundingSettled>(),
        ] {
            assert!(n > 0, "T = {t}: the crossed chain stopped doing something");
        }
        // The changed fee must show in the receipts, not only in the commitment byte.
        let receipts = |l: &String| l.rsplit(' ').next().unwrap().to_owned();
        traded_after +=
            (first..launch.len()).any(|j| receipts(&kept[j]) != receipts(&launch[j])) as usize;
    }
    // Only a T at the very end can leave no trade after it.
    assert!(traded_after * 10 >= crossings * 9, "the test rule barely fired: {traded_after}");
}

/// Everything a caller can observe of a call, and whether it wrote.
fn observe(
    h: &mut InMemoryHost,
    input: &[u8],
    gas: u64,
    is_static: bool,
) -> (Result<PerpOutput, PerpError>, usize, u64) {
    let (logs, writes) = (h.logs.len(), h.perp_write_count());
    let out = run_perp_dex_call(input, gas, USER, U256::ZERO, is_static, h);
    (out, h.logs.len() - logs, h.perp_write_count() - writes)
}

/// Before its fork a new selector cannot be told from one that never existed; from T on it works.
#[test]
fn an_inactive_selector_is_an_unknown_selector() {
    const T: u64 = 1_000;
    let _fork = testing::schedule(&[(PerpFork::TestNext, T)]);
    let new = testForkNoteCall { note: 7 }.abi_encode();
    let mut unknown = new.clone();
    unknown[..4].copy_from_slice(&[0xde, 0xad, 0xbe, 0xef]);

    let mut h = InMemoryHost::new(T - 1);
    for is_static in [false, true] {
        for gas in [0, 1, 29_999, 30_000, 30_000_000] {
            for len in [4, 5, new.len()] {
                assert_eq!(
                    format!("{:?}", observe(&mut h, &new[..len], gas, is_static)),
                    format!("{:?}", observe(&mut h, &unknown[..len], gas, is_static)),
                    "gas {gas}, static {is_static}, {len} bytes"
                );
            }
        }
    }
    let (out, logs, writes) = observe(&mut h, &new, 30_000_000, false);
    assert!(matches!(out, Err(PerpError::StatefulInvalidInput)), "{out:?}");
    assert_eq!((logs, writes), (0, 0));

    h.now = T;
    let (out, _, writes) = observe(&mut h, &new, 30_000_000, false);
    assert!(!out.unwrap().reverted);
    assert_eq!(writes, 2, "the new key and the appended field");
    assert_eq!(h.perp_load(NOTE_KEY).unwrap(), [7]);
    assert_eq!(storage::load_global_trading_state(&mut h).unwrap().test_note, 7);
}

/// The same through `asSubAccount`: a selector the fork will whitelist for sub-accounts costs and
/// answers, before it, what an unknown inner selector does.
#[test]
fn an_inactive_inner_selector_is_refused_like_an_unknown_one() {
    const T: u64 = 1_000;
    let _fork = testing::schedule(&[(PerpFork::TestNext, T)]);
    let mut h = InMemoryHost::new(T - 1);
    let create = createSubAccountCall { name: "a".into() }.abi_encode();
    let out = observe(&mut h, &create, 30_000_000, false).0.unwrap();
    let sub = createSubAccountCall::abi_decode_returns(&out.bytes).unwrap();
    let wrap = |data: Vec<u8>| asSubAccountCall { subAccount: sub, data: data.into() }.abi_encode();
    let new = testForkNoteCall { note: 7 }.abi_encode();
    let mut unknown = new.clone();
    unknown[..4].copy_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
    let (new, unknown) = (wrap(new), wrap(unknown));

    for gas in [4_999, 5_000, 34_999, 35_000, 30_000_000] {
        assert_eq!(
            format!("{:?}", observe(&mut h, &new, gas, false)),
            format!("{:?}", observe(&mut h, &unknown, gas, false)),
            "gas {gas}"
        );
    }
    h.now = T;
    let (short, ..) = observe(&mut h, &new, 34_999, false);
    assert!(matches!(short, Err(PerpError::OutOfGas)), "the overhead and the inner cost: {short:?}");
    assert!(!observe(&mut h, &new, 35_000, false).0.unwrap().reverted);
}

/// An appended field on a "delete when default" blob: absent, old bytes and new bytes all read, and
/// the field alone keeps the key alive.
#[test]
fn appended_fields_read_both_formats() {
    let mut h = InMemoryHost::new(1);
    let key = perp_core::keys::global_status_key();
    // The launch encoding: `[global_status, withdrawals_paused]`.
    h.perp_store(key, vec![0x92, 0x01, 0xc3]);
    let mut state = storage::load_global_trading_state(&mut h).unwrap();
    assert_eq!((state.global_status, state.withdrawals_paused, state.test_note), (1, true, 0));
    storage::save_global_trading_state(&mut h, &state).unwrap();
    assert_eq!(h.perp_load(key).unwrap(), [0x92, 0x01, 0xc3], "rewritten in the launch format");
    state.test_note = 9;
    storage::save_global_trading_state(&mut h, &state).unwrap();
    assert_eq!(h.perp_load(key).unwrap(), [0x93, 0x01, 0xc3, 0x09]);
    let only_note = crate::types::GlobalTradingState { test_note: 9, ..Default::default() };
    storage::save_global_trading_state(&mut h, &only_note).unwrap();
    assert_eq!(storage::load_global_trading_state(&mut h).unwrap(), only_note);
}
