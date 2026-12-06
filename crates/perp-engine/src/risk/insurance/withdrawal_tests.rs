//! The 72-hour insurance-fund withdrawal (`docs/perpdex-vault-custody-spec.md` §12, O16, Q25–Q32):
//! `proposeInsuranceFundWithdrawal`, `cancelInsuranceFundWithdrawal`,
//! `executeInsuranceFundWithdrawal` and `getPendingInsuranceFundWithdrawal`, through the call shell
//! on a real revm journal — every refusal with its exact text in its exact order, write-free and
//! leaving the pending withdrawal as it was; the 72-hour edge to the second (eta − 1 refused, eta
//! accepted) and the 7-day expiry (eta + 7 d accepted, one second later refused); Q29's
//! replace-and-restart (its `Cancelled` first), the expired-but-untouched proposal, the refused
//! re-proposal; the guardian's cancel and Q29's silent empty cancel; Q26 / Q31 (paid to the admin
//! AT EXECUTION, an admin handover keeps the proposal, a pending vault change beside it); the fund
//! shrinking under a proposal; Q30's event order; Q32 (no pause or status touches it); the
//! contract-caller gate; and that no call ever writes sticky.

use alloy_sol_types::{SolCall, SolEvent};
use context::{BlockEnv, CfgEnv, Context, ContextTr, Journal, JournalTr, TxEnv};
use database::InMemoryDB;
use primitives::{address, hardfork::SpecId, Address, Log, U256};

use crate::{
    interface::IPerpDex::{
        acceptAdminCall, cancelInsuranceFundWithdrawalCall, depositInsuranceFundCall,
        executeInsuranceFundWithdrawalCall, getInsuranceFundCall,
        getPendingInsuranceFundWithdrawalCall, initVaultCall, proposeInsuranceFundWithdrawalCall,
        proposeVaultChangeCall, setGlobalStatusCall, setWithdrawalsPausedCall, transferAdminCall,
        AccountBalanceChanged, InsuranceFundChanged, InsuranceFundWithdrawalCancelled,
        InsuranceFundWithdrawalExecuted, InsuranceFundWithdrawalProposed,
    },
    run_perp_dex_call, storage,
    tests::test_vault::{deploy_test_vault_code, reason, TEST_VAULT, TEST_VAULT_CODE},
    types::{PendingIfWithdrawal, ADMIN_DELAY_EXPIRY_SECS, ADMIN_DELAY_SECS},
    PerpOutput, PERP_DEX_ADDRESS,
};

type TestCtx = Context<BlockEnv, TxEnv, CfgEnv, InMemoryDB, Journal<InMemoryDB>, ()>;

const ADMIN: Address = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
const GUARDIAN: Address = address!("9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a");
const STRANGER: Address = address!("2222222222222222222222222222222222222222");
/// The next admin, for the handover (Q31).
const NEXT_ADMIN: Address = address!("6666666666666666666666666666666666666666");
/// A vault to propose beside a pending withdrawal (Q31).
const NEW_VAULT: Address = address!("5afe00000000000000000000000000000000beef");
const GAS: u64 = 1_000_000;
const USDC: u64 = 1_000_000;
/// What the admin's perp wallet starts with, and what it seeds the fund with.
const WALLET: u64 = 1_000 * USDC;
const FUND: u64 = 100 * USDC;
/// The block clock at the start of every test.
const T0: u64 = 1_700_000_000;
/// The first second a withdrawal proposed at [`T0`] may execute.
const ETA: u64 = T0 + ADMIN_DELAY_SECS;
/// The last second it may execute.
const EXPIRY: u64 = ETA + ADMIN_DELAY_EXPIRY_SECS;

const E_NO_ADMIN: &str = "not authorised: admin not initialised";
const E_NOT_ADMIN: &str = "not authorised: caller is not admin";
const E_NOT_ADMIN_OR_GUARDIAN: &str = "not authorised: caller is not admin or guardian";
const E_P_CALLDATA: &str = "proposeInsuranceFundWithdrawal: invalid calldata";
const E_P_ZERO: &str = "proposeInsuranceFundWithdrawal: amount must be > 0";
const E_P_I64: &str = "proposeInsuranceFundWithdrawal: amount must be <= i64::MAX";
const E_P_NOT_POSITIVE: &str = "proposeInsuranceFundWithdrawal: fund balance is not positive";
const E_P_EXCEEDS: &str = "proposeInsuranceFundWithdrawal: amount exceeds fund balance";
const E_X_NONE: &str = "executeInsuranceFundWithdrawal: no withdrawal pending";
const E_X_EARLY: &str = "executeInsuranceFundWithdrawal: the 72-hour delay has not passed";
const E_X_EXPIRED: &str = "executeInsuranceFundWithdrawal: the withdrawal has expired";
const E_X_EXCEEDS: &str = "executeInsuranceFundWithdrawal: amount exceeds fund balance";
const E_WALLET: &str = "perp wallet: balance overflow";

/// A chain with the admin and the guardian set, the test vault set (`initVault`), the clock at
/// [`T0`], the admin's perp wallet at [`WALLET`] and the fund seeded with [`FUND`] out of it
/// (`depositInsuranceFund` — never a direct fund write).
fn ctx() -> TestCtx {
    let mut ctx = bare_ctx();
    storage::save_admin(&mut ctx, ADMIN).unwrap();
    storage::save_guardian(&mut ctx, GUARDIAN).unwrap();
    ok(&mut ctx, ADMIN, &initVaultCall { vault: TEST_VAULT }.abi_encode());
    ok(&mut ctx, ADMIN, &depositInsuranceFundCall { amount: FUND }.abi_encode());
    assert_eq!(fund(&mut ctx), i128::from(FUND));
    ctx
}

/// The bare chain: accounts loaded, the test vault's code deployed, the admin's perp wallet funded
/// (a fixture write), NO admin set.
fn bare_ctx() -> TestCtx {
    let mut ctx: TestCtx = Context::new(InMemoryDB::default(), SpecId::CANCUN);
    ctx.block.timestamp = U256::from(T0);
    for a in [PERP_DEX_ADDRESS, ADMIN, GUARDIAN, STRANGER, NEXT_ADMIN, Address::ZERO] {
        JournalTr::load_account(ctx.journal_mut(), a).unwrap();
    }
    deploy_test_vault_code(&mut ctx);
    let j = ctx.journal_mut();
    j.load_account(NEW_VAULT).unwrap();
    j.set_code(NEW_VAULT, state::Bytecode::new_raw(TEST_VAULT_CODE.to_vec().into()));
    storage::mutate_account(&mut ctx, ADMIN, |a| a.perp_wallet_balance = i128::from(WALLET))
        .unwrap();
    let _ = JournalTr::take_logs(ctx.journal_mut());
    ctx
}

/// [`ctx`] with `amount` proposed at [`T0`].
fn ctx_proposed(amount: u64) -> TestCtx {
    let mut ctx = ctx();
    ok(&mut ctx, ADMIN, &propose(amount));
    ctx
}

fn at(ctx: &mut TestCtx, t: u64) {
    ctx.block.timestamp = U256::from(t);
}

fn call(ctx: &mut TestCtx, caller: Address, input: &[u8]) -> PerpOutput {
    run_perp_dex_call(input, GAS, caller, U256::ZERO, false, ctx).expect("no hard failure")
}

/// A call that must succeed; returns its output and logs. None of these calls writes sticky.
fn ok(ctx: &mut TestCtx, caller: Address, input: &[u8]) -> (PerpOutput, Vec<Log>) {
    let _ = JournalTr::take_logs(ctx.journal_mut());
    let sticky = JournalTr::perp_sticky_write_count(ctx.journal_ref());
    let out = call(ctx, caller, input);
    assert!(!out.reverted, "unexpected revert: {}", reason(&out));
    assert_eq!(JournalTr::perp_sticky_write_count(ctx.journal_ref()), sticky, "a sticky write");
    (out, JournalTr::take_logs(ctx.journal_mut()))
}

/// A call refused with exactly `want`, writing and logging nothing, and leaving the pending
/// withdrawal, the fund and the admin's wallet as they were.
fn refused(ctx: &mut TestCtx, caller: Address, input: &[u8], want: &str) {
    let _ = JournalTr::take_logs(ctx.journal_mut());
    let writes = JournalTr::perp_write_count(ctx.journal_ref());
    let sticky = JournalTr::perp_sticky_write_count(ctx.journal_ref());
    // The stored fund, not the view: a view refuses inside a DELEGATECALL frame too.
    let stored_fund = |ctx: &mut TestCtx| storage::load_insurance_fund(ctx).unwrap();
    let (p, f, w) = (pending(ctx), stored_fund(ctx), wallet(ctx, ADMIN));
    let out = call(ctx, caller, input);
    assert!(out.reverted, "expected `{want}`, the call succeeded");
    assert_eq!(reason(&out), want);
    assert_eq!(JournalTr::perp_write_count(ctx.journal_ref()), writes, "[{want}] wrote");
    assert_eq!(JournalTr::perp_sticky_write_count(ctx.journal_ref()), sticky, "[{want}] sticky");
    assert!(JournalTr::take_logs(ctx.journal_mut()).is_empty(), "[{want}] logged");
    assert_eq!(pending(ctx), p, "[{want}] the pending withdrawal moved");
    assert_eq!((stored_fund(ctx), wallet(ctx, ADMIN)), (f, w), "[{want}] money moved");
}

fn propose(amount: u64) -> Vec<u8> {
    proposeInsuranceFundWithdrawalCall { amount }.abi_encode()
}

fn cancel() -> Vec<u8> {
    cancelInsuranceFundWithdrawalCall {}.abi_encode()
}

fn execute() -> Vec<u8> {
    executeInsuranceFundWithdrawalCall {}.abi_encode()
}

fn pending(ctx: &mut TestCtx) -> Option<PendingIfWithdrawal> {
    storage::load_pending_if_withdrawal(ctx).unwrap()
}

/// `getPendingInsuranceFundWithdrawal`, statically, from the zero address (an `eth_call` without
/// `from`): `(amount, executableAt, expiresAt)`.
fn pending_view(ctx: &mut TestCtx) -> (u64, u64, u64) {
    let input = getPendingInsuranceFundWithdrawalCall {}.abi_encode();
    let out = run_perp_dex_call(&input, GAS, Address::ZERO, U256::ZERO, true, ctx).unwrap();
    assert!(!out.reverted, "{}", reason(&out));
    assert_eq!(out.gas_used, 5_000);
    let r = getPendingInsuranceFundWithdrawalCall::abi_decode_returns(&out.bytes).unwrap();
    (r.amount, r.executableAt, r.expiresAt)
}

/// `getInsuranceFund`, statically (`int128`).
fn fund(ctx: &mut TestCtx) -> i128 {
    let input = getInsuranceFundCall {}.abi_encode();
    let out = run_perp_dex_call(&input, GAS, Address::ZERO, U256::ZERO, true, ctx).unwrap();
    assert!(!out.reverted, "{}", reason(&out));
    let f = getInsuranceFundCall::abi_decode_returns(&out.bytes).unwrap();
    assert_eq!(f, storage::load_insurance_fund(ctx).unwrap());
    f
}

fn wallet(ctx: &mut TestCtx, u: Address) -> i128 {
    storage::load_account(ctx, u).unwrap().perp_wallet_balance
}

/// The events this file cares about, decoded, in order (every log is the precompile's).
#[derive(Debug, PartialEq)]
enum Ev {
    /// `(amount, executableAt, expiresAt)`
    Proposed(u64, u64, u64),
    /// `(amount, by)`
    Cancelled(u64, Address),
    /// `(admin, amount)`
    Executed(Address, u64),
    /// `(delta, newBalance)`
    Fund(i64, i128),
    /// `(user, reason)`
    Balance(Address, u8),
}

fn evs(logs: &[Log]) -> Vec<Ev> {
    logs.iter()
        .map(|l| {
            assert_eq!(l.address, PERP_DEX_ADDRESS);
            let (t, d) = (l.data.topics(), &l.data.data);
            if t[0] == InsuranceFundWithdrawalProposed::SIGNATURE_HASH {
                let e = InsuranceFundWithdrawalProposed::decode_raw_log(t, d).unwrap();
                Ev::Proposed(e.amount, e.executableAt, e.expiresAt)
            } else if t[0] == InsuranceFundWithdrawalCancelled::SIGNATURE_HASH {
                let e = InsuranceFundWithdrawalCancelled::decode_raw_log(t, d).unwrap();
                Ev::Cancelled(e.amount, e.by)
            } else if t[0] == InsuranceFundWithdrawalExecuted::SIGNATURE_HASH {
                let e = InsuranceFundWithdrawalExecuted::decode_raw_log(t, d).unwrap();
                Ev::Executed(e.admin, e.amount)
            } else if t[0] == InsuranceFundChanged::SIGNATURE_HASH {
                let e = InsuranceFundChanged::decode_raw_log(t, d).unwrap();
                Ev::Fund(e.delta, e.newBalance)
            } else if t[0] == AccountBalanceChanged::SIGNATURE_HASH {
                let e = AccountBalanceChanged::decode_raw_log(t, d).unwrap();
                Ev::Balance(e.user, e.reason)
            } else {
                panic!("unexpected event {}", t[0])
            }
        })
        .collect()
}

// ── proposeInsuranceFundWithdrawal ─────────────────────────────────────────────────────────────

/// A proposal records `{amount, now + 72 h}` and announces the whole window; no money moves, and
/// the getter reports it. The key is ordinary (non-sticky) and not a replay-guard key.
#[test]
fn a_proposal_records_the_withdrawal_and_announces_its_window() {
    let mut ctx = ctx();
    assert_eq!(pending_view(&mut ctx), (0, 0, 0), "nothing pending");
    let (_, logs) = ok(&mut ctx, ADMIN, &propose(30 * USDC));
    assert_eq!(evs(&logs), [Ev::Proposed(30 * USDC, ETA, EXPIRY)]);
    let want = PendingIfWithdrawal { amount: 30 * USDC, executable_at: ETA };
    assert_eq!(pending(&mut ctx), Some(want));
    assert_eq!(pending_view(&mut ctx), (30 * USDC, ETA, EXPIRY));
    assert_eq!(fund(&mut ctx), i128::from(FUND), "no money moves");
    assert_eq!(wallet(&mut ctx, ADMIN), i128::from(WALLET - FUND));
    assert!(!perp_core::keys::is_replay_guard_key(&perp_core::keys::pending_if_withdrawal_key()));
}

/// Q28: the proposal's refusals, each in the spec's order (§12.2), each write-free.
#[test]
fn a_proposal_refuses_in_the_spec_order() {
    // No admin: the gate answers first (after the calldata).
    let mut bare = bare_ctx();
    refused(&mut bare, ADMIN, &propose(1)[..20], E_P_CALLDATA);
    refused(&mut bare, ADMIN, &propose(0), E_NO_ADMIN);
    refused(&mut bare, Address::ZERO, &propose(1), E_NO_ADMIN);

    let mut ctx = ctx();
    refused(&mut ctx, ADMIN, &propose(1)[..20], E_P_CALLDATA);
    for caller in [STRANGER, GUARDIAN, Address::ZERO] {
        refused(&mut ctx, caller, &propose(0), E_NOT_ADMIN);
    }
    refused(&mut ctx, ADMIN, &propose(0), E_P_ZERO);
    // `amount ≤ i64::MAX` before the fund (and the text avoids the overflow scan's `exceeds i64`).
    refused(&mut ctx, ADMIN, &propose(u64::MAX), E_P_I64);
    refused(&mut ctx, ADMIN, &propose((i64::MAX as u64) + 1), E_P_I64);
    refused(&mut ctx, ADMIN, &propose(i64::MAX as u64), E_P_EXCEEDS);
    refused(&mut ctx, ADMIN, &propose(FUND + 1), E_P_EXCEEDS);
    // The whole fund is a valid amount.
    ok(&mut ctx, ADMIN, &propose(FUND));

    // A fund at zero or below zero (O15): "not positive", before the amount comparison.
    for f in [0, -1, -5 * i128::from(USDC)] {
        let mut c = self::ctx();
        storage::save_insurance_fund(&mut c, f).unwrap();
        refused(&mut c, ADMIN, &propose(1), E_P_NOT_POSITIVE);
        refused(&mut c, ADMIN, &propose(0), E_P_ZERO);
        refused(&mut c, ADMIN, &propose(u64::MAX), E_P_I64);
    }
}

/// Q29: a new proposal REPLACES the pending one and restarts the clock — the old one's
/// `InsuranceFundWithdrawalCancelled(oldAmount, caller)` first, then the new `Proposed`. Proposing
/// the same amount again is a replacement too (the clock still restarts).
#[test]
fn a_new_proposal_replaces_the_pending_one_and_restarts_the_clock() {
    let mut ctx = ctx_proposed(10 * USDC);
    at(&mut ctx, T0 + 100);
    let (_, logs) = ok(&mut ctx, ADMIN, &propose(20 * USDC));
    assert_eq!(
        evs(&logs),
        [Ev::Cancelled(10 * USDC, ADMIN), Ev::Proposed(20 * USDC, ETA + 100, EXPIRY + 100)]
    );
    assert_eq!(pending_view(&mut ctx), (20 * USDC, ETA + 100, EXPIRY + 100));
    at(&mut ctx, T0 + 200);
    let (_, logs) = ok(&mut ctx, ADMIN, &propose(20 * USDC));
    assert_eq!(
        evs(&logs),
        [Ev::Cancelled(20 * USDC, ADMIN), Ev::Proposed(20 * USDC, ETA + 200, EXPIRY + 200)]
    );
    // The old eta no longer executes.
    at(&mut ctx, ETA + 100);
    refused(&mut ctx, ADMIN, &execute(), E_X_EARLY);
}

/// Q29 (v0.4): a REFUSED re-proposal changes nothing — the pending withdrawal stays exactly as it
/// was and no event is published (`refused` checks all of it).
#[test]
fn a_refused_proposal_leaves_the_pending_withdrawal_alone() {
    let mut ctx = ctx_proposed(10 * USDC);
    at(&mut ctx, T0 + 100);
    refused(&mut ctx, ADMIN, &propose(FUND + 1), E_P_EXCEEDS);
    refused(&mut ctx, ADMIN, &propose(0), E_P_ZERO);
    refused(&mut ctx, STRANGER, &propose(1), E_NOT_ADMIN);
    assert_eq!(pending_view(&mut ctx), (10 * USDC, ETA, EXPIRY));
}

/// An expired proposal nobody touched is still returned by the getter, and the next proposal
/// emits its `Cancelled` first (Q29); it can be cancelled too.
#[test]
fn an_expired_proposal_lingers_until_replaced_or_cancelled() {
    let mut ctx = ctx_proposed(10 * USDC);
    at(&mut ctx, EXPIRY + 1_000);
    assert_eq!(pending_view(&mut ctx), (10 * USDC, ETA, EXPIRY), "still reported");
    refused(&mut ctx, ADMIN, &execute(), E_X_EXPIRED);
    let (_, logs) = ok(&mut ctx, ADMIN, &propose(5 * USDC));
    let eta = EXPIRY + 1_000 + ADMIN_DELAY_SECS;
    let expiry = eta + ADMIN_DELAY_EXPIRY_SECS;
    assert_eq!(evs(&logs), [Ev::Cancelled(10 * USDC, ADMIN), Ev::Proposed(5 * USDC, eta, expiry)]);
    // Expired again, and cancelled this time.
    at(&mut ctx, eta + ADMIN_DELAY_EXPIRY_SECS + 1);
    let (_, logs) = ok(&mut ctx, GUARDIAN, &cancel());
    assert_eq!(evs(&logs), [Ev::Cancelled(5 * USDC, GUARDIAN)]);
    assert_eq!(pending_view(&mut ctx), (0, 0, 0));
}

/// The clock saturates (T2): a proposal near `u64::MAX` never matures and never wraps.
#[test]
fn the_proposal_clock_saturates() {
    let mut ctx = ctx();
    at(&mut ctx, u64::MAX - 10);
    let (_, logs) = ok(&mut ctx, ADMIN, &propose(USDC));
    assert_eq!(evs(&logs), [Ev::Proposed(USDC, u64::MAX, u64::MAX)]);
    refused(&mut ctx, ADMIN, &execute(), E_X_EARLY);
    at(&mut ctx, u64::MAX);
    ok(&mut ctx, ADMIN, &execute());
}

// ── cancelInsuranceFundWithdrawal ──────────────────────────────────────────────────────────────

/// The guardian, or the admin, cancels a pending withdrawal: cleared, one `Cancelled(amount, by)`.
#[test]
fn the_guardian_or_the_admin_cancels_a_pending_withdrawal() {
    for by in [GUARDIAN, ADMIN] {
        let mut ctx = ctx_proposed(10 * USDC);
        let (_, logs) = ok(&mut ctx, by, &cancel());
        assert_eq!(evs(&logs), [Ev::Cancelled(10 * USDC, by)]);
        assert_eq!(pending(&mut ctx), None);
        at(&mut ctx, ETA);
        refused(&mut ctx, ADMIN, &execute(), E_X_NONE);
        assert_eq!(fund(&mut ctx), i128::from(FUND));
    }
}

/// A stranger — or the zero caller, with the guardian set or revoked — cannot cancel; with no
/// admin nobody can.
#[test]
fn a_stranger_cannot_cancel() {
    let mut ctx = ctx_proposed(10 * USDC);
    for caller in [STRANGER, NEXT_ADMIN, Address::ZERO] {
        refused(&mut ctx, caller, &cancel(), E_NOT_ADMIN_OR_GUARDIAN);
    }
    storage::save_guardian(&mut ctx, Address::ZERO).unwrap();
    for caller in [GUARDIAN, Address::ZERO] {
        refused(&mut ctx, caller, &cancel(), E_NOT_ADMIN_OR_GUARDIAN);
    }
    let mut ctx = bare_ctx();
    refused(&mut ctx, ADMIN, &cancel(), E_NO_ADMIN);
}

/// Q29: with nothing pending a cancel is a success that writes and logs nothing — the admin and
/// the guardian may both press it.
#[test]
fn an_empty_cancel_is_a_silent_success() {
    let mut ctx = ctx_proposed(10 * USDC);
    ok(&mut ctx, GUARDIAN, &cancel());
    for by in [ADMIN, GUARDIAN] {
        let writes = JournalTr::perp_write_count(ctx.journal_ref());
        let (_, logs) = ok(&mut ctx, by, &cancel());
        assert!(logs.is_empty());
        assert_eq!(JournalTr::perp_write_count(ctx.journal_ref()), writes, "an empty cancel wrote");
    }
}

// ── executeInsuranceFundWithdrawal ─────────────────────────────────────────────────────────────

/// The 72-hour edge to the second: eta − 1 refused, eta accepted. The execution moves the amount
/// from the fund to the admin's wallet, clears the proposal, and publishes in Q30's order:
/// `InsuranceFundChanged(−amount, newBalance)` FIRST, `InsuranceFundWithdrawalExecuted(admin,
/// amount)`, then the admin's `AccountBalanceChanged` (reason 7, `INSURANCE_CLEAR`).
#[test]
fn the_withdrawal_executes_at_exactly_72_hours() {
    let mut ctx = ctx_proposed(30 * USDC);
    at(&mut ctx, ETA - 1);
    refused(&mut ctx, ADMIN, &execute(), E_X_EARLY);
    at(&mut ctx, ETA);
    let (out, logs) = ok(&mut ctx, ADMIN, &execute());
    assert!(out.bytes.is_empty());
    assert_eq!(out.gas_used, 40_000);
    assert_eq!(
        evs(&logs),
        [
            Ev::Fund(-30 * USDC as i64, i128::from(FUND - 30 * USDC)),
            Ev::Executed(ADMIN, 30 * USDC),
            Ev::Balance(ADMIN, 7),
        ]
    );
    assert_eq!(fund(&mut ctx), i128::from(FUND - 30 * USDC));
    assert_eq!(wallet(&mut ctx, ADMIN), i128::from(WALLET - FUND + 30 * USDC));
    assert_eq!(pending(&mut ctx), None);
    assert_eq!(pending_view(&mut ctx), (0, 0, 0));
    refused(&mut ctx, ADMIN, &execute(), E_X_NONE);
}

/// Q27: a matured withdrawal stays executable for 7 days, inclusive — eta + 7 d accepted, one
/// second later refused (and the proposal kept).
#[test]
fn the_withdrawal_expires_seven_days_after_maturing() {
    let mut ctx = ctx_proposed(USDC);
    at(&mut ctx, EXPIRY);
    ok(&mut ctx, ADMIN, &execute());
    let mut ctx = ctx_proposed(USDC);
    at(&mut ctx, EXPIRY + 1);
    refused(&mut ctx, ADMIN, &execute(), E_X_EXPIRED);
    assert_eq!(pending_view(&mut ctx), (USDC, ETA, EXPIRY));
}

/// The execution's refusals, in the spec's order (§12.2), each write-free with the proposal KEPT
/// (B-6): the gate (Q26: the admin only — not the guardian), none pending, too early, expired, the
/// fund now short, the admin wallet's ceiling.
#[test]
fn an_execution_refuses_in_the_spec_order() {
    let mut bare = bare_ctx();
    refused(&mut bare, ADMIN, &execute(), E_NO_ADMIN);
    refused(&mut bare, Address::ZERO, &execute(), E_NO_ADMIN);

    let mut ctx = ctx();
    for caller in [GUARDIAN, STRANGER, Address::ZERO] {
        refused(&mut ctx, caller, &execute(), E_NOT_ADMIN);
    }
    refused(&mut ctx, ADMIN, &execute(), E_X_NONE);
    ok(&mut ctx, ADMIN, &propose(60 * USDC));
    for caller in [GUARDIAN, STRANGER] {
        refused(&mut ctx, caller, &execute(), E_NOT_ADMIN);
    }
    refused(&mut ctx, ADMIN, &execute(), E_X_EARLY);
    at(&mut ctx, EXPIRY + 1);
    refused(&mut ctx, ADMIN, &execute(), E_X_EXPIRED);
    at(&mut ctx, ETA);
    // The fund absorbed bad debt since the proposal: short by one unit.
    crate::risk::absorb_bad_debt_into_insurance_fund(&mut ctx, 1, 40 * USDC + 1).unwrap();
    refused(&mut ctx, ADMIN, &execute(), E_X_EXCEEDS);
    // …and below zero: the same refusal.
    crate::risk::absorb_bad_debt_into_insurance_fund(&mut ctx, 1, 100 * USDC).unwrap();
    assert!(fund(&mut ctx) < 0);
    refused(&mut ctx, ADMIN, &execute(), E_X_EXCEEDS);
    assert_eq!(pending_view(&mut ctx), (60 * USDC, ETA, EXPIRY), "the proposal is kept");
    // Refilled, it executes.
    ok(&mut ctx, ADMIN, &depositInsuranceFundCall { amount: 200 * USDC }.abi_encode());
    ok(&mut ctx, ADMIN, &execute());
}

/// The admin wallet's credit is validated on a copy BEFORE any write (probe D's rule): a wallet
/// the credit would take past `i64::MAX` refuses `perp wallet: balance overflow`, nothing written,
/// the proposal kept; one unit less fits.
#[test]
fn an_execution_the_admin_wallet_cannot_take_writes_nothing() {
    let mut ctx = ctx_proposed(10 * USDC);
    at(&mut ctx, ETA);
    let brim = i128::from(i64::MAX) - i128::from(10 * USDC);
    storage::mutate_account(&mut ctx, ADMIN, |a| a.perp_wallet_balance = brim + 1).unwrap();
    refused(&mut ctx, ADMIN, &execute(), E_WALLET);
    storage::mutate_account(&mut ctx, ADMIN, |a| a.perp_wallet_balance = brim).unwrap();
    ok(&mut ctx, ADMIN, &execute());
    assert_eq!(wallet(&mut ctx, ADMIN), i128::from(i64::MAX));
}

// ── Q26 / Q31: who is paid, and what an admin handover keeps ──────────────────────────────────

/// Q31: an admin handover (`acceptAdmin`) keeps the pending withdrawal. From then on only the NEW
/// admin executes it — the old one is refused — and the money goes to the new admin's wallet: the
/// admin AT EXECUTION, not the proposer (O16, Q26).
#[test]
fn an_admin_handover_keeps_the_proposal_and_pays_the_new_admin() {
    let mut ctx = ctx_proposed(25 * USDC);
    ok(&mut ctx, ADMIN, &transferAdminCall { newAdmin: NEXT_ADMIN }.abi_encode());
    ok(&mut ctx, NEXT_ADMIN, &acceptAdminCall {}.abi_encode());
    assert_eq!(pending_view(&mut ctx), (25 * USDC, ETA, EXPIRY), "the handover cancels nothing");
    at(&mut ctx, ETA);
    refused(&mut ctx, ADMIN, &execute(), E_NOT_ADMIN);
    let old = wallet(&mut ctx, ADMIN);
    let (_, logs) = ok(&mut ctx, NEXT_ADMIN, &execute());
    assert_eq!(
        evs(&logs),
        [
            Ev::Fund(-25 * USDC as i64, i128::from(FUND - 25 * USDC)),
            Ev::Executed(NEXT_ADMIN, 25 * USDC),
            Ev::Balance(NEXT_ADMIN, 7),
        ]
    );
    assert_eq!(wallet(&mut ctx, NEXT_ADMIN), i128::from(25 * USDC));
    assert_eq!(wallet(&mut ctx, ADMIN), old, "the proposer is not paid");
}

/// Q31: a pending withdrawal and a pending vault change coexist — no shared state; each executes
/// on its own.
#[test]
fn a_pending_withdrawal_and_a_pending_vault_change_coexist() {
    let mut ctx = ctx_proposed(5 * USDC);
    ok(&mut ctx, ADMIN, &proposeVaultChangeCall { newVault: NEW_VAULT }.abi_encode());
    at(&mut ctx, ETA);
    ok(&mut ctx, TEST_VAULT, &crate::interface::IPerpDex::executeVaultChangeCall {}.abi_encode());
    assert_eq!(pending_view(&mut ctx), (5 * USDC, ETA, EXPIRY));
    ok(&mut ctx, ADMIN, &execute());
    assert_eq!(storage::load_vault(&mut ctx).unwrap(), NEW_VAULT);
}

/// Q32: the withdrawal pause and the global halt neither refuse nor cancel any of it — the pause
/// does not touch `pifw`.
#[test]
fn no_pause_or_trading_status_touches_the_withdrawal() {
    let mut ctx = ctx();
    ok(&mut ctx, GUARDIAN, &setWithdrawalsPausedCall { paused: true }.abi_encode());
    ok(&mut ctx, GUARDIAN, &setGlobalStatusCall { status: 2 }.abi_encode());
    ok(&mut ctx, ADMIN, &propose(5 * USDC));
    ok(&mut ctx, ADMIN, &setWithdrawalsPausedCall { paused: false }.abi_encode());
    ok(&mut ctx, ADMIN, &setWithdrawalsPausedCall { paused: true }.abi_encode());
    assert_eq!(pending_view(&mut ctx), (5 * USDC, ETA, EXPIRY), "pausing cancels nothing here");
    at(&mut ctx, ETA);
    ok(&mut ctx, ADMIN, &execute());
    ok(&mut ctx, ADMIN, &propose(5 * USDC));
    ok(&mut ctx, GUARDIAN, &cancel());
}

/// A multisig admin calls from a contract frame (depth 2) with CALL and passes the gate (no new
/// selector is signed); a DELEGATECALL / CALLCODE into the engine is refused before any write.
#[test]
fn a_contract_admin_proposes_and_executes_and_delegatecall_is_refused() {
    let mut ctx = ctx();
    ctx.journal_mut().inner.depth = 2;
    ctx.journal_mut().set_precompile_call_target(Some(STRANGER));
    let refusal = "perpdex: DELEGATECALL and CALLCODE are not allowed";
    refused(&mut ctx, ADMIN, &propose(USDC), refusal);
    ctx.journal_mut().set_precompile_call_target(Some(PERP_DEX_ADDRESS));
    ok(&mut ctx, ADMIN, &propose(USDC));
    at(&mut ctx, ETA);
    ctx.journal_mut().set_precompile_call_target(Some(STRANGER));
    refused(&mut ctx, ADMIN, &execute(), refusal);
    ctx.journal_mut().set_precompile_call_target(Some(PERP_DEX_ADDRESS));
    ok(&mut ctx, ADMIN, &execute());
    ctx.journal_mut().set_precompile_call_target(None);
    ctx.journal_mut().inner.depth = 0;
}

// ── the signed fund under the withdrawal ───────────────────────────────────────────────────────

/// O15: a deposit into a NEGATIVE fund fills the hole first; the proposal is refused while the
/// fund is not positive, and limited to the balance once it is.
#[test]
fn a_negative_fund_refuses_a_proposal_until_refilled() {
    let mut ctx = ctx();
    crate::risk::absorb_bad_debt_into_insurance_fund(&mut ctx, 1, FUND + 50 * USDC).unwrap();
    assert_eq!(fund(&mut ctx), -50 * i128::from(USDC));
    refused(&mut ctx, ADMIN, &propose(1), E_P_NOT_POSITIVE);
    let deposit = depositInsuranceFundCall { amount: 30 * USDC }.abi_encode();
    let (_, logs) = ok(&mut ctx, ADMIN, &deposit);
    let refilled = Ev::Fund(30 * USDC as i64, -20 * i128::from(USDC));
    assert_eq!(evs(&logs), [refilled, Ev::Balance(ADMIN, 7)]);
    refused(&mut ctx, ADMIN, &propose(1), E_P_NOT_POSITIVE);
    ok(&mut ctx, ADMIN, &depositInsuranceFundCall { amount: 25 * USDC }.abi_encode());
    assert_eq!(fund(&mut ctx), 5 * i128::from(USDC));
    refused(&mut ctx, ADMIN, &propose(5 * USDC + 1), E_P_EXCEEDS);
    ok(&mut ctx, ADMIN, &propose(5 * USDC));
}
