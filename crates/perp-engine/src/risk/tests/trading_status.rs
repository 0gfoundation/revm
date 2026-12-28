//! Emergency stop, foundation layer (`docs/perpdex-emergency-stop-spec.md` §2, §3, §6): the
//! guardian role, the three switches and their read — who may flip what, validation, idempotence,
//! events, the composition of the market's own status with the global one, and the storage
//! defaults. The per-operation rules of each status are pinned where those gates live.

use super::*;
use crate::call::selectors_map;
use crate::interface::IPerpDex::{
    getGuardianAddressCall, getMarketCall, getTradingStatusCall, setGlobalStatusCall,
    setGuardianAddressCall, setMarketStatusCall, setOracleAddressCall, setWithdrawalsPausedCall,
    GlobalStatusChanged, GuardianUpdated, MarketStatusChanged, MarketUpdated,
    WithdrawalsPausedChanged,
};
use crate::types::{
    GlobalTradingState, TradingStatus, TRADING_STATUS_HALTED, TRADING_STATUS_NORMAL,
    TRADING_STATUS_REDUCE_ONLY,
};

const GUARDIAN: Address = address!("9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a");
const NOT_ADMIN: &str = "not authorised: caller is not admin";
const NOT_ADMIN_OR_GUARDIAN: &str = "not authorised: caller is not admin or guardian";
const NOT_SWITCH_ROLE: &str = "not authorised: caller is not admin, guardian or market manager";

/// `roles_fixture` (ORACLE, MANAGER) plus GUARDIAN installed through `setGuardianAddress`.
fn fixture() -> TestCtx {
    let mut ctx = roles_fixture();
    JournalTr::load_account(ctx.journal_mut(), GUARDIAN).unwrap();
    let (reverted, reason) = role_call(
        &mut ctx,
        ADMIN,
        &setGuardianAddressCall { guardian: GUARDIAN }.abi_encode(),
    );
    assert!(!reverted, "fixture guardian grant failed: {reason}");
    let _ = JournalTr::take_logs(ctx.journal_mut());
    ctx
}

fn market_status(m: u64, status: u8) -> Vec<u8> {
    setMarketStatusCall { marketId: m, status }.abi_encode()
}

fn global_status(status: u8) -> Vec<u8> {
    setGlobalStatusCall { status }.abi_encode()
}

fn withdrawals_paused(paused: bool) -> Vec<u8> {
    setWithdrawalsPausedCall { paused }.abi_encode()
}

/// `(marketStatus, globalStatus, effectiveStatus, withdrawalsPaused)` through the shell, statically.
fn trading_status(ctx: &mut TestCtx, m: u64) -> (u8, u8, u8, bool) {
    let input = getTradingStatusCall { marketId: m }.abi_encode();
    let out = run_perp_dex_call(&input, ROLE_GAS, ALICE, U256::ZERO, true, ctx).unwrap();
    assert!(!out.reverted, "{}", String::from_utf8_lossy(&out.bytes));
    let r = getTradingStatusCall::abi_decode_returns(&out.bytes).unwrap();
    (r.marketStatus, r.globalStatus, r.effectiveStatus, r.withdrawalsPaused)
}

/// A call that must succeed; returns its logs.
fn ok(ctx: &mut TestCtx, caller: Address, input: &[u8]) -> Vec<primitives::Log> {
    let (reverted, reason) = role_call(ctx, caller, input);
    assert!(!reverted, "unexpected revert: {reason}");
    JournalTr::take_logs(ctx.journal_mut())
}

/// A call that must revert with `reason`, writing and logging nothing.
fn refused(ctx: &mut TestCtx, caller: Address, input: &[u8], reason: &str) {
    let writes = JournalTr::perp_write_count(ctx.journal_mut());
    let (reverted, got) = role_call(ctx, caller, input);
    assert!(reverted, "expected a revert ({reason}) from {caller}");
    assert!(got.contains(reason), "from {caller}: got {got:?}, want {reason:?}");
    assert_eq!(JournalTr::perp_write_count(ctx.journal_mut()), writes, "a refusal wrote");
    assert!(JournalTr::take_logs(ctx.journal_mut()).is_empty(), "a refusal logged");
}

fn decode<E: SolEvent>(logs: &[primitives::Log]) -> Vec<E> {
    logs.iter()
        .filter(|l| l.data.topics().first() == Some(&E::SIGNATURE_HASH))
        .map(|l| E::decode_raw_log(l.data.topics(), &l.data.data).unwrap())
        .collect()
}

/// The ABI file's std-only status constants (what the backend compiles) are the engine's codes.
#[test]
fn the_abi_status_constants_are_the_engine_codes() {
    assert_eq!(crate::interface::TRADING_STATUS_NORMAL, TRADING_STATUS_NORMAL);
    assert_eq!(crate::interface::TRADING_STATUS_REDUCE_ONLY, TRADING_STATUS_REDUCE_ONLY);
    assert_eq!(crate::interface::TRADING_STATUS_HALTED, TRADING_STATUS_HALTED);
}

/// Setters are the `setOracleAddress` tier (30_000, not static); the two reads 5_000, static.
#[test]
fn the_new_selectors_are_tabled_at_their_tier() {
    let t = selectors_map();
    for (name, sel) in [
        ("setGuardianAddress", setGuardianAddressCall::SELECTOR),
        ("setMarketStatus", setMarketStatusCall::SELECTOR),
        ("setGlobalStatus", setGlobalStatusCall::SELECTOR),
        ("setWithdrawalsPaused", setWithdrawalsPausedCall::SELECTOR),
    ] {
        assert_eq!(t[&sel], t[&setOracleAddressCall::SELECTOR], "{name}");
        assert_eq!(t[&sel], (30_000, false), "{name}");
    }
    for (name, sel) in [
        ("getGuardianAddress", getGuardianAddressCall::SELECTOR),
        ("getTradingStatus", getTradingStatusCall::SELECTOR),
    ] {
        assert_eq!(t[&sel], (5_000, true), "{name}");
    }
}

/// Nothing set: no guardian, every status normal, withdrawals open, and no global blob at all. A
/// new market is born normal.
#[test]
fn the_defaults_are_normal_open_and_no_guardian() {
    let mut ctx = roles_fixture();
    assert_eq!(trading_status(&mut ctx, MARKET_ID), (0, 0, 0, false));
    assert_eq!(storage::load_guardian(&mut ctx).unwrap(), Address::ZERO);
    assert_eq!(
        storage::load_global_trading_state(&mut ctx).unwrap(),
        GlobalTradingState::default()
    );
    assert!(storage::load_blob(&mut ctx, storage::keys::global_status_key()).unwrap().is_empty());

    let out = run_perp_dex_call(
        &getGuardianAddressCall {}.abi_encode(),
        ROLE_GAS,
        ALICE,
        U256::ZERO,
        true,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(getGuardianAddressCall::abi_decode_returns(&out.bytes).unwrap(), Address::ZERO);

    ok(&mut ctx, MANAGER, &add_market_call(2, ENTRY_PRICE));
    assert_eq!(storage::load_market(&mut ctx, 2).unwrap().unwrap().status, TRADING_STATUS_NORMAL);
    assert_eq!(trading_status(&mut ctx, 2), (0, 0, 0, false));
}

/// `setGuardianAddress` is the admin's alone; it logs previous → new like `setOracleAddress`, and
/// zero revokes the role at once.
#[test]
fn the_guardian_is_set_by_the_admin_alone_and_zero_revokes_it() {
    let mut ctx = fixture();
    let set = |g: Address| setGuardianAddressCall { guardian: g }.abi_encode();
    for caller in [ALICE, ORACLE, MANAGER, GUARDIAN] {
        refused(&mut ctx, caller, &set(ALICE), NOT_ADMIN);
    }
    let out = run_perp_dex_call(
        &getGuardianAddressCall {}.abi_encode(),
        ROLE_GAS,
        ALICE,
        U256::ZERO,
        true,
        &mut ctx,
    )
    .unwrap();
    assert_eq!(getGuardianAddressCall::abi_decode_returns(&out.bytes).unwrap(), GUARDIAN);

    let logs = ok(&mut ctx, ADMIN, &set(Address::ZERO));
    let ev = decode::<GuardianUpdated>(&logs);
    assert_eq!(ev.len(), 1);
    assert_eq!((ev[0].previousGuardian, ev[0].newGuardian), (GUARDIAN, Address::ZERO));
    // Revoked: the former guardian holds no switch any more.
    refused(&mut ctx, GUARDIAN, &global_status(2), NOT_ADMIN_OR_GUARDIAN);
    refused(&mut ctx, GUARDIAN, &withdrawals_paused(true), NOT_ADMIN_OR_GUARDIAN);
    refused(&mut ctx, GUARDIAN, &market_status(MARKET_ID, 2), NOT_SWITCH_ROLE);
    // A zero guardian is never a match, not even for a zero caller.
    refused(&mut ctx, Address::ZERO, &global_status(2), NOT_ADMIN_OR_GUARDIAN);
}

/// Spec §3: the market switch is the admin's, the guardian's and the market manager's; the global
/// switches are the admin's and the guardian's; nobody else holds any. Each refusal is write-clean;
/// each holder then succeeds.
#[test]
fn who_may_flip_which_switch() {
    let mut ctx = fixture();
    refused(&mut ctx, ALICE, &market_status(MARKET_ID, 2), NOT_SWITCH_ROLE);
    refused(&mut ctx, ORACLE, &market_status(MARKET_ID, 2), NOT_SWITCH_ROLE);
    for input in [global_status(2), withdrawals_paused(true)] {
        for caller in [ALICE, ORACLE, MANAGER] {
            refused(&mut ctx, caller, &input, NOT_ADMIN_OR_GUARDIAN);
        }
    }
    assert_eq!(trading_status(&mut ctx, MARKET_ID), (0, 0, 0, false));

    // Every holder, each moving the switch (so each call writes and logs).
    for (caller, status) in [(MANAGER, 1), (GUARDIAN, 2), (ADMIN, 0)] {
        let logs = ok(&mut ctx, caller, &market_status(MARKET_ID, status));
        let ev = decode::<MarketStatusChanged>(&logs);
        assert_eq!(ev.len(), 1, "{caller}");
        assert_eq!((ev[0].newStatus, ev[0].by), (status, caller));
    }
    for (caller, status) in [(GUARDIAN, 2), (ADMIN, 0)] {
        let logs = ok(&mut ctx, caller, &global_status(status));
        let ev = decode::<GlobalStatusChanged>(&logs);
        assert_eq!((ev.len(), ev[0].newStatus, ev[0].by), (1, status, caller));
    }
    for (caller, paused) in [(GUARDIAN, true), (ADMIN, false)] {
        let logs = ok(&mut ctx, caller, &withdrawals_paused(paused));
        let ev = decode::<WithdrawalsPausedChanged>(&logs);
        assert_eq!((ev.len(), ev[0].paused, ev[0].by), (1, paused, caller));
    }
}

/// D3: the guardian holds the emergency switches and NOTHING else of the admin's — beyond
/// cancelling a pending vault change (custody spec O11): it can neither propose one nor nominate an
/// admin.
#[test]
fn the_guardian_holds_no_other_admin_selector() {
    use crate::interface::IPerpDex::{
        depositInsuranceFundCall, proposeVaultChangeCall, setMarketManagerAddressCall,
        transferAdminCall, updateIndexPricesCall,
    };
    let mut ctx = fixture();
    let world = role_world(&mut ctx);
    for (name, input, reason) in [
        ("updateIndexPrice", push_index_input(), "caller is not oracle"),
        (
            "updateIndexPrices",
            updateIndexPricesCall {
                marketIds: vec![MARKET_ID],
                indexPrices: vec![ENTRY_PRICE + 100],
                timestamp: 31,
            }
            .abi_encode(),
            "caller is not oracle",
        ),
        ("addMarket", add_market_call(2, ENTRY_PRICE), "caller is not admin or market manager"),
        ("updateMarket", update_market_input(), "caller is not admin or market manager"),
        (
            "depositInsuranceFund",
            depositInsuranceFundCall { amount: 1_000_000 }.abi_encode(),
            NOT_ADMIN,
        ),
        ("setOracleAddress", setOracleAddressCall { oracle: GUARDIAN }.abi_encode(), NOT_ADMIN),
        (
            "setMarketManagerAddress",
            setMarketManagerAddressCall { manager: GUARDIAN }.abi_encode(),
            NOT_ADMIN,
        ),
        (
            "proposeVaultChange",
            proposeVaultChangeCall { newVault: GUARDIAN }.abi_encode(),
            NOT_ADMIN,
        ),
        (
            "transferAdmin",
            transferAdminCall { newAdmin: GUARDIAN }.abi_encode(),
            "transferAdmin: caller is not admin",
        ),
    ] {
        let (reverted, got) = role_call(&mut ctx, GUARDIAN, &input);
        assert!(reverted && got.contains(reason), "{name}: got {got:?}");
        assert_eq!(role_world(&mut ctx), world, "{name} moved state");
    }
}

/// Unknown market, a status code above 2, bad calldata: refused before any write, from a holder.
#[test]
fn bad_arguments_are_refused_write_clean() {
    let mut ctx = fixture();
    refused(&mut ctx, ADMIN, &market_status(77, 2), "setMarketStatus: unknown market");
    for bad in [3u8, 4, 255] {
        refused(&mut ctx, ADMIN, &market_status(MARKET_ID, bad), "setMarketStatus: invalid status");
        refused(&mut ctx, GUARDIAN, &global_status(bad), "setGlobalStatus: invalid status");
    }
    let input = getTradingStatusCall { marketId: 77 }.abi_encode();
    let out = run_perp_dex_call(&input, ROLE_GAS, ALICE, U256::ZERO, true, &mut ctx).unwrap();
    assert!(out.reverted);
    assert!(String::from_utf8_lossy(&out.bytes).contains("getTradingStatus: unknown market"));
    for (sel, name) in [
        (setMarketStatusCall::SELECTOR, "setMarketStatus"),
        (setGlobalStatusCall::SELECTOR, "setGlobalStatus"),
        (setWithdrawalsPausedCall::SELECTOR, "setWithdrawalsPaused"),
        (setGuardianAddressCall::SELECTOR, "setGuardianAddress"),
    ] {
        refused(&mut ctx, ADMIN, &sel, &format!("{name}: invalid calldata"));
    }
    assert_eq!(trading_status(&mut ctx, MARKET_ID), (0, 0, 0, false));
}

/// Spec §2: setting the value already stored succeeds and writes and logs NOTHING — a second
/// press in an emergency never reverts. A real change writes once and logs previous → new.
#[test]
fn every_switch_is_idempotent_and_logs_only_a_change() {
    let mut ctx = fixture();
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("setMarketStatus", market_status(MARKET_ID, 2)),
        ("setGlobalStatus", global_status(1)),
        ("setWithdrawalsPaused", withdrawals_paused(true)),
    ];
    for (name, input) in &cases {
        let writes = JournalTr::perp_write_count(ctx.journal_mut());
        let logs = ok(&mut ctx, GUARDIAN, input);
        assert_eq!(logs.len(), 1, "{name}: one event on a change");
        assert!(JournalTr::perp_write_count(ctx.journal_mut()) > writes, "{name}: wrote");
        for _ in 0..2 {
            let writes = JournalTr::perp_write_count(ctx.journal_mut());
            let logs = ok(&mut ctx, ADMIN, input);
            assert!(logs.is_empty(), "{name}: the same value again logs nothing");
            assert_eq!(
                JournalTr::perp_write_count(ctx.journal_mut()),
                writes,
                "{name}: the same value again writes nothing"
            );
        }
    }
    let m = decode::<MarketStatusChanged>(&ok(&mut ctx, ADMIN, &market_status(MARKET_ID, 0)));
    assert_eq!(
        (m[0].marketId, m[0].previousStatus, m[0].newStatus, m[0].by),
        (MARKET_ID, 2, 0, ADMIN)
    );
    let g = decode::<GlobalStatusChanged>(&ok(&mut ctx, ADMIN, &global_status(0)));
    assert_eq!((g[0].previousStatus, g[0].newStatus, g[0].by), (1, 0, ADMIN));
    let w = decode::<WithdrawalsPausedChanged>(&ok(&mut ctx, ADMIN, &withdrawals_paused(false)));
    assert_eq!((w[0].paused, w[0].by), (false, ADMIN));
}

/// The global blob: its two fields are independent, and the state returning to the default is a
/// DELETE (the key is absent again), so "normal, open" has one encoding.
#[test]
fn the_global_blob_holds_both_switches_and_returns_to_absent() {
    let mut ctx = fixture();
    let raw = |ctx: &mut TestCtx| storage::load_blob(ctx, storage::keys::global_status_key()).unwrap();

    ok(&mut ctx, ADMIN, &withdrawals_paused(true));
    assert!(!raw(&mut ctx).is_empty());
    ok(&mut ctx, ADMIN, &global_status(2));
    assert_eq!(
        storage::load_global_trading_state(&mut ctx).unwrap(),
        GlobalTradingState { global_status: 2, withdrawals_paused: true, ..Default::default() }
    );
    assert_eq!(trading_status(&mut ctx, MARKET_ID), (0, 2, 2, true));
    ok(&mut ctx, ADMIN, &withdrawals_paused(false));
    assert_eq!(trading_status(&mut ctx, MARKET_ID), (0, 2, 2, false), "status kept");
    assert!(!raw(&mut ctx).is_empty());
    ok(&mut ctx, ADMIN, &global_status(0));
    assert!(raw(&mut ctx).is_empty(), "the default state is an absent key");
    assert_eq!(trading_status(&mut ctx, MARKET_ID), (0, 0, 0, false));
}

/// Spec §2: the effective status is the stricter of the two, whichever side holds it, and a
/// market halted on its own stays halted when the global status returns to normal (and the other
/// way round). `getMarket.status` is the market's OWN status throughout.
#[test]
fn the_effective_status_is_the_stricter_and_each_side_survives_the_others_resume() {
    let mut ctx = fixture();
    for m in 0..=2u8 {
        ok(&mut ctx, ADMIN, &market_status(MARKET_ID, m));
        for g in 0..=2u8 {
            ok(&mut ctx, ADMIN, &global_status(g));
            assert_eq!(trading_status(&mut ctx, MARKET_ID), (m, g, m.max(g), false), "({m}, {g})");
            let market = storage::load_market(&mut ctx, MARKET_ID).unwrap().unwrap();
            assert_eq!(
                storage::effective_trading_status(&mut ctx, &market).unwrap(),
                TradingStatus::from_code(m.max(g)).unwrap()
            );
            let input = getMarketCall { marketId: MARKET_ID }.abi_encode();
            let out = run_perp_dex_call(&input, ROLE_GAS, ALICE, U256::ZERO, true, &mut ctx)
                .unwrap();
            let r = getMarketCall::abi_decode_returns(&out.bytes).unwrap();
            assert_eq!(r.status, m, "getMarket reports the market's own status");
        }
    }
    // Market halted on its own; a global halt and resume leave it halted.
    ok(&mut ctx, ADMIN, &market_status(MARKET_ID, 2));
    ok(&mut ctx, ADMIN, &global_status(2));
    ok(&mut ctx, ADMIN, &global_status(0));
    assert_eq!(trading_status(&mut ctx, MARKET_ID), (2, 0, 2, false));
    // Globally halted; the market's own resume leaves it halted.
    ok(&mut ctx, ADMIN, &global_status(2));
    ok(&mut ctx, ADMIN, &market_status(MARKET_ID, 0));
    assert_eq!(trading_status(&mut ctx, MARKET_ID), (0, 2, 2, false));
}

/// `updateMarket` no longer carries the status: it neither resets a halt nor is refused by one,
/// and `MarketUpdated` has no status field to report.
#[test]
fn update_market_leaves_the_status_alone() {
    let mut ctx = fixture();
    ok(&mut ctx, GUARDIAN, &market_status(MARKET_ID, 2));
    let logs = ok(&mut ctx, MANAGER, &update_market_input());
    assert_eq!(decode::<MarketUpdated>(&logs).len(), 1);
    assert!(decode::<MarketStatusChanged>(&logs).is_empty());
    let market = storage::load_market(&mut ctx, MARKET_ID).unwrap().unwrap();
    assert_eq!((market.status, market.tick_size), (TRADING_STATUS_HALTED, 2));
}

/// A HALTED effective status refuses a new order whichever side holds it — the market's own
/// status or the global one — and the market trades again once both are lifted. (Each status's
/// full rule table is pinned with the gates.)
#[test]
fn a_halt_from_either_side_refuses_new_orders_until_both_are_lifted() {
    let mut ctx = fixture();
    let order = placeOrderCall {
        marketId: MARKET_ID,
        side: 0,
        price: ENTRY_PRICE - 100,
        quantity: 1,
        orderType: 0,
        tif: 0,
        clientOrderId: FixedBytes::default(),
        flags: 0,
    }
    .abi_encode();
    // Market halted, then also globally halted.
    for input in [market_status(MARKET_ID, 2), global_status(2)] {
        ok(&mut ctx, ADMIN, &input);
        refused(&mut ctx, MAKER, &order, "placeOrder: market halted");
    }
    ok(&mut ctx, ADMIN, &market_status(MARKET_ID, 0));
    refused(&mut ctx, MAKER, &order, "placeOrder: market halted");
    ok(&mut ctx, ADMIN, &global_status(0));
    ok(&mut ctx, MAKER, &order);
}
