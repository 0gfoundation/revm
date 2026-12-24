//! A selector before its fork, called through real EVM frames: a transaction of its own and a
//! contract's CALL must not tell it from a selector that never existed (hardfork spec §6, §8.6).

use alloy_sol_types::SolCall;
use perp_engine::fork::{test_rules::testForkNoteCall, testing, PerpFork};
use revm::{context_interface::result::ExecutionResult, primitives::address};

use crate::perp_undo_tests::{ok, print, send, send_to, world, NOW, VAULT};

#[test]
fn perp_fork_an_inactive_selector_is_unknown_to_transactions_and_contracts() {
    let caller = address!("1111111111111111111111111111111111111111");
    let new = testForkNoteCall { note: 7 }.abi_encode();
    let mut unknown = new.clone();
    unknown[..4].copy_from_slice(&[0xde, 0xad, 0xbe, 0xef]);

    let mut evm = world();
    {
        let _fork = testing::schedule(&[(PerpFork::TestNext, NOW + 1)]);
        let before = print(&evm);
        let direct = send(&mut evm, caller, &new).unwrap();
        assert!(matches!(direct, ExecutionResult::Halt { .. }), "{direct:?}");
        assert_eq!(direct, send(&mut evm, caller, &unknown).unwrap(), "as a transaction");
        // Same calldata size and zero bytes, so the intrinsic gas is the same too.
        assert_eq!(
            send_to(&mut evm, caller, VAULT, &new).unwrap(),
            send_to(&mut evm, caller, VAULT, &unknown).unwrap(),
            "from a contract"
        );
        assert_eq!(print(&evm), before, "nothing was written");
    }
    let _fork = testing::schedule(&[(PerpFork::TestNext, NOW)]);
    ok(&mut evm, caller, &new);
    assert!(send_to(&mut evm, caller, VAULT, &new).unwrap().is_success());
}
