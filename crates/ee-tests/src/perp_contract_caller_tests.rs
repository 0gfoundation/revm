//! End to end: contracts calling the PerpDEX through the REAL revm handler (the caller gate).
//!
//! The engine admits a contract caller over CALL (and STATICCALL, for the views) — it acts on its
//! OWN account — refuses DELEGATECALL / CALLCODE (they would run the engine on behalf of the
//! calling contract, a DELEGATECALL also inheriting ITS caller), and keeps the signed selectors
//! EOA-direct (their replay burn is sticky). A contract's perp calls are atomic with it: a frame
//! above that reverts later takes their writes with it.
//!
//! The contracts are hand-assembled forwarders ([`forwarder`]): each copies a fixed list of
//! payloads from its own code and sends them to `0x…1003` one after another ([`forwarder_to`]: to
//! any target — `perp_vault_tests` chains two of them).

use alloy_sol_types::SolCall;
use perp_engine::{
    fault::{self, FaultKind},
    interface::IPerpDex::{
        batchPlaceOrdersCall, getAccountCall, internalTransferCall, transferFromPerpCall,
        transferToPerpCall, vaultWithdrawCall, PlaceItem,
    },
    PERP_DEX_ADDRESS,
};
use revm::{
    context::{ContextTr, JournalTr, TxEnv},
    context_interface::result::{EVMError, ExecutionResult},
    primitives::{address, Address, Bytes, FixedBytes, TxKind, U256},
    state::{AccountInfo, Bytecode},
    ExecuteEvm,
};

use crate::perp_undo_tests::{
    ok, place, print, register_key, revert_reason, send, signed_place, vault_deposit, via_vault,
    world, PerpEvm, Unavailable, ALICE, BOB, PRICE, TX_GAS, USD,
};

const MALLORY: Address = address!("3333333333333333333333333333333333333333");
pub(crate) const E_DELEGATED: &str = "perpdex: DELEGATECALL and CALLCODE are not allowed";
const E_SIGNED: &str = "perpdex: signed calls must be sent directly by an EOA";

// ── The forwarder ───────────────────────────────────────────────────────────────────────────

/// The opcode a forwarder reaches `0x…1003` with.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Op {
    Call = 0xf1,
    CallCode = 0xf2,
    DelegateCall = 0xf4,
    StaticCall = 0xfa,
}

/// What a forwarder does when one of its perp calls fails.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum OnFail {
    /// Revert with the callee's revert data.
    Bubble,
    /// Carry on (a `try`): the failed call is simply dropped.
    Ignore,
}

/// How a forwarder ends once every call has gone through.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Then {
    /// STOP: the transaction succeeds with the perp calls' effects.
    Stop,
    /// REVERT with empty data: a frame ABOVE the perp calls reverts after they succeeded.
    Revert,
    /// RETURN the last call's return data.
    ReturnData,
}

/// Runtime code that sends `payloads` to `0x…1003` in order with `op` and all the gas, then ends
/// with `then`. The payloads ride at the end of the code (CODECOPY). PUSH0 needs Shanghai; the
/// test chain runs Cancun.
pub(crate) fn forwarder(op: Op, payloads: &[Vec<u8>], on_fail: OnFail, then: Then) -> Bytes {
    forwarder_to(PERP_DEX_ADDRESS, op, payloads, on_fail, then)
}

/// [`forwarder`] to any `target` (PUSH20), e.g. another forwarder.
pub(crate) fn forwarder_to(
    target: Address,
    op: Op,
    payloads: &[Vec<u8>],
    on_fail: OnFail,
    then: Then,
) -> Bytes {
    fn push2(code: &mut Vec<u8>, v: usize) -> usize {
        let v = u16::try_from(v).expect("fits PUSH2");
        code.push(0x61);
        code.extend_from_slice(&v.to_be_bytes());
        code.len() - 2
    }
    let mut code = Vec::new();
    let mut data_patches = Vec::new();
    for p in payloads {
        // CODECOPY(dest 0, offset <patched>, size len)
        push2(&mut code, p.len());
        data_patches.push(push2(&mut code, 0));
        code.extend_from_slice(&[0x5f, 0x39]);
        // op(gas, 0x1003, [value 0,] args 0..len, ret 0..0)
        code.extend_from_slice(&[0x5f, 0x5f]); // retSize, retOffset
        push2(&mut code, p.len()); // argsSize
        code.push(0x5f); // argsOffset
        if matches!(op, Op::Call | Op::CallCode) {
            code.push(0x5f); // value
        }
        code.push(0x73); // PUSH20 target
        code.extend_from_slice(target.as_slice());
        code.extend_from_slice(&[0x5a, op as u8]); // GAS, op
        match on_fail {
            OnFail::Ignore => code.push(0x50), // POP the success flag
            OnFail::Bubble => {
                let next = push2(&mut code, 0);
                code.push(0x57); // JUMPI to `next` on success
                // RETURNDATACOPY(0, 0, size); REVERT(0, size)
                code.extend_from_slice(&[0x3d, 0x5f, 0x5f, 0x3e, 0x3d, 0x5f, 0xfd]);
                let here = code.len();
                code[next..next + 2].copy_from_slice(&(here as u16).to_be_bytes());
                code.push(0x5b); // JUMPDEST
            }
        }
    }
    match then {
        Then::Stop => code.push(0x00),
        Then::Revert => code.extend_from_slice(&[0x5f, 0x5f, 0xfd]),
        // RETURNDATACOPY(0, 0, size); RETURN(0, size)
        Then::ReturnData => {
            code.extend_from_slice(&[0x3d, 0x5f, 0x5f, 0x3e, 0x3d, 0x5f, 0xf3])
        }
    }
    let mut at = code.len();
    for (patch, p) in data_patches.into_iter().zip(payloads) {
        code[patch..patch + 2].copy_from_slice(&(at as u16).to_be_bytes());
        at += p.len();
    }
    for p in payloads {
        code.extend_from_slice(p);
    }
    code.into()
}

/// Puts `code` at `at`, an address the chain has not loaded yet.
pub(crate) fn deploy(evm: &mut PerpEvm, at: Address, code: Bytes) {
    assert!(!evm.ctx.journal_ref().state.contains_key(&at), "{at} already loaded");
    evm.ctx
        .db_mut()
        .inner
        .insert_account_info(at, AccountInfo::default().with_code(Bytecode::new_raw(code)));
}

/// One transaction from `from` to `to` (a forwarder: it ignores its calldata).
pub(crate) fn poke(
    evm: &mut PerpEvm,
    from: Address,
    to: Address,
) -> Result<ExecutionResult, EVMError<Unavailable>> {
    evm.transact_one(
        TxEnv::builder()
            .caller(from)
            .kind(TxKind::Call(to))
            .gas_limit(TX_GAS)
            .gas_price(0)
            .build_fill(),
    )
}

#[track_caller]
pub(crate) fn poke_ok(evm: &mut PerpEvm, from: Address, to: Address) -> ExecutionResult {
    let r = poke(evm, from, to).expect("not a hard failure");
    assert!(r.is_success(), "{to}: {r:?}");
    r
}

/// `(spot, perp wallet)` of `user`, through the view.
fn balances(evm: &mut PerpEvm, user: Address) -> (U256, i128) {
    let r = ok(evm, ALICE, &getAccountCall { user }.abi_encode());
    let a = getAccountCall::abi_decode_returns(r.output().expect("output")).expect("decodes");
    (a.usdcBalance, a.totalWalletBalance)
}

fn transfer_spot(to: Address, dollars: u64) -> Vec<u8> {
    internalTransferCall { to, fromWallet: 0, toWallet: 0, amount: dollars * USD }.abi_encode()
}

fn to_perp(dollars: u64) -> Vec<u8> {
    transferToPerpCall { amount: dollars * USD }.abi_encode()
}

fn resting_bids() -> Vec<u8> {
    let bid = |price| PlaceItem {
        marketId: 1,
        side: 0,
        price,
        quantity: 1,
        orderType: 0,
        tif: 0,
        clientOrderId: FixedBytes::default(),
        flags: 0,
    };
    batchPlaceOrdersCall { orders: vec![bid(PRICE - 100), bid(PRICE - 200)] }.abi_encode()
}

/// What a contract does in [`an_outer_revert_unwinds_every_perp_call_it_made`]: fund its perp
/// wallet, take BOB's ask, rest two bids — three perp calls, a batch among them.
fn trade_payloads() -> Vec<Vec<u8>> {
    vec![to_perp(400), place(0, PRICE, 2, 0), resting_bids()]
}

const C1: Address = address!("c000000000000000000000000000000000000001");
const C2: Address = address!("c000000000000000000000000000000000000002");

// ── Cases ───────────────────────────────────────────────────────────────────────────────────

/// A contract calls with CALL and acts as ITSELF: three perp calls in one transaction on its own
/// spot / perp wallet / position. Its money arrives through the custody vault (another contract,
/// whose CALL the engine also admits) and leaves the same way (`vaultWithdraw`, for the contract's
/// own account); the contract itself cannot play the vault.
#[test]
fn a_contract_calls_the_perp_dex_as_itself() {
    let mut evm = world();
    let (alice_spot, _) = balances(&mut evm, ALICE);
    ok(&mut evm, ALICE, &transfer_spot(C1, 500));
    deploy(
        &mut evm,
        C1,
        forwarder(
            Op::Call,
            &[
                to_perp(400),
                place(0, PRICE, 2, 0),
                transferFromPerpCall { amount: 10 * USD }.abi_encode(),
            ],
            OnFail::Bubble,
            Then::Stop,
        ),
    );
    let r = poke_ok(&mut evm, ALICE, C1);
    assert!(!r.logs().is_empty(), "the fill published its events");

    let (spot, wallet) = balances(&mut evm, C1);
    assert_eq!(spot, U256::from(110 * USD), "500 in, 400 to perp, 10 back");
    assert!(wallet > 0 && wallet <= (390 * USD) as i128, "{wallet}");
    // Money in and out of the contract's account goes through the vault, like anyone's.
    via_vault(&mut evm, ALICE, &vault_deposit(C1, 10));
    let out = vaultWithdrawCall { account: C1, amount: U256::from(60 * USD) }.abi_encode();
    via_vault(&mut evm, ALICE, &out);
    assert_eq!(balances(&mut evm, C1).0, U256::from(60 * USD), "110 + 10 in − 60 out");
    // A contract that is not the vault cannot credit itself.
    deploy(&mut evm, C2, forwarder(Op::Call, &[vault_deposit(C2, 1)], OnFail::Bubble, Then::Stop));
    let r = poke(&mut evm, ALICE, C2).unwrap();
    assert_eq!(revert_reason(&r), "vaultDeposit: caller is not the current vault");
    assert_eq!(balances(&mut evm, C2).0, U256::ZERO);
    let r = ok(&mut evm, ALICE, &getAccountCall { user: C1 }.abi_encode());
    let a = getAccountCall::abi_decode_returns(r.output().unwrap()).unwrap();
    assert_eq!(a.positions.len(), 1, "the contract holds the position");
    assert_eq!(balances(&mut evm, ALICE).0, alice_spot - U256::from(500 * USD), "ALICE: only the gift");
}

/// A frame above the contract's perp calls reverts after all of them SUCCEEDED (a fill, a batch):
/// nothing of them is left — not in the block's perp delta or the logs — and a
/// chain that saw the reverted attempt behaves exactly like one that never did, call for call.
#[test]
fn an_outer_revert_unwinds_every_perp_call_it_made() {
    let mut saw = world();
    let mut never = world();
    for evm in [&mut saw, &mut never] {
        ok(evm, ALICE, &transfer_spot(C1, 500));
        deploy(evm, C2, forwarder(Op::Call, &trade_payloads(), OnFail::Bubble, Then::Stop));
    }
    assert_eq!(print(&saw), print(&never));

    deploy(&mut saw, C1, forwarder(Op::Call, &trade_payloads(), OnFail::Bubble, Then::Revert));
    let r = poke(&mut saw, ALICE, C1).unwrap();
    assert!(
        matches!(&r, ExecutionResult::Revert { output, .. } if output.is_empty()),
        "the deliberate outer revert, not a perp failure: {r:?}"
    );
    assert_eq!(print(&saw), print(&never), "the reverted perp calls left a trace");
    assert!(saw.ctx.journal_ref().logs.is_empty());
    assert_eq!(saw.ctx.journal_ref().depth, 0);

    // ...and nothing hidden either: the same calls for real, from C2 (C1's code reverts) on both
    // chains, then more trading against what they left.
    for evm in [&mut saw, &mut never] {
        ok(evm, ALICE, &transfer_spot(C2, 500));
    }
    let a = poke(&mut saw, ALICE, C2).unwrap();
    let b = poke(&mut never, ALICE, C2).unwrap();
    assert!(a.is_success(), "{a:?}");
    assert_eq!(a, b, "the same call on both chains");
    for (from, input) in [(ALICE, place(0, PRICE, 1, 0)), (BOB, place(1, PRICE - 100, 1, 1))] {
        let a = send(&mut saw, from, &input).unwrap();
        let b = send(&mut never, from, &input).unwrap();
        assert_eq!(a, b, "{from}");
    }
    assert_eq!(print(&saw), print(&never));
}

/// A contract may swallow a perp call's REVERT (that call left nothing) and carry on — but not a
/// `Fatal`: the provider's error ends the whole transaction, which the handler discards.
#[test]
fn a_contract_can_catch_a_perp_revert_but_never_a_fatal() {
    for kind in [FaultKind::Reject, FaultKind::Fatal] {
        let mut evm = world();
        ok(&mut evm, ALICE, &transfer_spot(C1, 100));
        deploy(
            &mut evm,
            C1,
            forwarder(Op::Call, &[to_perp(50), to_perp(50)], OnFail::Ignore, Then::Stop),
        );
        let pre = print(&evm);
        // Trip the transaction's first perp write: the first `transferToPerp`'s.
        let (r, tripped) = {
            let _armed = fault::arm(1, kind);
            let r = poke(&mut evm, ALICE, C1);
            (r, fault::take_tripped())
        };
        assert!(tripped, "{kind:?}");
        match (kind, r) {
            (FaultKind::Reject, Ok(r)) => {
                assert!(r.is_success(), "the contract caught the revert: {r:?}");
                // The first transfer left nothing; the second landed.
                assert_eq!(balances(&mut evm, C1), (U256::from(50 * USD), (50 * USD) as i128));
            }
            (FaultKind::Fatal, Err(EVMError::Custom(e))) => {
                assert!(e.contains(fault::FAULT_REASON), "{e}");
                assert_eq!(print(&evm), pre, "the discarded transaction left a trace");
                assert_eq!(balances(&mut evm, C1), (U256::from(100 * USD), 0));
            }
            (kind, other) => panic!("{kind:?}: unexpected {other:?}"),
        }
        assert_eq!(evm.ctx.journal_ref().depth, 0);
    }
}

/// DELEGATECALL runs the engine with the CALLER INHERITED: a contract ALICE merely calls would
/// move ALICE's money. Refused — and CALLCODE (which runs it as the calling contract) with it.
#[test]
fn delegatecall_and_callcode_are_refused() {
    let mut evm = world();
    let (alice_spot, _) = balances(&mut evm, ALICE);
    for (op, at) in [(Op::DelegateCall, C1), (Op::CallCode, C2)] {
        deploy(&mut evm, at, forwarder(op, &[transfer_spot(MALLORY, 500)], OnFail::Bubble, Then::Stop));
        let pre = print(&evm);
        let r = poke(&mut evm, ALICE, at).unwrap();
        assert_eq!(revert_reason(&r), E_DELEGATED, "{op:?}");
        assert_eq!(print(&evm), pre, "{op:?}");
    }
    assert_eq!(balances(&mut evm, ALICE).0, alice_spot);
    assert_eq!(balances(&mut evm, MALLORY).0, U256::ZERO);
}

/// STATICCALL reaches the views, returning exactly what a direct call returns; a mutating
/// selector under it fails (the static check) and writes nothing.
#[test]
fn staticcall_reads_the_views_and_cannot_write() {
    let mut evm = world();
    let view = getAccountCall { user: ALICE }.abi_encode();
    deploy(&mut evm, C1, forwarder(Op::StaticCall, &[view.clone()], OnFail::Bubble, Then::ReturnData));
    let via_contract = poke_ok(&mut evm, BOB, C1);
    let direct = ok(&mut evm, BOB, &view);
    assert_eq!(via_contract.output(), direct.output());

    deploy(&mut evm, C2, forwarder(Op::StaticCall, &[to_perp(1)], OnFail::Bubble, Then::Stop));
    let pre = print(&evm);
    let r = poke(&mut evm, ALICE, C2).unwrap();
    assert!(matches!(r, ExecutionResult::Revert { .. }), "{r:?}");
    assert_eq!(print(&evm), pre);
}

/// A signed call from a contract is refused BEFORE its burn: otherwise anyone holding a user's
/// signed payload could run it and revert the frame above — the order undone, the signature
/// spent. The same payload then goes through when an EOA relays it.
#[test]
fn signed_calls_stay_eoa_direct() {
    let mut evm = world();
    let sk = register_key(&mut evm, ALICE);
    // A resting bid under BOB's ask.
    let input = signed_place(&evm, &sk, ALICE, 0, PRICE - 1_000, 1, 0, 0);
    deploy(&mut evm, C1, forwarder(Op::Call, &[input.clone()], OnFail::Bubble, Then::Stop));
    let pre = print(&evm);
    let r = poke(&mut evm, BOB, C1).unwrap();
    assert_eq!(revert_reason(&r), E_SIGNED);
    assert_eq!(print(&evm), pre, "not even the burn");
    ok(&mut evm, BOB, &input);
    let r = send(&mut evm, BOB, &input).unwrap();
    assert!(revert_reason(&r).contains("duplicate signature"), "{r:?}");
}

/// No recorded call target outlives its transaction (the journal resets it at every transaction
/// boundary; the handler also clears it as each precompile call returns — belt and braces, since
/// the engine reads it only during a run, which always sets it first).
#[test]
fn the_call_target_does_not_outlive_the_transaction() {
    let mut evm = world();
    deploy(&mut evm, C1, forwarder(Op::DelegateCall, &[to_perp(1)], OnFail::Ignore, Then::Stop));
    poke_ok(&mut evm, ALICE, C1);
    assert_eq!(evm.ctx.journal_ref().precompile_call_target(), None);
}
