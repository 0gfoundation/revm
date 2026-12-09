//! The global withdrawal limit on the NET OUTFLOW (`docs/perpdex-freeze-round-spec.md` D2, §7 "D2
//! 单元", §10 H1 as decided on 2026-12-09), through the call shell on a real revm journal:
//! `setWithdrawalLimit` / `getWithdrawalLimit`, the limit's check in `vaultWithdraw` and the
//! deposits' record in `vaultDeposit` — no limit set means unlimited but recorded; `0` admits
//! nothing, deposits or not; the maximum is "no limit" again and deletes an empty window; the limit
//! is inclusive; the edges to the second (a withdrawal counted in full through hour `+ 24`, a
//! deposit through the base hour `+ 25`); lowering below the window refuses everything and raising
//! admits at once; a refusal writes nothing — a deposit's included; several blocks in one second;
//! the chain's first hours; a bucket newer than the block time; the vault-change exemption (Q18:
//! nothing refused, the window only tightening — deposits unrecorded, a withdrawal recorded only
//! as far as the surplus covers it — so a loop during it, even above the limit, leaves no credit
//! behind, and its end by execution, cancel or expiry resumes the limit at once); the getter's
//! triple; a deposit → withdraw loop and an hour-edge straddle that consume nothing; internal
//! moves and the vault migration recording nothing; the guarantee on random traffic of both kinds
//! with exemptions; and a reverting vault transaction taking either record back with it.

use alloy_sol_types::{SolCall, SolEvent};
use context::{BlockEnv, CfgEnv, Context, ContextTr, Journal, JournalTr, TxEnv};
use database::InMemoryDB;
use primitives::{address, hardfork::SpecId, Address, Log, U256};

use crate::{
    interface::IPerpDex::{
        cancelVaultChangeCall, executeVaultChangeCall, getWithdrawalLimitCall, initVaultCall,
        internalTransferCall, proposeVaultChangeCall, setWithdrawalLimitCall, transferFromPerpCall,
        transferToPerpCall, WithdrawalLimitUpdated,
    },
    run_perp_dex_call, storage,
    tests::test_vault::{
        deploy_test_vault_code, reason, vault_deposit_input, vault_withdraw_input, TEST_VAULT,
        TEST_VAULT_CODE,
    },
    types::{
        withdrawal_hour, WithdrawalBucket, WithdrawalWindow, ADMIN_DELAY_EXPIRY_SECS,
        ADMIN_DELAY_SECS, MAX_PERP_WALLET_BALANCE, WITHDRAWAL_BUCKET_SECS, WITHDRAWAL_UNLIMITED,
    },
    PerpOutput,
};

type TestCtx = Context<BlockEnv, TxEnv, CfgEnv, InMemoryDB, Journal<InMemoryDB>, ()>;

const ADMIN: Address = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
const GUARDIAN: Address = address!("9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a");
const ALICE: Address = address!("1111111111111111111111111111111111111111");
const BOB: Address = address!("2222222222222222222222222222222222222222");
/// The vault a change switches to.
const NEW_VAULT: Address = address!("5afe00000000000000000000000000000000beef");
const GAS: u64 = 1_000_000;
const USDC: u64 = 1_000_000;
const H: u64 = WITHDRAWAL_BUCKET_SECS;
/// The block clock at the start of every test — the first second of an hour.
const T0: u64 = 472_222 * H;
/// When [`ctx`] funds ALICE and BOB: 26 hours before [`T0`], so their deposits have just left the
/// window (the base hour included) when the tests start.
const FUNDED_AT: u64 = T0 - 26 * H;
/// The spec's refusal (Q15), verbatim.
const E_LIMIT: &str = "vaultWithdraw: exceeds the global 24h withdrawal limit, try again later";
const E_NOT_ADMIN: &str = "not authorised: caller is not admin";

/// A chain with the admin and the guardian set, the test vault set through `initVault` (and
/// [`NEW_VAULT`]'s code deployed for a change), ALICE and BOB holding 1_000 USDC of spot each, and
/// NO limit set — funded at block time `funded_at`, the clock left there.
fn ctx_funded_at(funded_at: u64) -> TestCtx {
    let mut ctx: TestCtx = Context::new(InMemoryDB::default(), SpecId::CANCUN);
    ctx.block.timestamp = U256::from(funded_at);
    for a in [crate::PERP_DEX_ADDRESS, ADMIN, GUARDIAN, ALICE, BOB] {
        JournalTr::load_account(ctx.journal_mut(), a).unwrap();
    }
    deploy_test_vault_code(&mut ctx);
    let j = ctx.journal_mut();
    j.load_account(NEW_VAULT).unwrap();
    j.set_code(NEW_VAULT, state::Bytecode::new_raw(TEST_VAULT_CODE.to_vec().into()));
    storage::save_admin(&mut ctx, ADMIN).unwrap();
    storage::save_guardian(&mut ctx, GUARDIAN).unwrap();
    ok(&mut ctx, ADMIN, &initVaultCall { vault: TEST_VAULT }.abi_encode());
    deposit(&mut ctx, ALICE, 1_000 * USDC);
    deposit(&mut ctx, BOB, 1_000 * USDC);
    // Deposits are recorded with no limit set (Q12): they offset the window's withdrawals.
    let h = withdrawal_hour(funded_at);
    assert_eq!(window(&mut ctx).buckets, vec![bucket(h, 0, 2_000 * USDC, 0)]);
    ctx
}

/// [`ctx_funded_at`] [`FUNDED_AT`], the clock then at [`T0`]: the funding deposits are still
/// stored but have left the window, so every test starts from an empty 24 hours.
fn ctx() -> TestCtx {
    let mut ctx = ctx_funded_at(FUNDED_AT);
    at(&mut ctx, T0);
    assert_eq!(view(&mut ctx), (u128::MAX, 0, u128::MAX));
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

/// A call refused with exactly `want`, writing and logging nothing.
fn refused(ctx: &mut TestCtx, caller: Address, input: &[u8], want: &str) {
    let _ = JournalTr::take_logs(ctx.journal_mut());
    let writes = JournalTr::perp_write_count(ctx.journal_ref());
    let sticky = JournalTr::perp_sticky_write_count(ctx.journal_ref());
    let before = blob(ctx);
    let out = call(ctx, caller, input);
    assert!(out.reverted, "expected `{want}`, the call succeeded");
    assert_eq!(reason(&out), want);
    assert_eq!(JournalTr::perp_write_count(ctx.journal_ref()), writes, "[{want}] wrote");
    assert_eq!(JournalTr::perp_sticky_write_count(ctx.journal_ref()), sticky, "[{want}] sticky");
    assert!(JournalTr::take_logs(ctx.journal_mut()).is_empty(), "[{want}] logged");
    assert_eq!(blob(ctx), before, "[{want}] moved the window");
}

/// The raw `wdlm` blob (empty = absent).
fn blob(ctx: &mut TestCtx) -> Vec<u8> {
    storage::load_blob(ctx, perp_core::keys::withdrawal_limit_key()).unwrap()
}

fn window(ctx: &mut TestCtx) -> WithdrawalWindow {
    storage::load_withdrawal_window(ctx).unwrap()
}

fn set_limit(ctx: &mut TestCtx, limit: u128) -> Vec<Log> {
    ok(ctx, ADMIN, &setWithdrawalLimitCall { limit }.abi_encode()).1
}

/// The number of perp writes `f` makes.
fn writes_of(ctx: &mut TestCtx, f: impl FnOnce(&mut TestCtx)) -> u64 {
    let writes = JournalTr::perp_write_count(ctx.journal_ref());
    f(ctx);
    JournalTr::perp_write_count(ctx.journal_ref()) - writes
}

/// `vaultWithdraw` by the current vault; asserts the flat 40_000 (Q20).
fn withdraw(ctx: &mut TestCtx, user: Address, amount: u64) {
    let vault = storage::load_vault(ctx).unwrap();
    let (out, _) = ok(ctx, vault, &vault_withdraw_input(user, amount));
    assert_eq!(out.gas_used, 40_000, "vaultWithdraw keeps its gas (Q20)");
}

/// `vaultDeposit` by the current vault; asserts the flat 40_000 (Q20, §10 H1).
fn deposit(ctx: &mut TestCtx, user: Address, amount: u64) {
    let vault = storage::load_vault(ctx).unwrap();
    let (out, _) = ok(ctx, vault, &vault_deposit_input(user, amount));
    assert_eq!(out.gas_used, 40_000, "vaultDeposit keeps its gas (§10 H1)");
}

fn refuse_withdraw(ctx: &mut TestCtx, user: Address, amount: u64) {
    let vault = storage::load_vault(ctx).unwrap();
    refused(ctx, vault, &vault_withdraw_input(user, amount), E_LIMIT);
}

/// `getWithdrawalLimit`, statically, from the zero address (an `eth_call` without `from`).
fn view(ctx: &mut TestCtx) -> (u128, u128, u128) {
    let input = getWithdrawalLimitCall {}.abi_encode();
    let out = run_perp_dex_call(&input, GAS, Address::ZERO, U256::ZERO, true, ctx).unwrap();
    assert!(!out.reverted, "{}", reason(&out));
    assert_eq!(out.gas_used, 5_000);
    let r = getWithdrawalLimitCall::abi_decode_returns(&out.bytes).unwrap();
    (r.limit, r.usedInWindow, r.remaining)
}

fn bucket(hour: u64, withdrawn: u64, deposited: u64, peak: u64) -> WithdrawalBucket {
    WithdrawalBucket {
        hour,
        withdrawn: u128::from(withdrawn),
        deposited: u128::from(deposited),
        peak: u128::from(peak),
    }
}

fn propose(ctx: &mut TestCtx) {
    ok(ctx, ADMIN, &proposeVaultChangeCall { newVault: NEW_VAULT }.abi_encode());
}

fn cancel(ctx: &mut TestCtx) {
    ok(ctx, GUARDIAN, &cancelVaultChangeCall {}.abi_encode());
}

fn usdc(n: u64) -> u128 {
    u128::from(n * USDC)
}

fn spot(ctx: &mut TestCtx, user: Address) -> U256 {
    storage::load_account(ctx, user).unwrap().usdc_balance.clone().into()
}

// ── No limit set ─────────────────────────────────────────────────────────────────────────────

/// Q12: with no limit ever set every withdrawal passes — and is still RECORDED, so a limit set
/// later judges the real last 24 hours at once. The getter reads "no limit" as `uint128.max`.
#[test]
fn with_no_limit_set_every_withdrawal_passes_and_is_recorded() {
    let mut ctx = ctx();
    withdraw(&mut ctx, ALICE, 300 * USDC);
    withdraw(&mut ctx, BOB, 200 * USDC);
    let h = withdrawal_hour(T0);
    // The record pruned the funding hour, 26 hours back.
    assert_eq!(window(&mut ctx), WithdrawalWindow {
        limit: WITHDRAWAL_UNLIMITED,
        buckets: vec![bucket(h, 500 * USDC, 0, 500 * USDC)],
    });
    assert_eq!(view(&mut ctx), (u128::MAX, usdc(500), u128::MAX));
    // A limit set now sees the 500 already withdrawn.
    set_limit(&mut ctx, usdc(600));
    assert_eq!(view(&mut ctx), (usdc(600), usdc(500), usdc(100)));
    refuse_withdraw(&mut ctx, ALICE, 100 * USDC + 1);
    withdraw(&mut ctx, ALICE, 100 * USDC);
    assert!(!perp_core::keys::is_replay_guard_key(&perp_core::keys::withdrawal_limit_key()));
}

// ── setWithdrawalLimit ───────────────────────────────────────────────────────────────────────

/// Q13: admin only (the guardian too is refused); any value accepted; ALWAYS a write and a
/// `WithdrawalLimitUpdated(previous, new)`, the value unchanged included; the window is NOT
/// cleared; 30_000 gas.
#[test]
fn set_withdrawal_limit_is_admin_only_and_always_writes_and_logs() {
    let mut ctx = ctx();
    let input = |limit| setWithdrawalLimitCall { limit }.abi_encode();
    refused(&mut ctx, ADMIN, &setWithdrawalLimitCall::SELECTOR, "setWithdrawalLimit: invalid calldata");
    for caller in [GUARDIAN, ALICE, TEST_VAULT, Address::ZERO] {
        refused(&mut ctx, caller, &input(5), E_NOT_ADMIN);
    }
    withdraw(&mut ctx, ALICE, 7 * USDC);
    let event = |logs: &[Log]| {
        assert_eq!(logs.len(), 1);
        let e = WithdrawalLimitUpdated::decode_raw_log(logs[0].data.topics(), &logs[0].data.data)
            .unwrap();
        (e.previousLimit, e.newLimit)
    };
    for (limit, previous) in [(usdc(10), u128::MAX), (usdc(10), usdc(10)), (0, usdc(10))] {
        let writes = JournalTr::perp_write_count(ctx.journal_ref());
        let (out, logs) = ok(&mut ctx, ADMIN, &input(limit));
        assert!(out.bytes.is_empty());
        assert_eq!(out.gas_used, 30_000);
        assert_eq!(JournalTr::perp_write_count(ctx.journal_ref()), writes + 1, "one write");
        assert_eq!(event(&logs), (previous, limit));
        assert_eq!(view(&mut ctx).0, limit);
        assert_eq!(view(&mut ctx).1, usdc(7), "the window is not cleared");
    }
    // `0` admits nothing at all; the maximum is "no limit" again.
    refuse_withdraw(&mut ctx, ALICE, 1);
    let logs = set_limit(&mut ctx, u128::MAX);
    assert_eq!(event(&logs), (0, u128::MAX));
    withdraw(&mut ctx, ALICE, 1);
    assert_eq!(view(&mut ctx), (u128::MAX, usdc(7) + 1, u128::MAX));
    // With no admin at all.
    let mut bare: TestCtx = Context::new(InMemoryDB::default(), SpecId::CANCUN);
    JournalTr::load_account(bare.journal_mut(), crate::PERP_DEX_ADDRESS).unwrap();
    refused(&mut bare, ADMIN, &input(5), "not authorised: admin not initialised");
}

/// The default state (no limit, no bucket) is stored as an ABSENT key: setting the maximum with
/// an empty window deletes it; with buckets it keeps them under "no limit"; the setter prunes the
/// buckets that left the window — the funding deposits' among them.
#[test]
fn the_unlimited_empty_window_is_an_absent_key() {
    let mut ctx = ctx();
    assert!(!blob(&mut ctx).is_empty(), "the funding deposits, stored though out of the window");
    set_limit(&mut ctx, usdc(5));
    assert_eq!(window(&mut ctx), WithdrawalWindow { limit: usdc(5), buckets: vec![] });
    set_limit(&mut ctx, u128::MAX);
    assert!(blob(&mut ctx).is_empty(), "no limit and no bucket: the key is deleted");
    withdraw(&mut ctx, ALICE, USDC);
    set_limit(&mut ctx, u128::MAX);
    assert_eq!(window(&mut ctx).buckets, vec![bucket(withdrawal_hour(T0), USDC, 0, USDC)]);
    // 26 hours on, the setter prunes the bucket — and an unlimited empty window is deleted again.
    at(&mut ctx, T0 + 26 * H);
    set_limit(&mut ctx, u128::MAX);
    assert!(blob(&mut ctx).is_empty());
    // A deposit under no limit is recorded: the key is back.
    deposit(&mut ctx, ALICE, USDC);
    assert_eq!(window(&mut ctx).buckets, vec![bucket(withdrawal_hour(T0) + 26, 0, USDC, 0)]);
}

// ── The check in vaultWithdraw ───────────────────────────────────────────────────────────────

/// The limit is inclusive: exactly the limit passes, one unit more is refused — write-free and
/// with the exact text (Q15) — and `remaining` is the headroom.
#[test]
fn exactly_the_limit_passes_and_one_unit_more_is_refused() {
    let mut ctx = ctx();
    set_limit(&mut ctx, usdc(10));
    refuse_withdraw(&mut ctx, ALICE, 10 * USDC + 1);
    withdraw(&mut ctx, ALICE, 4 * USDC);
    assert_eq!(view(&mut ctx), (usdc(10), usdc(4), usdc(6)));
    refuse_withdraw(&mut ctx, BOB, 6 * USDC + 1);
    withdraw(&mut ctx, BOB, 6 * USDC);
    assert_eq!(view(&mut ctx), (usdc(10), usdc(10), 0));
    refuse_withdraw(&mut ctx, ALICE, 1);
    // The refusals moved no balance.
    assert_eq!(spot(&mut ctx, ALICE), U256::from(996 * USDC));
    assert_eq!(spot(&mut ctx, BOB), U256::from(994 * USDC));
}

/// The edge to the second: a withdrawal in hour `h` counts in full at the last second of hour
/// `h + 24` and nothing at the first second of hour `h + 25` — its hour is then the BASE hour, and
/// nothing came after its low; the bucket itself is pruned at hour `h + 26`.
#[test]
fn a_withdrawal_stops_counting_at_the_first_second_of_its_25th_hour() {
    let mut ctx = ctx();
    set_limit(&mut ctx, usdc(10));
    let t = T0 + 1_234;
    at(&mut ctx, t);
    withdraw(&mut ctx, ALICE, 10 * USDC);
    let h = withdrawal_hour(t);
    at(&mut ctx, t + 86_400 - 1);
    refuse_withdraw(&mut ctx, ALICE, 1);
    at(&mut ctx, (h + 25) * H - 1);
    assert_eq!(view(&mut ctx), (usdc(10), usdc(10), 0));
    refuse_withdraw(&mut ctx, ALICE, 1);
    at(&mut ctx, (h + 25) * H);
    assert_eq!(view(&mut ctx), (usdc(10), 0, usdc(10)));
    withdraw(&mut ctx, ALICE, 10 * USDC);
    // The base hour's bucket stays until hour h + 26.
    assert_eq!(window(&mut ctx).buckets, vec![
        bucket(h, 10 * USDC, 0, 10 * USDC),
        bucket(h + 25, 10 * USDC, 0, 10 * USDC)
    ]);
    at(&mut ctx, (h + 26) * H);
    deposit(&mut ctx, BOB, USDC);
    assert_eq!(window(&mut ctx).buckets, vec![
        bucket(h + 25, 10 * USDC, 0, 10 * USDC),
        bucket(h + 26, 0, USDC, 0)
    ]);
}

/// A deposit's credit lasts an hour longer than a withdrawal's: in its hour's turn as the BASE
/// hour (`+ 25`) it still counts, having come after that hour's low; it is gone at the first second
/// of hour `+ 26`. So a deposit made three hours before the withdrawal it offsets leaves two hours
/// before it, and for those two hours the window holds the whole withdrawal again.
#[test]
fn a_deposit_counts_through_its_base_hour() {
    let mut ctx = ctx();
    set_limit(&mut ctx, usdc(10));
    let t = T0 + 1_234;
    let h = withdrawal_hour(t);
    at(&mut ctx, t);
    deposit(&mut ctx, ALICE, 4 * USDC);
    assert_eq!(view(&mut ctx), (usdc(10), 0, usdc(10)), "no credit beyond the limit");
    at(&mut ctx, t + 3 * H);
    // The credit lets the full limit out; the net is 6.
    withdraw(&mut ctx, BOB, 10 * USDC);
    assert_eq!(view(&mut ctx), (usdc(10), usdc(6), usdc(4)));
    assert_eq!(window(&mut ctx).buckets, vec![
        bucket(h, 0, 4 * USDC, 0),
        bucket(h + 3, 10 * USDC, 0, 10 * USDC)
    ]);
    at(&mut ctx, (h + 25) * H);
    assert_eq!(view(&mut ctx), (usdc(10), usdc(6), usdc(4)), "the base hour: still counts");
    at(&mut ctx, (h + 26) * H - 1);
    assert_eq!(view(&mut ctx), (usdc(10), usdc(6), usdc(4)));
    at(&mut ctx, (h + 26) * H);
    assert_eq!(view(&mut ctx), (usdc(10), usdc(10), 0), "the deposit left; the withdrawal stays");
    refuse_withdraw(&mut ctx, BOB, 1);
    at(&mut ctx, (h + 28) * H);
    assert_eq!(view(&mut ctx), (usdc(10), 0, usdc(10)));
    withdraw(&mut ctx, BOB, 10 * USDC);
}

/// **An hour-edge straddle consumes nothing** (spec §6.4): ALICE moves the whole limit in at
/// `hh:59:59` and out at `(hh+1):00:00`, every hour for two days. Measured from one instant — the
/// oldest hour's opening — the window would hold the limit at every moment but the last second of
/// each hour, and BOB could never withdraw; measured from the oldest hour's low it holds nothing,
/// and BOB takes the whole limit out at any moment.
#[test]
fn an_hour_edge_straddle_consumes_nothing() {
    let mut ctx = ctx();
    set_limit(&mut ctx, usdc(100));
    let h0 = withdrawal_hour(T0);
    for k in 0..48 {
        at(&mut ctx, (h0 + k + 1) * H - 1);
        deposit(&mut ctx, ALICE, 100 * USDC);
        at(&mut ctx, (h0 + k + 1) * H);
        withdraw(&mut ctx, ALICE, 100 * USDC);
        JournalTr::commit_tx(ctx.journal_mut());
        for s in [1, 600, 1_800, 3_598] {
            at(&mut ctx, (h0 + k + 1) * H + s);
            assert_eq!(view(&mut ctx), (usdc(100), 0, usdc(100)), "hour {k} + {s}s");
        }
    }
    withdraw(&mut ctx, BOB, 100 * USDC);
    refuse_withdraw(&mut ctx, BOB, 1);
    assert_eq!(spot(&mut ctx, ALICE), U256::from(1_000 * USDC), "the straddles moved nothing");
}

/// F5 "调高、调低都立即生效": lowering the limit below what the window holds refuses every
/// withdrawal at once (until old hours roll out); raising it admits at once.
#[test]
fn lowering_below_the_window_refuses_everything_and_raising_admits_at_once() {
    let mut ctx = ctx();
    withdraw(&mut ctx, ALICE, 50 * USDC);
    set_limit(&mut ctx, usdc(40));
    assert_eq!(view(&mut ctx), (usdc(40), usdc(50), 0));
    refuse_withdraw(&mut ctx, ALICE, 1);
    refuse_withdraw(&mut ctx, BOB, 1);
    set_limit(&mut ctx, usdc(51));
    withdraw(&mut ctx, BOB, USDC);
    refuse_withdraw(&mut ctx, BOB, 1);
    // An hour later the window still holds both; 25 hours after the first, their hour is the base
    // hour and counts nothing.
    at(&mut ctx, T0 + H);
    refuse_withdraw(&mut ctx, BOB, 1);
    at(&mut ctx, T0 + 25 * H);
    withdraw(&mut ctx, BOB, 51 * USDC);
}

/// Several blocks in one second, and several withdrawals and deposits in one hour, share one
/// bucket.
#[test]
fn records_in_one_second_and_one_hour_share_a_bucket() {
    let mut ctx = ctx();
    set_limit(&mut ctx, usdc(100));
    for _ in 0..3 {
        withdraw(&mut ctx, ALICE, USDC);
        JournalTr::commit_tx(ctx.journal_mut());
    }
    deposit(&mut ctx, BOB, USDC);
    at(&mut ctx, T0 + H - 1);
    withdraw(&mut ctx, BOB, 2 * USDC);
    let h = withdrawal_hour(T0);
    // The running net outflow went 1, 2, 3, 2, 4: the peak is 4.
    assert_eq!(window(&mut ctx).buckets, vec![bucket(h, 5 * USDC, USDC, 4 * USDC)]);
    at(&mut ctx, T0 + H);
    withdraw(&mut ctx, BOB, USDC);
    assert_eq!(window(&mut ctx).buckets, vec![
        bucket(h, 5 * USDC, USDC, 4 * USDC),
        bucket(h + 1, USDC, 0, USDC)
    ]);
    assert_eq!(view(&mut ctx), (usdc(100), usdc(5), usdc(95)));
}

/// The chain's first hours: the window start saturates at hour 0 (no underflow) and there is no
/// base hour before hour 25 — hour 0's deposits count in full through hour 24, still in hour 25
/// (hour 0 is then the base hour, and they came after its low), and leave at hour 26, while the
/// withdrawals they offset (hour 5) count in full through hour 29: for those four hours the window
/// holds them alone, above the limit.
#[test]
fn the_chain_start_saturates_the_window() {
    let mut ctx = ctx_funded_at(0);
    at(&mut ctx, 5 * H);
    set_limit(&mut ctx, usdc(1_000));
    withdraw(&mut ctx, ALICE, 1_000 * USDC);
    withdraw(&mut ctx, BOB, 1_000 * USDC);
    assert_eq!(view(&mut ctx), (usdc(1_000), 0, usdc(1_000)), "offset by hour 0's deposits");
    assert_eq!(window(&mut ctx).buckets, vec![
        bucket(0, 0, 2_000 * USDC, 0),
        bucket(5, 2_000 * USDC, 0, 2_000 * USDC)
    ]);
    at(&mut ctx, 24 * H + H - 1);
    assert_eq!(view(&mut ctx), (usdc(1_000), 0, usdc(1_000)), "hour 24 counts hour 0 in full");
    at(&mut ctx, 25 * H);
    assert_eq!(view(&mut ctx), (usdc(1_000), 0, usdc(1_000)), "hour 25: hour 0 is the base hour");
    at(&mut ctx, 26 * H);
    assert_eq!(view(&mut ctx), (usdc(1_000), usdc(2_000), 0), "hour 26 drops hour 0");
    deposit(&mut ctx, ALICE, 3 * USDC);
    refuse_withdraw(&mut ctx, ALICE, 3 * USDC);
    at(&mut ctx, 30 * H);
    assert_eq!(view(&mut ctx), (usdc(1_000), 0, usdc(1_000)), "hour 30: hour 5 is the base hour");
    withdraw(&mut ctx, ALICE, 3 * USDC);
}

/// A bucket NEWER than the block time (an `eth_call` at an older block time sees one; a write
/// path cannot, by the chain's non-decreasing block time — planted here): the getter counts its
/// withdrawals but not its deposits (stricter both ways), and a record at the older time goes
/// into its OWN hour, inserted before it, so the buckets stay ascending.
#[test]
fn a_bucket_newer_than_the_block_time_counts_its_withdrawals_and_records_go_to_their_own_hour() {
    let mut ctx = ctx();
    let h = withdrawal_hour(T0);
    let planted = WithdrawalWindow {
        limit: usdc(10),
        buckets: vec![bucket(h + 3, 4 * USDC, 3 * USDC, 4 * USDC)],
    };
    storage::save_withdrawal_window(&mut ctx, &planted).unwrap();
    assert_eq!(view(&mut ctx), (usdc(10), usdc(4), usdc(6)));
    refuse_withdraw(&mut ctx, ALICE, 6 * USDC + 1);
    withdraw(&mut ctx, ALICE, 6 * USDC);
    deposit(&mut ctx, BOB, USDC);
    assert_eq!(
        window(&mut ctx).buckets,
        vec![bucket(h, 6 * USDC, USDC, 6 * USDC), bucket(h + 3, 4 * USDC, 3 * USDC, 4 * USDC)]
    );
    assert_eq!(view(&mut ctx), (usdc(10), usdc(9), usdc(1)));
}

// ── Deposits (spec §10 H1: the net outflow) ──────────────────────────────────────────────────

/// A deposit is recorded, limit or none — one write more than the ledger's — at the vault's flat
/// 40_000; it frees room right away, never past the limit, and a limit of `0` still admits
/// nothing however much came in (Q12).
#[test]
fn a_deposit_is_recorded_and_frees_room_up_to_the_limit() {
    let mut ctx = ctx();
    let h = withdrawal_hour(T0);
    let (w, d) = (
        writes_of(&mut ctx, |ctx| withdraw(ctx, ALICE, 10 * USDC)),
        writes_of(&mut ctx, |ctx| deposit(ctx, ALICE, 4 * USDC)),
    );
    assert_eq!((w, d), (2, 2), "the ledger and the window, each");
    assert_eq!(window(&mut ctx).buckets, vec![bucket(h, 10 * USDC, 4 * USDC, 10 * USDC)]);
    assert_eq!(view(&mut ctx), (u128::MAX, usdc(6), u128::MAX));
    set_limit(&mut ctx, usdc(10));
    assert_eq!(view(&mut ctx), (usdc(10), usdc(6), usdc(4)));
    refuse_withdraw(&mut ctx, BOB, 4 * USDC + 1);
    deposit(&mut ctx, BOB, 100 * USDC);
    // 94 of surplus, but the headroom stops at the limit: one withdrawal is at most 10 …
    assert_eq!(view(&mut ctx), (usdc(10), 0, usdc(10)));
    refuse_withdraw(&mut ctx, BOB, 10 * USDC + 1);
    // … while the surplus keeps offsetting: 104 more leave before the window is full.
    for _ in 0..10 {
        withdraw(&mut ctx, BOB, 10 * USDC);
    }
    assert_eq!(view(&mut ctx), (usdc(10), usdc(6), usdc(4)));
    withdraw(&mut ctx, BOB, 4 * USDC);
    assert_eq!(view(&mut ctx), (usdc(10), usdc(10), 0));
    refuse_withdraw(&mut ctx, ALICE, 1);
    // A limit of 0: nothing, whatever is deposited.
    set_limit(&mut ctx, 0);
    deposit(&mut ctx, ALICE, 500 * USDC);
    assert_eq!(view(&mut ctx), (0, 0, 0));
    refuse_withdraw(&mut ctx, ALICE, 1);
}

/// **The deposit → withdraw loop consumes NOTHING** (spec §10 H1, the reason for the net reading):
/// under the gross reading an account with capital `C` filled the window in `L / C` loops and kept
/// everyone out. Now each loop's deposit and withdrawal share an hour and leave the window together,
/// so `usedInWindow` never moves — not in the hour, not 24 hours on, not at the edges — and BOB
/// takes the whole limit out. The other order (withdraw, then pay it back) frees its room too.
#[test]
fn a_deposit_withdraw_loop_never_consumes_the_limit() {
    let mut ctx = ctx();
    set_limit(&mut ctx, usdc(100));
    let t = T0 + 600;
    at(&mut ctx, t);
    for _ in 0..50 {
        deposit(&mut ctx, ALICE, 40 * USDC);
        withdraw(&mut ctx, ALICE, 40 * USDC);
        withdraw(&mut ctx, ALICE, 25 * USDC);
        deposit(&mut ctx, ALICE, 25 * USDC);
        JournalTr::commit_tx(ctx.journal_mut());
    }
    let h = withdrawal_hour(t);
    // The running net outflow went −40, 0, 25, 0, … : the peak is 25.
    assert_eq!(window(&mut ctx).buckets, vec![bucket(h, 3_250 * USDC, 3_250 * USDC, 25 * USDC)]);
    for now in [t, (h + 1) * H, (h + 24) * H, (h + 25) * H - 1] {
        at(&mut ctx, now);
        assert_eq!(view(&mut ctx), (usdc(100), 0, usdc(100)), "at {now}");
    }
    withdraw(&mut ctx, BOB, 100 * USDC);
    refuse_withdraw(&mut ctx, BOB, 1);
    assert_eq!(spot(&mut ctx, ALICE), U256::from(1_000 * USDC), "the loop moved nothing");
    // In hour h + 25 the loop's hour is the base hour, counted from its low: the withdraw → deposit
    // rounds dipped 25 below its opening, so 25 of credit (the accepted looseness of measuring
    // from the low, spec §6.4) — it never holds anything against anybody.
    at(&mut ctx, (h + 25) * H);
    assert_eq!(view(&mut ctx), (usdc(100), usdc(75), usdc(25)));
}

/// A deposit refused for ANY reason records nothing (`refused` checks the blob, the write count
/// and the logs): the calldata, the caller, a zero amount, an invalid account, the spot cap, and
/// the `uint256` overflow.
#[test]
fn a_refused_deposit_records_nothing() {
    let mut ctx = ctx();
    withdraw(&mut ctx, ALICE, USDC);
    let before = window(&mut ctx);
    let vault = TEST_VAULT;
    let selector = crate::interface::IPerpDex::vaultDepositCall::SELECTOR;
    refused(&mut ctx, vault, &selector, "vaultDeposit: invalid calldata");
    for caller in [ALICE, ADMIN, NEW_VAULT, Address::ZERO] {
        let input = vault_deposit_input(ALICE, USDC);
        refused(&mut ctx, caller, &input, "vaultDeposit: caller is not the current vault");
    }
    refused(&mut ctx, vault, &vault_deposit_input(ALICE, 0u64), "vaultDeposit: amount must be > 0");
    for bad in [Address::ZERO, crate::PERP_DEX_ADDRESS, TEST_VAULT] {
        refused(&mut ctx, vault, &vault_deposit_input(bad, USDC), "vaultDeposit: invalid account");
    }
    // ALICE holds 999: the cap leaves `headroom`, one unit more is refused.
    let headroom = MAX_PERP_WALLET_BALANCE - 999 * USDC;
    let cap = "vaultDeposit: total balance would exceed i64::MAX";
    refused(&mut ctx, vault, &vault_deposit_input(ALICE, headroom + 1), cap);
    let overflow = "arithmetic overflow (vaultDeposit: spot balance)";
    refused(&mut ctx, vault, &vault_deposit_input(ALICE, U256::MAX), overflow);
    assert_eq!(window(&mut ctx), before);
    // At the cap exactly, it passes — and is recorded.
    deposit(&mut ctx, ALICE, headroom);
    assert_eq!(window(&mut ctx).buckets, vec![bucket(withdrawal_hour(T0), USDC, headroom, USDC)]);
}

/// Q17: only `vaultWithdraw` and `vaultDeposit` touch the window. The internal moves —
/// `transferToPerp`, `transferFromPerp`, `internalTransfer` — keep the money inside the exchange,
/// and the vault migration moves the tokens vault to vault: none of them records anything.
#[test]
fn internal_moves_and_the_vault_migration_record_nothing() {
    let mut ctx = ctx();
    set_limit(&mut ctx, usdc(10));
    withdraw(&mut ctx, ALICE, 3 * USDC);
    deposit(&mut ctx, BOB, 2 * USDC);
    let before = blob(&mut ctx);
    ok(&mut ctx, ALICE, &transferToPerpCall { amount: 100 * USDC }.abi_encode());
    ok(&mut ctx, ALICE, &transferFromPerpCall { amount: 40 * USDC }.abi_encode());
    let transfer = internalTransferCall { to: BOB, fromWallet: 0, toWallet: 0, amount: 7 * USDC };
    ok(&mut ctx, ALICE, &transfer.abi_encode());
    assert_eq!(blob(&mut ctx), before);
    ok(&mut ctx, ADMIN, &proposeVaultChangeCall { newVault: NEW_VAULT }.abi_encode());
    at(&mut ctx, T0 + ADMIN_DELAY_SECS);
    ok(&mut ctx, TEST_VAULT, &executeVaultChangeCall {}.abi_encode());
    assert_eq!(blob(&mut ctx), before, "the migration records nothing");
    assert_eq!(view(&mut ctx), (usdc(10), 0, usdc(10)), "72 hours on, both left");
}

// ── The vault-change exemption (Q18) ─────────────────────────────────────────────────────────

/// While a change is pending and unexpired the limit refuses nothing, and the window only
/// tightens: with no surplus in it, no withdrawal is recorded — within the limit or past it — and
/// no deposit either, so `usedInWindow` never moves (one write fewer each: the ledger's alone).
/// `remaining` reads `uint128.max` while the exemption holds (it reads `pvlt` only when a limit is
/// set).
#[test]
fn a_pending_vault_change_suspends_the_limit_and_the_window_only_tightens() {
    let mut ctx = ctx();
    set_limit(&mut ctx, usdc(10));
    let recorded = writes_of(&mut ctx, |ctx| withdraw(ctx, ALICE, 6 * USDC));
    assert_eq!(recorded, 2, "the ledger and the window");
    refuse_withdraw(&mut ctx, ALICE, 5 * USDC);
    propose(&mut ctx);
    assert_eq!(view(&mut ctx), (usdc(10), usdc(6), u128::MAX));
    let before = blob(&mut ctx);
    // Within the limit, past it, and a deposit: none recorded.
    assert_eq!(writes_of(&mut ctx, |ctx| withdraw(ctx, ALICE, 3 * USDC)), 1);
    assert_eq!(writes_of(&mut ctx, |ctx| withdraw(ctx, ALICE, 500 * USDC)), 1);
    assert_eq!(writes_of(&mut ctx, |ctx| withdraw(ctx, BOB, 900 * USDC)), 1);
    assert_eq!(writes_of(&mut ctx, |ctx| deposit(ctx, BOB, 2 * USDC)), 1);
    assert_eq!(blob(&mut ctx), before, "the window is untouched");
    assert_eq!(view(&mut ctx), (usdc(10), usdc(6), u128::MAX));
    cancel(&mut ctx);
    assert_eq!(view(&mut ctx), (usdc(10), usdc(6), usdc(4)));
}

/// A withdrawal during the exemption USES UP the window's surplus — the credit of deposits made
/// before it — and only the rest goes unrecorded, so `usedInWindow` stays 0 and the credit cannot
/// be spent a second time once the exemption ends: after it, exactly the limit leaves.
#[test]
fn an_exempt_withdrawal_uses_up_the_surplus() {
    let mut ctx = ctx();
    set_limit(&mut ctx, usdc(10));
    let h = withdrawal_hour(T0);
    deposit(&mut ctx, BOB, 30 * USDC);
    propose(&mut ctx);
    withdraw(&mut ctx, ALICE, 25 * USDC);
    assert_eq!(window(&mut ctx).buckets, vec![bucket(h, 25 * USDC, 30 * USDC, 0)]);
    withdraw(&mut ctx, ALICE, 100 * USDC);
    assert_eq!(window(&mut ctx).buckets, vec![bucket(h, 30 * USDC, 30 * USDC, 0)], "the rest: 5");
    assert_eq!(writes_of(&mut ctx, |ctx| withdraw(ctx, ALICE, 7 * USDC)), 1, "no surplus left");
    assert_eq!(view(&mut ctx), (usdc(10), 0, u128::MAX));
    cancel(&mut ctx);
    assert_eq!(view(&mut ctx), (usdc(10), 0, usdc(10)));
    withdraw(&mut ctx, BOB, 10 * USDC);
    refuse_withdraw(&mut ctx, BOB, 1);
}

/// **A deposit → withdraw loop during the exemption leaves no credit behind** (the hole of the
/// first net-outflow version): with a change pending, a thousand loops of 150 under a limit of
/// 100 — each withdrawal above the limit, so let through by the exemption. Had the deposits been
/// recorded and the withdrawals not, the window would hold 150_000 of false credit and, the
/// change cancelled, 150_100 could leave at once. Here the window is exactly as before: `(L, 0,
/// L)`, and only the limit leaves.
#[test]
fn a_loop_during_the_exemption_leaves_no_credit_behind() {
    let mut ctx = ctx();
    set_limit(&mut ctx, usdc(100));
    let before = blob(&mut ctx);
    propose(&mut ctx);
    for _ in 0..1_000 {
        deposit(&mut ctx, ALICE, 150 * USDC);
        withdraw(&mut ctx, ALICE, 150 * USDC);
        JournalTr::commit_tx(ctx.journal_mut());
    }
    assert_eq!(blob(&mut ctx), before);
    cancel(&mut ctx);
    at(&mut ctx, T0 + 600);
    assert_eq!(view(&mut ctx), (usdc(100), 0, usdc(100)));
    withdraw(&mut ctx, BOB, 100 * USDC);
    refuse_withdraw(&mut ctx, BOB, 1);
    refuse_withdraw(&mut ctx, ALICE, 1);
}

/// Nor can a loop during the exemption ERASE the window's net outflow (the hole of recording only
/// the surplus-covered part of an exempt withdrawal but still every deposit): BOB's 1_100 left in
/// hour `h0 + 5` against a 1_000 deposit of hour `h0`; from hour `h0 + 26` the window holds the
/// 1_100 alone. A loop of 1_100 during an exemption then would offset them — and once they rolled
/// out, at hour `h0 + 31`, the loop's deposit would let 1_100 more leave. Here the loop records
/// nothing: the window keeps its 1_100 until hour `h0 + 30` forgives them, and after that only the
/// limit leaves.
#[test]
fn a_loop_during_the_exemption_cannot_erase_the_window() {
    let mut ctx = ctx();
    set_limit(&mut ctx, usdc(100));
    let h0 = withdrawal_hour(T0);
    deposit(&mut ctx, BOB, 1_000 * USDC);
    at(&mut ctx, (h0 + 5) * H);
    for _ in 0..11 {
        withdraw(&mut ctx, BOB, 100 * USDC);
    }
    refuse_withdraw(&mut ctx, BOB, 1);
    at(&mut ctx, (h0 + 26) * H);
    assert_eq!(view(&mut ctx), (usdc(100), usdc(1_100), 0), "the deposit left first");
    propose(&mut ctx);
    let before = blob(&mut ctx);
    deposit(&mut ctx, ALICE, 1_100 * USDC);
    withdraw(&mut ctx, ALICE, 1_100 * USDC);
    assert_eq!(blob(&mut ctx), before, "the loop recorded nothing");
    cancel(&mut ctx);
    assert_eq!(view(&mut ctx), (usdc(100), usdc(1_100), 0));
    refuse_withdraw(&mut ctx, ALICE, 1);
    at(&mut ctx, (h0 + 30) * H);
    assert_eq!(view(&mut ctx), (usdc(100), 0, usdc(100)), "the base hour forgives the 1_100");
    at(&mut ctx, (h0 + 31) * H);
    assert_eq!(view(&mut ctx), (usdc(100), 0, usdc(100)));
    withdraw(&mut ctx, ALICE, 100 * USDC);
    refuse_withdraw(&mut ctx, ALICE, 1);
}

/// The exemption runs from the proposal through `expires_at` inclusive — before maturity too —
/// and ends at `expires_at + 1` with nobody clearing the stale `pvlt`; nothing let through during
/// it was recorded (there was no surplus to use up), so withdrawals resume under the limit at
/// once.
#[test]
fn an_expired_change_ends_the_exemption_and_the_limit_resumes_at_once() {
    let mut ctx = ctx();
    set_limit(&mut ctx, usdc(10));
    propose(&mut ctx);
    let expires = T0 + ADMIN_DELAY_SECS + ADMIN_DELAY_EXPIRY_SECS;
    // Before maturity: exempted.
    withdraw(&mut ctx, ALICE, 50 * USDC);
    at(&mut ctx, expires);
    withdraw(&mut ctx, ALICE, 100 * USDC);
    // One the limit would admit is not recorded either.
    withdraw(&mut ctx, ALICE, 4 * USDC);
    assert_eq!(view(&mut ctx), (usdc(10), 0, u128::MAX), "nothing was recorded");
    at(&mut ctx, expires + 1);
    assert!(storage::load_pending_vault_change(&mut ctx).unwrap().is_some(), "still stored");
    assert_eq!(view(&mut ctx), (usdc(10), 0, usdc(10)));
    refuse_withdraw(&mut ctx, ALICE, 10 * USDC + 1);
    withdraw(&mut ctx, ALICE, 10 * USDC);
    refuse_withdraw(&mut ctx, ALICE, 1);
    // A deposit is recorded again.
    deposit(&mut ctx, BOB, USDC);
    assert_eq!(view(&mut ctx), (usdc(10), usdc(9), usdc(1)));
}

/// A cancel ends the exemption; the withdrawals it let past left no trace, so the limit resumes
/// with the window it had.
#[test]
fn a_cancelled_change_ends_the_exemption_and_the_limit_resumes_at_once() {
    let mut ctx = ctx();
    set_limit(&mut ctx, usdc(10));
    withdraw(&mut ctx, ALICE, 2 * USDC);
    propose(&mut ctx);
    withdraw(&mut ctx, BOB, 700 * USDC);
    cancel(&mut ctx);
    assert_eq!(view(&mut ctx), (usdc(10), usdc(2), usdc(8)));
    refuse_withdraw(&mut ctx, BOB, 8 * USDC + 1);
    withdraw(&mut ctx, BOB, 8 * USDC);
}

/// An execution ends the exemption: the NEW vault's withdrawals run under the same limit and the
/// same window at once (the migration itself is no `vaultWithdraw` and records nothing), and its
/// deposits are recorded the same way.
#[test]
fn an_executed_change_ends_the_exemption_and_the_new_vault_runs_under_the_limit() {
    let mut ctx = ctx();
    set_limit(&mut ctx, usdc(10));
    withdraw(&mut ctx, ALICE, 3 * USDC);
    propose(&mut ctx);
    withdraw(&mut ctx, ALICE, 400 * USDC);
    let eta = T0 + ADMIN_DELAY_SECS;
    at(&mut ctx, eta);
    let before = blob(&mut ctx);
    ok(&mut ctx, TEST_VAULT, &executeVaultChangeCall {}.abi_encode());
    assert_eq!(blob(&mut ctx), before, "the migration records nothing");
    assert_eq!(storage::load_vault(&mut ctx).unwrap(), NEW_VAULT);
    // 72 hours on, the 3 have rolled out; the exempted 400 were never in.
    assert_eq!(view(&mut ctx), (usdc(10), 0, usdc(10)));
    refused(&mut ctx, NEW_VAULT, &vault_withdraw_input(BOB, 10 * USDC + 1), E_LIMIT);
    withdraw(&mut ctx, BOB, 10 * USDC);
    refused(&mut ctx, NEW_VAULT, &vault_withdraw_input(BOB, 1u64), E_LIMIT);
    deposit(&mut ctx, BOB, 3 * USDC);
    withdraw(&mut ctx, BOB, 3 * USDC);
    refused(&mut ctx, NEW_VAULT, &vault_withdraw_input(BOB, 1u64), E_LIMIT);
}

/// With no limit set the getter never reads `pvlt` to answer `remaining`; the exemption still
/// governs what is recorded — nothing here, with no surplus — limit or none.
#[test]
fn the_getter_reports_unlimited_for_no_limit_and_for_the_exemption() {
    let mut ctx = ctx();
    withdraw(&mut ctx, ALICE, 5 * USDC);
    assert_eq!(view(&mut ctx), (u128::MAX, usdc(5), u128::MAX), "no limit: recorded");
    propose(&mut ctx);
    withdraw(&mut ctx, ALICE, USDC);
    assert_eq!(view(&mut ctx), (u128::MAX, usdc(5), u128::MAX), "exempt: unrecorded");
    set_limit(&mut ctx, 0);
    assert_eq!(view(&mut ctx), (0, usdc(5), u128::MAX), "exempt: remaining unlimited");
    withdraw(&mut ctx, ALICE, USDC);
    assert_eq!(view(&mut ctx).1, usdc(5), "exempted under a limit of 0: unrecorded");
    ok(&mut ctx, ADMIN, &cancelVaultChangeCall {}.abi_encode());
    assert_eq!(view(&mut ctx), (0, usdc(5), 0));
}

// ── Atomicity and the guarantee ──────────────────────────────────────────────────────────────

/// Q19: the record is an ordinary write — a vault transaction that reverts AFTER the engine call
/// (its token transfer failed, say) takes the record back with the debit or the credit.
#[test]
fn a_reverting_vault_transaction_takes_the_record_back() {
    let mut ctx = ctx();
    set_limit(&mut ctx, usdc(10));
    withdraw(&mut ctx, ALICE, 4 * USDC);
    JournalTr::commit_tx(ctx.journal_mut());
    let before = blob(&mut ctx);
    let cp = ctx.journal_mut().checkpoint();
    withdraw(&mut ctx, ALICE, 6 * USDC);
    assert_ne!(blob(&mut ctx), before);
    ctx.journal_mut().checkpoint_revert(cp);
    assert_eq!(blob(&mut ctx), before);
    assert_eq!(view(&mut ctx), (usdc(10), usdc(4), usdc(6)));
    // A deposit's record too: the credit it gave is gone with it.
    let cp = ctx.journal_mut().checkpoint();
    deposit(&mut ctx, BOB, 4 * USDC);
    assert_eq!(view(&mut ctx), (usdc(10), 0, usdc(10)));
    ctx.journal_mut().checkpoint_revert(cp);
    assert_eq!(blob(&mut ctx), before);
    assert_eq!(view(&mut ctx), (usdc(10), usdc(4), usdc(6)));
    withdraw(&mut ctx, ALICE, 6 * USDC);
}

/// **The guarantee through the call shell** (spec §6.4), on random traffic of both kinds: block
/// times that never go back (several blocks per second included), random deposits and withdrawals
/// from two accounts, same-hour deposit → withdraw loops, hour-edge straddles, and vault-change
/// exemptions (proposed by the admin, cancelled by the guardian). A model of the window follows
/// the spec's recording rule — outside an exemption every flow, during one no deposit and a
/// withdrawal only as far as the surplus covers it — as `R`, the recorded custody. Then:
/// 1. outside an exemption the engine decides EXACTLY by the rule on that history: admitted iff
///    `max(0, min_b R − R) + x ≤ limit`, `min_b R` the low of `R` over the base hour
///    `b = hour(T) − 25` (its opening included), and `usedInWindow` is `max(0, min_b R − R)`; a
///    refusal is write-free with the exact text; during one nothing is refused, `remaining` reads
///    `uint128.max` and `usedInWindow` never moves;
/// 2. right after an admitted withdrawal the custody plus the exemptions' net outflow is at least
///    its low over hour `b`, minus the limit — nothing done during an exemption loosens the limit
///    afterwards;
/// 3. the withdrawals admitted within the 86_400 seconds up to it total at most the limit plus
///    the deposits recorded since the start of hour `b`;
/// 4. a loop never moves `usedInWindow`.
#[test]
fn the_custody_never_falls_more_than_the_limit_below_the_base_hour_low() {
    let mut ctx = ctx();
    let limit = 60 * USDC;
    set_limit(&mut ctx, u128::from(limit));
    let mut seed = 0x5eed_0f1d_2b3c_4d5e_u64;
    let mut rnd = move |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    /// The low of a time-ordered `(t, value)` history over hour `b`, the value before it
    /// included.
    fn low_over(hist: &[(u64, i128)], b: u64) -> i128 {
        let mut low = i128::MAX;
        for &(s, v) in hist.iter().rev() {
            if s >= (b + 1) * H {
                continue;
            }
            low = low.min(v);
            if s < b * H {
                break;
            }
        }
        low
    }
    // The recorded custody `R` and the custody plus the exemptions' net outflow, each as a
    // time-ordered history (relative: the funding's 2_000 included, recorded at FUNDED_AT); the
    // recorded deposits; the withdrawals the limit admitted.
    let funding = i128::from(2_000 * USDC);
    let (mut r, mut ve) = (funding, funding);
    let mut rec: Vec<(u64, i128)> = vec![(FUNDED_AT, r)];
    let mut hist: Vec<(u64, i128)> = vec![(FUNDED_AT, ve)];
    let mut deps: Vec<(u64, u128)> = Vec::new();
    let mut outs: Vec<(u64, u128)> = Vec::new();
    let (mut exempt, mut expires) = (false, 0u64);
    let (mut t, mut admitted, mut refusals, mut loops, mut straddles, mut exempt_ops) =
        (T0, 0, 0, 0, 0, 0);
    for step in 0..600 {
        t += match rnd(4) {
            0 => 0,
            1 => rnd(H),
            2 => rnd(4 * H),
            _ => rnd(12 * H),
        };
        at(&mut ctx, t);
        // An exemption now and then, for a while: cancelled, or expired (the stale `pvlt` stays,
        // and the next proposal replaces it).
        exempt &= t <= expires;
        if rnd(if exempt { 12 } else { 40 }) == 0 {
            if exempt {
                cancel(&mut ctx);
            } else {
                propose(&mut ctx);
                expires = t + ADMIN_DELAY_SECS + ADMIN_DELAY_EXPIRY_SECS;
            }
            exempt = !exempt;
        }
        let b = withdrawal_hour(t) - 25;
        let used = u128::try_from((low_over(&rec, b) - r).max(0)).unwrap();
        let surplus = u128::try_from((r - low_over(&rec, b)).max(0)).unwrap();
        let (_, used_now, remaining) = view(&mut ctx);
        assert_eq!(used_now, used, "step {step}: usedInWindow against the model");
        if exempt {
            assert_eq!(remaining, u128::MAX, "step {step}");
        }
        let user = if rnd(2) == 0 { ALICE } else { BOB };
        let balance = u64::try_from(spot(&mut ctx, user)).unwrap();
        match rnd(7) {
            0 => {
                let span = if rnd(3) == 0 { 200 * USDC } else { 40 * USDC };
                let d = 1 + rnd(span);
                deposit(&mut ctx, user, d);
                if !exempt {
                    r += i128::from(d);
                    ve += i128::from(d);
                    rec.push((t, r));
                    deps.push((t, u128::from(d)));
                }
                hist.push((t, ve));
            }
            1 if exempt && balance > 0 => {
                // Any withdrawal passes, recorded only as far as the surplus covers it.
                let x = 1 + rnd(balance.min(200 * USDC));
                withdraw(&mut ctx, user, x);
                let covered = u128::from(x).min(surplus);
                if covered > 0 {
                    r -= covered as i128;
                    rec.push((t, r));
                }
                hist.push((t, ve));
                assert_eq!(view(&mut ctx).1, used, "step {step}: the exemption moved the window");
                exempt_ops += 1;
            }
            2 if balance > 0 => {
                // A loop: deposit C, withdraw C — outside an exemption only when the limit would
                // admit C (it may not: the window can hold more than the limit once older deposits
                // have left); during one always, and `usedInWindow` never moves.
                let c = 1 + rnd(if exempt { 300 * USDC } else { 30 * USDC });
                deposit(&mut ctx, user, c);
                if exempt {
                    withdraw(&mut ctx, user, c);
                    let covered = u128::from(c).min(surplus);
                    if covered > 0 {
                        r -= covered as i128;
                        rec.push((t, r));
                    }
                    hist.push((t, ve));
                    assert_eq!(view(&mut ctx).1, used, "step {step}: an exempt loop moved");
                    exempt_ops += 1;
                } else {
                    r += i128::from(c);
                    ve += i128::from(c);
                    rec.push((t, r));
                    hist.push((t, ve));
                    deps.push((t, u128::from(c)));
                    if u128::from(c).max(used) <= u128::from(limit) {
                        withdraw(&mut ctx, user, c);
                        r -= i128::from(c);
                        ve -= i128::from(c);
                        rec.push((t, r));
                        hist.push((t, ve));
                        outs.push((t, u128::from(c)));
                        assert_eq!(view(&mut ctx).1, used, "step {step}: a loop moved the window");
                        loops += 1;
                    }
                }
            }
            3 if !exempt && balance > 0 => {
                // An hour-edge straddle: in at hh:59:59, out at (hh+1):00:00 — when admitted.
                let c = 1 + rnd(limit);
                t = (withdrawal_hour(t) + 1) * H - 1;
                at(&mut ctx, t);
                deposit(&mut ctx, user, c);
                r += i128::from(c);
                ve += i128::from(c);
                rec.push((t, r));
                hist.push((t, ve));
                deps.push((t, u128::from(c)));
                t += 1;
                at(&mut ctx, t);
                let b = withdrawal_hour(t) - 25;
                if u128::try_from((low_over(&rec, b) - r).max(0)).unwrap() + u128::from(c)
                    <= u128::from(limit)
                {
                    withdraw(&mut ctx, user, c);
                    r -= i128::from(c);
                    ve -= i128::from(c);
                    rec.push((t, r));
                    hist.push((t, ve));
                    outs.push((t, u128::from(c)));
                    straddles += 1;
                }
            }
            _ if !exempt && balance > 0 => {
                let x = 1 + rnd(balance.min(40 * USDC));
                let rule = used + u128::from(x) <= u128::from(limit);
                let out = call(&mut ctx, TEST_VAULT, &vault_withdraw_input(user, x));
                let _ = JournalTr::take_logs(ctx.journal_mut());
                assert_eq!(!out.reverted, rule, "step {step}: the engine against the rule");
                if out.reverted {
                    assert_eq!(reason(&out), E_LIMIT, "step {step}");
                    refusals += 1;
                } else {
                    r -= i128::from(x);
                    ve -= i128::from(x);
                    rec.push((t, r));
                    let low = low_over(&hist, b);
                    hist.push((t, ve));
                    outs.push((t, u128::from(x)));
                    admitted += 1;
                    // (2) Against the base hour's low.
                    assert!(
                        ve >= low - i128::from(limit),
                        "step {step}: custody + E {ve} < {low} − {limit}"
                    );
                    // (3) The 86_400 seconds up to it.
                    let out_24h: u128 =
                        outs.iter().filter(|(s, _)| *s + 86_400 > t).map(|(_, v)| v).sum();
                    let dep_b: u128 =
                        deps.iter().filter(|(s, _)| *s >= b * H).map(|(_, v)| v).sum();
                    assert!(out_24h <= u128::from(limit) + dep_b, "step {step}: 24 hours");
                }
            }
            _ => {}
        }
        JournalTr::commit_tx(ctx.journal_mut());
    }
    println!(
        "net-outflow fuzz: {admitted} admitted, {refusals} refused, {loops} loops, \
         {straddles} straddles, {exempt_ops} exempt"
    );
    assert!(
        refusals > 20 && admitted > 60 && loops > 15 && straddles > 15 && exempt_ops > 15,
        "{refusals} refusals, {admitted} admitted, {loops} loops, {straddles} straddles, \
         {exempt_ops} exempt"
    );
}
