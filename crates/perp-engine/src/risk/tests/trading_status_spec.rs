//! Emergency stop — **the spec's rule table** (`docs/perpdex-emergency-stop-spec.md` §9, "规则表
//! 测试"), table-driven over EVERY selector of the call shell, the way the sub-account whitelist is
//! pinned (`account::sub_account::spec_tests`).
//!
//! Each row of [`spec_table`] is one selector (placement twice: a plain and a reduce-only order),
//! its spec §4 rule, and a call that SUCCEEDS on a normal market. Every row runs in ten cells, each
//! on a fresh fixture: the EFFECTIVE status normal, reduce-only and halted — the last two reached
//! once through the market's own status and once through the global one — times the withdrawal
//! pause off and on. A cell arranges the row's preconditions while everything is normal, throws the
//! switches (as the guardian), checks `getTradingStatus`, and makes the call through the shell:
//!
//! * allowed — the call succeeds, and the row's own check of its EFFECT holds (the order rests,
//!   the batch's accepted items rest, the cancel removed it, the leverage moved, the transfer moved
//!   the balances, the liquidation closed the position, the halted oracle push froze the mark, the
//!   role or parameter is the new one, …). Every row but a view MUST carry such a check —
//!   [`run_cell`] fails a row that has none — so no allowed cell can pass on a no-op; a view only
//!   has to succeed, statically;
//! * refused — it reverts with EXACTLY the spec's text, logs nothing and moves nothing: zero perp
//!   writes, or — a signed call, which spends its signature before any refusal that can lift —
//!   nothing but its replay guard.
//!
//! ```text
//! rule                 normal   reduce-only                 halted                paused
//! Unaffected / View    yes      yes                         yes                   yes
//! PlainOrder           yes      `…reduce-only…` (36)        `…market halted` (17) yes
//! ReduceOnlyOrder      yes      yes                         `…market halted` (17) yes
//! BatchPlace           both     plain 36, reduce-only yes   both 17               yes
//! Modify (ALLOW)       cancel + both   cancel + BatchPlace's    cancel + both 17      yes
//! Modify (STOP)        yes      `<sel>: order item 0: …36`  `<sel>: order item 0: …17` yes
//! HaltRefuses(text)    yes      yes                         text                  yes
//! OnlyWhenHalted(text) text     text                        yes                   yes
//! PauseRefuses(text)   yes      yes                         yes                   text
//! OraclePush           mark moves                           index only, mark kept yes
//! BookPush             mark moves                           stored index re-      yes
//!                                                           recorded, mark kept
//! Drain                run                                  succeed, write nothing yes
//! ```
//!
//! The table's selector set must equal the shell's, so a new selector cannot ship unclassified, and
//! a row is a view exactly when the shell runs it statically.
//!
//! Then: the ABI delta pinned literally (§6); the ROLE matrix (who may throw which switch — admin,
//! guardian, market manager, oracle, a stranger — with the guardian installed and revoked); and the
//! COMPOSITION of a market's own status with the global one, read through behaviour (orders, the
//! oracle, the drain), not only through `getTradingStatus`.

use super::*;
use crate::account::signing::{put, write_signed_header};
use crate::batch::{PerpBatchReason, BATCH_STATUS_RECORD_LEN};
use crate::call::selectors_map;
use crate::interface::IPerpDex::{
    addPositionMarginCall, addPositionMarginSignedCall, asSubAccountCall, batchCancelOrdersCall,
    batchCancelOrdersSignedCall, modifyOrderCall, modifyOrderSignedCall, modifyOrdersCall,
    modifyOrdersSignedCall,
    batchPlaceOrdersCall, batchPlaceOrdersSignedCall, cancelAlgoOrderCall,
    cancelAlgoOrderSignedCall, cancelOrderCall, cancelOrderSignedCall, createSubAccountCall,
    depositInsuranceFundCall, drainDeferredWorkCall, getAccountCall,
    getAccountMarginCall, getAdminCall, getAlgoOrderCall, getApiKeyCall, getApiKeysCall,
    getAveragePremiumIndexCall, getBookLevelCall, getBookPricesCall, getFundingStateCall,
    getGuardianAddressCall, getIndexModeCall, getIndexPriceCall, getInsuranceFundCall,
    getPriceStalenessCall,
    getMarginTiersCall, getMarkPriceCall, getMarketCall, getMarketFeeTotalCall,
    getMarketManagerAddressCall, getMasterCall, getMaxMakerRebateCall, getOpenAlgoOrdersCall,
    getOpenOrdersCall, getOracleAddressCall, getOrderCall, getOrderTpslCall, getPositionCall,
    getPositionRiskCall,
    getSubAccountsCall, getSymbolConfigCall, getTradingStatusCall, getUserFeeRatesCall,
    initAdminCall, internalTransferCall, liquidateCall, placeAlgoOrderCall,
    placeAlgoOrderSignedCall, placeOrderCall, placeOrderSignedCall, placeOrderWithTpslCall,
    placeOrderWithTpslSignedCall, registerApiKeyCall,
    removePositionMarginCall, removePositionMarginSignedCall, revokeApiKeyCall,
    revokeApiKeySignedCall, setBasisModeCall,
    getApiKeyPermissionsCall, registerApiKeyWithPermissionsCall,
    getLiquidationQuarantineCall, rearmLiquidationCall,
    setGlobalStatusCall,
    setGuardianAddressCall, setLeverageCall, setLeverageSignedCall, setMarginTiersCall,
    setMarginTypeCall, setMarginTypeSignedCall, setMarketManagerAddressCall, setMarketStatusCall,
    setMaxMakerRebateCall, setOracleAddressCall, setUserFeeRatesCall, setWithdrawalsPausedCall,
    transferAdminCall, transferFromPerpCall, transferFromPerpSignedCall, transferToPerpCall,
    transferToPerpSignedCall, updateIndexPriceCall, updateIndexPriceFromBookCall,
    updateIndexPricesCall, updateMarketCall, GlobalStatusChanged,
    GuardianUpdated, MarkPriceUpdated, MarketStatusChanged, PlaceItem, WithdrawalsPausedChanged,
    getVaultAddressCall, initVaultCall, vaultDepositCall, vaultWithdrawCall, Deposit, Withdraw,
    VaultChanged, acceptAdminCall, cancelVaultChangeCall, executeVaultChangeCall,
    getPendingAdminCall, getPendingVaultChangeCall, proposeVaultChangeCall, AdminTransferStarted,
    AdminTransferred, VaultChangeCancelled, VaultChangeProposed,
    cancelInsuranceFundWithdrawalCall, executeInsuranceFundWithdrawalCall,
    getPendingInsuranceFundWithdrawalCall, proposeInsuranceFundWithdrawalCall,
    InsuranceFundChanged, InsuranceFundDepleted, InsuranceFundWithdrawalCancelled,
    InsuranceFundWithdrawalExecuted, InsuranceFundWithdrawalProposed,
    getEffectiveFeeRatesCall, getFeeRecipientCall, getMarketFeeRatesCall, setFeeRecipientCall,
    setMarketFeeRatesCall, FeeRecipientUpdated, MarketFeeRatesUpdated,
    getOpenInterestCall, getWithdrawalLimitCall, setWithdrawalLimitCall, WithdrawalLimitUpdated,
    getPriceBandCall, getPendingAdminTransferCall, getMarketMinNotionalCall,
    setMarketMinNotionalCall, MarketMinNotionalUpdated, cancelAllOrdersCall,
    cancelAllOrdersSignedCall, cancelMarketOrdersCall, MarketOrdersCancelled,
};
use crate::tests::test_vault::{
    install_test_vault, vault_deposit_input, vault_withdraw_input, TEST_VAULT, TEST_VAULT_CODE,
};
use crate::types::{AlgoOrderType, ApiKey, MarginType, PendingIfWithdrawal, PendingVaultChange};
use ed25519_dalek::{Signer, SigningKey};
use primitives::keccak256;
use std::collections::BTreeSet;

// ── actors and constants ─────────────────────────────────────────────────────────────────────

const GUARDIAN: Address = address!("9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a");
/// Holds no role and no state: the caller of every view, and the "stranger" of the role matrix.
const STRANGER: Address = address!("5555555555555555555555555555555555555555");
/// An account under maintenance, for the one `liquidate` row that needs one.
const VICTIM: Address = address!("b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0");
/// The block clock, and the timestamp of every signed call.
const T: u64 = 1_000;
const RECV: u64 = 60;
/// ALICE: an isolated 3x long of `QTY` @ $100 with $500 of margin (initial requirement $333.33,
/// maintenance $166.67) and $1,000 in her perp wallet.
const ALICE_MARGIN: i64 = 500_000_000;
const ALICE_WALLET: i64 = 1_000_000_000;
const USDC: u64 = 1_000_000;
/// A plain BUY resting below the $100 mark, and a reduce-only SELL resting above it.
const BID: u64 = 9_900;
const ASK: u64 = 10_100;
/// A reduce-only SELL STOP_MARKET trigger far below the mark (never fires here).
const STOP: u64 = 8_000;
const BUY: u8 = 0;
const SELL: u8 = 1;
const RO: u8 = 1;
const GAS: u64 = 10_000_000;

// ── the spec's texts (§6) ────────────────────────────────────────────────────────────────────

const E_HALTED: &str = "placeOrder: market halted";
const E_REDUCE_ONLY: &str =
    "placeOrder: market is reduce-only; only reduce-only orders are accepted";
/// v47: a `modifyOrder` that changes only TP/SL.
const E_MODIFY_TPSL_HALTED: &str = "modifyOrder: market halted";
const E_ALGO_HALTED: &str = "placeAlgoOrder: market halted";
const E_ALGO_SIGNED_HALTED: &str = "placeAlgoOrderSigned: market halted";
const E_REMOVE_HALTED: &str = "removePositionMargin: market halted";
const E_LEVERAGE_HALTED: &str = "setLeverage: market halted";
const E_MARGIN_TYPE_HALTED: &str = "setMarginType: market halted";
const E_LIQUIDATE_HALTED: &str = "liquidate: market halted";
const E_WITHDRAW_PAUSED: &str = "vaultWithdraw: withdrawals are paused";
const E_PROPOSE_PAUSED: &str = "proposeVaultChange: withdrawals are paused";
const E_EXECUTE_PAUSED: &str = "executeVaultChange: withdrawals are paused";
const E_NOT_ADMIN: &str = "not authorised: caller is not admin";
const E_NOT_ADMIN_OR_GUARDIAN: &str = "not authorised: caller is not admin or guardian";
const E_NOT_SWITCH_ROLE: &str = "not authorised: caller is not admin, guardian or market manager";
const E_MARKET_CANCEL_NOT_HALTED: &str = "cancelMarketOrders: market is not halted";
/// v46 B: a STOP_ON_FAILURE modify whose first new order (the plain one) a status refuses.
const E_MODIFY_HALTED: &str = "modifyOrders: order item 0: placeOrder: market halted";
const E_MODIFY_REDUCE_ONLY: &str = "modifyOrders: order item 0: placeOrder: market is reduce-only; \
     only reduce-only orders are accepted";
const E_MODIFY_SIGNED_HALTED: &str = "modifyOrdersSigned: order item 0: placeOrder: market halted";
const E_MODIFY_SIGNED_REDUCE_ONLY: &str = "modifyOrdersSigned: order item 0: placeOrder: market is \
     reduce-only; only reduce-only orders are accepted";

/// A batch status record's `(tag, reason)`.
const ACCEPTED: (u8, u8) = (1, 0);
const R_HALTED: (u8, u8) = (0, PerpBatchReason::MarketHalted as u8);
const R_REDUCE_ONLY: (u8, u8) = (0, PerpBatchReason::MarketReduceOnly as u8);

/// The five ways a market's EFFECTIVE status is reached: `(market's own, global, what it is)`.
const CELLS: [(u8, u8, &str); 5] = [
    (0, 0, "normal"),
    (1, 0, "reduce-only by the market"),
    (0, 1, "reduce-only by the global status"),
    (2, 0, "halted by the market"),
    (0, 2, "halted by the global status"),
];

// ── the rule table ───────────────────────────────────────────────────────────────────────────

/// A row's spec §4 rule — what each effective status (and the pause) does to its call.
#[derive(Clone, Copy, Debug)]
enum Rule {
    /// §4 "不受交易状态影响": succeeds under every status, the pause on or off.
    Unaffected,
    /// A query: succeeds, statically, in every cell (§4: every view is unaffected).
    View,
    /// `initAdmin`: no switch can be thrown before an admin exists, so in every cell it gives this
    /// one refusal — the same text with every switch thrown.
    AlwaysRefused(&'static str),
    /// Refused with exactly this text when HALTED; allowed under normal and reduce-only.
    HaltRefuses(&'static str),
    /// A new order WITHOUT the reduce-only flag: refused under reduce-only and when halted.
    PlainOrder,
    /// A new order WITH the reduce-only flag: refused only when halted.
    ReduceOnlyOrder,
    /// A batch of `[plain, reduce-only]`: the call succeeds and decides each item (17 / 36).
    BatchPlace,
    /// Refused with exactly this text while withdrawals are paused; no trading status refuses it.
    PauseRefuses(&'static str),
    /// `updateIndexPrice` and an item of `updateIndexPrices`: accepted always; on a halted market
    /// the index is recorded and the mark stays frozen, and `MarkPriceUpdated` carries the frozen
    /// mark and `nextFundingTime = 0`.
    OraclePush,
    /// `updateIndexPriceFromBook`: succeeds always; on a halted market it is the halted
    /// `updateIndexPrice` of the STORED index — re-recorded at the new window, the mark frozen,
    /// `MarkPriceUpdated` with the frozen mark and `nextFundingTime = 0`.
    BookPush,
    /// `drainDeferredWork`: succeeds always; on a halted market it returns `false`, writes nothing
    /// and keeps the `deferred_work` bit.
    Drain,
    /// Allowed ONLY when halted, refused with exactly this text under normal and reduce-only — the
    /// pause plays no part (v44 V5b, `cancelMarketOrders`, spec Q41).
    OnlyWhenHalted(&'static str),
    /// v46 B (`docs/perpdex-v46-spec.md` §3.6): a modify of one cancel (never refused) and the
    /// `[plain, reduce-only]` batch. `None` = ALLOW_FAILURE: the call succeeds and decides each new
    /// order as `BatchPlace` does (17 / 36). `Some((halted, reduce_only))` = STOP_ON_FAILURE: the
    /// plain item's refusal reverts the whole call with that text.
    Modify(Option<(&'static str, &'static str)>),
}

/// What a cell must see.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Want {
    Ok,
    Refused(&'static str),
    /// The batch call succeeds; its two items get these `(tag, reason)` records.
    Items([(u8, u8); 2]),
}

/// **The spec's verdict** for `rule` under the effective status `effective` and the pause.
fn want(rule: Rule, effective: u8, paused: bool) -> Want {
    let halted = effective == TRADING_STATUS_HALTED_CODE;
    let reduce_only = effective == TRADING_STATUS_REDUCE_ONLY_CODE;
    match rule {
        Rule::Unaffected | Rule::View | Rule::OraclePush | Rule::BookPush | Rule::Drain => Want::Ok,
        Rule::AlwaysRefused(text) => Want::Refused(text),
        Rule::HaltRefuses(text) if halted => Want::Refused(text),
        Rule::HaltRefuses(_) => Want::Ok,
        Rule::PlainOrder if halted => Want::Refused(E_HALTED),
        Rule::PlainOrder if reduce_only => Want::Refused(E_REDUCE_ONLY),
        Rule::PlainOrder => Want::Ok,
        Rule::ReduceOnlyOrder if halted => Want::Refused(E_HALTED),
        Rule::ReduceOnlyOrder => Want::Ok,
        Rule::BatchPlace if halted => Want::Items([R_HALTED, R_HALTED]),
        Rule::BatchPlace if reduce_only => Want::Items([R_REDUCE_ONLY, ACCEPTED]),
        Rule::BatchPlace => Want::Items([ACCEPTED, ACCEPTED]),
        Rule::PauseRefuses(text) if paused => Want::Refused(text),
        Rule::PauseRefuses(_) => Want::Ok,
        Rule::OnlyWhenHalted(_) if halted => Want::Ok,
        Rule::OnlyWhenHalted(text) => Want::Refused(text),
        Rule::Modify(None) => want(Rule::BatchPlace, effective, paused),
        Rule::Modify(Some((text, _))) if halted => Want::Refused(text),
        Rule::Modify(Some((_, text))) if reduce_only => Want::Refused(text),
        Rule::Modify(Some(_)) => Want::Ok,
    }
}

const TRADING_STATUS_REDUCE_ONLY_CODE: u8 = crate::types::TRADING_STATUS_REDUCE_ONLY;
const TRADING_STATUS_HALTED_CODE: u8 = crate::types::TRADING_STATUS_HALTED;

/// What an allowed call did, for its row's own check.
struct Done<'a> {
    ret: &'a Bytes,
    logs: &'a [primitives::Log],
    /// Perp writes the call made.
    writes: u64,
    /// The effective status the call ran under.
    effective: u8,
}

impl Done<'_> {
    fn halted(&self) -> bool {
        self.effective == TRADING_STATUS_HALTED_CODE
    }
}

type Check = Box<dyn Fn(&mut TestCtx, &Done<'_>)>;

/// The call a row makes once the switches are thrown.
struct Act {
    caller: Address,
    input: Vec<u8>,
    /// The hash of the signature a signed call spends (`None`: unsigned).
    burns: Option<[u8; 32]>,
    /// What an ALLOWED call must also have done — its effect. `None` only on a view
    /// ([`run_cell`] refuses any other allowed row without one).
    then: Option<Check>,
}

fn act(caller: Address, input: Vec<u8>) -> Act {
    Act { caller, input, burns: None, then: None }
}

/// A view, called by [`STRANGER`] (statically: its row is a [`Rule::View`]).
fn query(input: Vec<u8>) -> Act {
    act(STRANGER, input)
}

/// A signed call relayed by KEEPER, which spends `s`'s signature.
fn relayed(s: Signed) -> Act {
    Act { burns: Some(s.hash), ..act(KEEPER, s.input) }
}

impl Act {
    fn then(self, check: impl Fn(&mut TestCtx, &Done<'_>) + 'static) -> Self {
        Act { then: Some(Box::new(check)), ..self }
    }
}

struct Row {
    name: &'static str,
    selector: [u8; 4],
    rule: Rule,
    /// Arranges the call's preconditions on a NORMAL market (before any switch is thrown) and
    /// returns the call.
    arrange: fn(&mut TestCtx, &SigningKey) -> Act,
}

fn row(
    name: &'static str,
    selector: [u8; 4],
    rule: Rule,
    arrange: fn(&mut TestCtx, &SigningKey) -> Act,
) -> Row {
    Row { name, selector, rule, arrange }
}

/// **The spec's classification of EVERY selector in the shell's table** (spec §4), each with a
/// call that succeeds on a normal market. [`every_selector_follows_the_spec_rule_table`] asserts
/// this table and `selectors_map()` have the same selector set.
fn spec_table() -> Vec<Row> {
    use Rule::*;
    vec![
        // ── new orders: placeOrder / placeOrderSigned / both batches / through asSubAccount ──
        row("placeOrder (plain)", placeOrderCall::SELECTOR, PlainOrder, |_, _| {
            act(ALICE, order_input(BUY, BID, 0)).then(|ctx, d| assert_rests(ctx, d.ret, false))
        }),
        row("placeOrder (reduce-only)", placeOrderCall::SELECTOR, ReduceOnlyOrder, |_, _| {
            act(ALICE, order_input(SELL, ASK, RO)).then(|ctx, d| assert_rests(ctx, d.ret, true))
        }),
        row("placeOrderSigned (plain)", placeOrderSignedCall::SELECTOR, PlainOrder, |ctx, sk| {
            relayed(signed_order(ctx, sk, BUY, BID, 0))
                .then(|ctx, d| assert_rests(ctx, d.ret, false))
        }),
        row(
            "placeOrderSigned (reduce-only)",
            placeOrderSignedCall::SELECTOR,
            ReduceOnlyOrder,
            |ctx, sk| {
                relayed(signed_order(ctx, sk, SELL, ASK, RO))
                    .then(|ctx, d| assert_rests(ctx, d.ret, true))
            },
        ),
        // v47: an entry with TP/SL is never reduce-only, so each has the one row.
        row("placeOrderWithTpsl", placeOrderWithTpslCall::SELECTOR, PlainOrder, |_, _| {
            act(ALICE, tpsl_input()).then(|ctx, d| assert_rests_with_tpsl(ctx, d.ret))
        }),
        row(
            "placeOrderWithTpslSigned",
            placeOrderWithTpslSignedCall::SELECTOR,
            PlainOrder,
            |ctx, sk| {
                relayed(signed_tpsl(ctx, sk)).then(|ctx, d| assert_rests_with_tpsl(ctx, d.ret))
            },
        ),
        row("batchPlaceOrders", batchPlaceOrdersCall::SELECTOR, BatchPlace, |_, _| {
            act(ALICE, batchPlaceOrdersCall { orders: batch_items() }.abi_encode())
                .then(|ctx, d| assert_accepted_items_rest(ctx, d.ret))
        }),
        row("batchPlaceOrdersSigned", batchPlaceOrdersSignedCall::SELECTOR, BatchPlace, |ctx, sk| {
            relayed(signed_batch(ctx, sk)).then(|ctx, d| assert_accepted_items_rest(ctx, d.ret))
        }),
        // v46 B (spec §3.6): a modify — ALICE's bid rested while normal is cancelled (never
        // refused), then `batch_items()` are placed — in both modes, direct and signed.
        row("modifyOrders (ALLOW_FAILURE)", modifyOrdersCall::SELECTOR, Modify(None), |ctx, _| {
            let id = rest_bid(ctx);
            act(ALICE, modify_input(id, MODIFY_ALLOW))
                .then(move |ctx, d| assert_modified(ctx, d, id))
        }),
        row(
            "modifyOrders (STOP_ON_FAILURE)",
            modifyOrdersCall::SELECTOR,
            Modify(Some((E_MODIFY_HALTED, E_MODIFY_REDUCE_ONLY))),
            |ctx, _| {
                let id = rest_bid(ctx);
                act(ALICE, modify_input(id, MODIFY_STOP))
                    .then(move |ctx, d| assert_modified(ctx, d, id))
            },
        ),
        row(
            "modifyOrdersSigned (ALLOW_FAILURE)",
            modifyOrdersSignedCall::SELECTOR,
            Modify(None),
            |ctx, sk| {
                let id = rest_bid(ctx);
                relayed(signed_modify(ctx, sk, id, MODIFY_ALLOW))
                    .then(move |ctx, d| assert_modified(ctx, d, id))
            },
        ),
        row(
            "modifyOrdersSigned (STOP_ON_FAILURE)",
            modifyOrdersSignedCall::SELECTOR,
            Modify(Some((E_MODIFY_SIGNED_HALTED, E_MODIFY_SIGNED_REDUCE_ONLY))),
            |ctx, sk| {
                let id = rest_bid(ctx);
                relayed(signed_modify(ctx, sk, id, MODIFY_STOP))
                    .then(move |ctx, d| assert_modified(ctx, d, id))
            },
        ),
        // v47 (`docs/perpdex-v47-modify-order-spec.md` §2, §4): an order that moves is judged as a
        // new one; TP/SL changed in place follow the conditionals' rule; ending the order is a
        // cancel.
        row("modifyOrder (move, plain)", modifyOrderCall::SELECTOR, PlainOrder, |ctx, _| {
            let id = rest_bid(ctx);
            act(ALICE, modify_order_input(id, MOVED_BID, 1, [0, 0]))
                .then(move |ctx, _| assert_modified_order(ctx, id, MOVED_BID, [0, 0]))
        }),
        row(
            "modifyOrder (move, reduce-only)",
            modifyOrderCall::SELECTOR,
            ReduceOnlyOrder,
            |ctx, _| {
                let id = ok(ctx, ALICE, &order_input(SELL, ASK, RO))[..32].try_into().unwrap();
                act(ALICE, modify_order_input(id, ASK + 100, 1, [0, 0]))
                    .then(move |ctx, _| assert_modified_order(ctx, id, ASK + 100, [0, 0]))
            },
        ),
        row(
            "modifyOrder (TP/SL only)",
            modifyOrderCall::SELECTOR,
            HaltRefuses(E_MODIFY_TPSL_HALTED),
            |ctx, _| {
                let id = rest_bid(ctx);
                act(ALICE, modify_order_input(id, BID, 1, [TP, SL]))
                    .then(move |ctx, _| assert_modified_order(ctx, id, BID, [TP, SL]))
            },
        ),
        row("modifyOrder (end)", modifyOrderCall::SELECTOR, Unaffected, |ctx, _| {
            let id = rest_half_filled_bid(ctx);
            act(ALICE, modify_order_input(id, MOVED_BID, 1, [0, 0]))
                .then(move |ctx, _| assert_gone(ctx, id))
        }),
        row("modifyOrderSigned (move)", modifyOrderSignedCall::SELECTOR, PlainOrder, |ctx, sk| {
            let id = rest_bid(ctx);
            relayed(signed_modify_order(ctx, sk, id, MOVED_BID, 1, [0, 0]))
                .then(move |ctx, _| assert_modified_order(ctx, id, MOVED_BID, [0, 0]))
        }),
        row(
            "modifyOrderSigned (TP/SL only)",
            modifyOrderSignedCall::SELECTOR,
            HaltRefuses(E_MODIFY_TPSL_HALTED),
            |ctx, sk| {
                let id = rest_bid(ctx);
                relayed(signed_modify_order(ctx, sk, id, BID, 1, [TP, SL]))
                    .then(move |ctx, _| assert_modified_order(ctx, id, BID, [TP, SL]))
            },
        ),
        row(
            "modifyOrderSigned (end)",
            modifyOrderSignedCall::SELECTOR,
            Unaffected,
            |ctx, sk| {
                let id = rest_half_filled_bid(ctx);
                relayed(signed_modify_order(ctx, sk, id, MOVED_BID, 1, [0, 0]))
                    .then(move |ctx, _| assert_gone(ctx, id))
            },
        ),
        // §4: "asSubAccount applies the rule of the call it wraps" — here a plain placeOrder for
        // ALICE's funded sub-account.
        row("asSubAccount (placeOrder)", asSubAccountCall::SELECTOR, PlainOrder, |ctx, _| {
            let sub = funded_sub(ctx);
            let data = order_input(BUY, BID, 0).into();
            act(ALICE, asSubAccountCall { subAccount: sub, data }.abi_encode())
                .then(|ctx, d| assert_rests(ctx, d.ret, false))
        }),
        // ── conditionals: accepted under reduce-only (every conditional reduces) ──
        row("placeAlgoOrder", placeAlgoOrderCall::SELECTOR, HaltRefuses(E_ALGO_HALTED), |_, _| {
            act(ALICE, algo_input()).then(|ctx, d| assert_rests(ctx, d.ret, true))
        }),
        row(
            "placeAlgoOrderSigned",
            placeAlgoOrderSignedCall::SELECTOR,
            HaltRefuses(E_ALGO_SIGNED_HALTED),
            |ctx, sk| relayed(signed_algo(ctx, sk)).then(|ctx, d| assert_rests(ctx, d.ret, true)),
        ),
        // ── cancels: never refused, the order placed while normal ──
        row("cancelOrder", cancelOrderCall::SELECTOR, Unaffected, |ctx, _| {
            let id = rest_bid(ctx);
            act(ALICE, cancel_input(id)).then(move |ctx, _| assert_gone(ctx, id))
        }),
        row("cancelOrderSigned", cancelOrderSignedCall::SELECTOR, Unaffected, |ctx, sk| {
            let id = rest_bid(ctx);
            relayed(signed_cancel(ctx, sk, id)).then(move |ctx, _| assert_gone(ctx, id))
        }),
        row("batchCancelOrders", batchCancelOrdersCall::SELECTOR, Unaffected, |ctx, _| {
            let id = rest_bid(ctx);
            let input = batchCancelOrdersCall { orderIds: vec![FixedBytes(id)] }.abi_encode();
            act(ALICE, input).then(move |ctx, d| {
                assert_eq!(verdicts(d.ret), vec![ACCEPTED]);
                assert_gone(ctx, id);
            })
        }),
        row(
            "batchCancelOrdersSigned",
            batchCancelOrdersSignedCall::SELECTOR,
            Unaffected,
            |ctx, sk| {
                let id = rest_bid(ctx);
                relayed(signed_batch_cancel(ctx, sk, id)).then(move |ctx, d| {
                    assert_eq!(verdicts(d.ret), vec![ACCEPTED]);
                    assert_gone(ctx, id);
                })
            },
        ),
        row("cancelAlgoOrder", cancelAlgoOrderCall::SELECTOR, Unaffected, |ctx, _| {
            let id = rest_algo(ctx);
            let input = cancelAlgoOrderCall { algoId: FixedBytes(id), marketId: MARKET_ID };
            act(ALICE, input.abi_encode()).then(move |ctx, _| assert_gone(ctx, id))
        }),
        row("cancelAlgoOrderSigned", cancelAlgoOrderSignedCall::SELECTOR, Unaffected, |ctx, sk| {
            let id = rest_algo(ctx);
            relayed(signed_algo_cancel(ctx, sk, id)).then(move |ctx, _| assert_gone(ctx, id))
        }),
        // v44 V5a (spec Q37): the cancel-all is a cancel — never refused, the book order and the
        // conditional placed while normal.
        row("cancelAllOrders", cancelAllOrdersCall::SELECTOR, Unaffected, |ctx, _| {
            let (id, algo) = (rest_bid(ctx), rest_algo(ctx));
            act(ALICE, cancelAllOrdersCall { marketId: MARKET_ID }.abi_encode())
                .then(move |ctx, d| assert_all_cancelled(ctx, d.ret, id, algo))
        }),
        row("cancelAllOrdersSigned", cancelAllOrdersSignedCall::SELECTOR, Unaffected, |ctx, sk| {
            let (id, algo) = (rest_bid(ctx), rest_algo(ctx));
            relayed(signed_cancel_all(ctx, sk)).then(move |ctx, d| {
                assert_all_cancelled(ctx, d.ret, id, algo)
            })
        }),
        // ── margin, leverage, margin type, liquidation ──
        row("addPositionMargin", addPositionMarginCall::SELECTOR, Unaffected, |ctx, _| {
            let before = position(ctx, ALICE).margin;
            let input = addPositionMarginCall { marketId: MARKET_ID, amount: USDC };
            act(ALICE, input.abi_encode()).then(move |ctx, _| {
                assert_eq!(position(ctx, ALICE).margin, before + USDC as i64);
            })
        }),
        row(
            "removePositionMargin",
            removePositionMarginCall::SELECTOR,
            HaltRefuses(E_REMOVE_HALTED),
            |ctx, _| {
                let before = position(ctx, ALICE).margin;
                let input = removePositionMarginCall { marketId: MARKET_ID, amount: USDC };
                act(ALICE, input.abi_encode()).then(move |ctx, _| {
                    assert_eq!(position(ctx, ALICE).margin, before - USDC as i64);
                })
            },
        ),
        // v46 A1 (spec §3.6): the signed twins follow their direct forms — add is never refused,
        // remove is refused on a halted market with the direct text, after the burn.
        row(
            "addPositionMarginSigned",
            addPositionMarginSignedCall::SELECTOR,
            Unaffected,
            |ctx, sk| {
                let before = position(ctx, ALICE).margin;
                relayed(signed_position_margin(ctx, sk, true)).then(move |ctx, _| {
                    assert_eq!(position(ctx, ALICE).margin, before + USDC as i64);
                })
            },
        ),
        row(
            "removePositionMarginSigned",
            removePositionMarginSignedCall::SELECTOR,
            HaltRefuses(E_REMOVE_HALTED),
            |ctx, sk| {
                let before = position(ctx, ALICE).margin;
                relayed(signed_position_margin(ctx, sk, false)).then(move |ctx, _| {
                    assert_eq!(position(ctx, ALICE).margin, before - USDC as i64);
                })
            },
        ),
        // A REAL change: ALICE's isolated 3x long may only RAISE its leverage, so the tier table is
        // opened to 5x first (while normal) and the call raises it 3 → 5.
        row("setLeverage", setLeverageCall::SELECTOR, HaltRefuses(E_LEVERAGE_HALTED), |ctx, _| {
            allow_leverage(ctx, NEW_LEVERAGE);
            let input = setLeverageCall { marketId: MARKET_ID, leverage: NEW_LEVERAGE };
            act(ALICE, input.abi_encode()).then(|ctx, _| assert_leverage(ctx, NEW_LEVERAGE))
        }),
        row(
            "setLeverageSigned",
            setLeverageSignedCall::SELECTOR,
            HaltRefuses(E_LEVERAGE_HALTED),
            |ctx, sk| {
                allow_leverage(ctx, NEW_LEVERAGE);
                relayed(signed_leverage(ctx, sk, NEW_LEVERAGE))
                    .then(|ctx, _| assert_leverage(ctx, NEW_LEVERAGE))
            },
        ),
        row(
            "setMarginType",
            setMarginTypeCall::SELECTOR,
            HaltRefuses(E_MARGIN_TYPE_HALTED),
            |ctx, _| {
                let to = other_margin_type(ctx);
                let input = setMarginTypeCall { marketId: MARKET_ID, marginType: to };
                act(KEEPER, input.abi_encode())
                    .then(move |ctx, _| assert_ne!(other_margin_type(ctx), to, "switched"))
            },
        ),
        row(
            "setMarginTypeSigned",
            setMarginTypeSignedCall::SELECTOR,
            HaltRefuses(E_MARGIN_TYPE_HALTED),
            |ctx, sk| {
                let to = other_margin_type(ctx);
                relayed(signed_margin_type(ctx, sk, to))
                    .then(move |ctx, _| assert_ne!(other_margin_type(ctx), to, "switched"))
            },
        ),
        row("liquidate", liquidateCall::SELECTOR, HaltRefuses(E_LIQUIDATE_HALTED), |ctx, _| {
            // VICTIM: a 5x long of 10 entered at $118 — equity $20 at the $100 mark, under its
            // $166.67 maintenance — and WHALE's short to ADL the residual against. Written
            // directly, so no sweep ran.
            seed_position_account(ctx, VICTIM, QTY, -1_180_000_000, MARGIN, 5, 0);
            seed_absorbing_short(ctx, 1);
            let input = liquidateCall { user: VICTIM, marketId: MARKET_ID }.abi_encode();
            act(KEEPER, input).then(|ctx, _| assert_eq!(position(ctx, VICTIM).amount, 0))
        }),
        // v46 E (spec §3.6, Q71): the re-arm is allowed under every status — ALICE's isolated
        // long, quarantined as a fixture, is re-armed by the admin.
        row("rearmLiquidation", rearmLiquidationCall::SELECTOR, Unaffected, |ctx, _| {
            storage::quarantine_position(ctx, ALICE, MARKET_ID).unwrap();
            let input = rearmLiquidationCall { user: ALICE, marketId: MARKET_ID, kind: 0 };
            act(ADMIN, input.abi_encode()).then(|ctx, _| {
                assert!(!position(ctx, ALICE).liq_quarantined, "re-armed");
            })
        }),
        // ── money: only `vaultWithdraw` stops, and only for the pause ──
        row("vaultDeposit", vaultDepositCall::SELECTOR, Unaffected, |ctx, _| {
            let before = balances(ctx, ALICE);
            act(TEST_VAULT, vault_deposit_input(ALICE, USDC)).then(move |ctx, _| {
                assert_eq!(balances(ctx, ALICE), (before.0 + USDC as i128, before.1), "spot +1");
            })
        }),
        row(
            "vaultWithdraw",
            vaultWithdrawCall::SELECTOR,
            PauseRefuses(E_WITHDRAW_PAUSED),
            |ctx, _| {
                let before = balances(ctx, ALICE);
                act(TEST_VAULT, vault_withdraw_input(ALICE, USDC)).then(move |ctx, _| {
                    assert_eq!(balances(ctx, ALICE), (before.0 - USDC as i128, before.1), "spot −1");
                })
            },
        ),
        // `initVault` needs NO vault set: the arrangement clears the fixture's test vault and
        // deploys code at a fresh one. An admin selector, unaffected by every switch.
        row("initVault", initVaultCall::SELECTOR, Unaffected, |ctx, _| {
            storage::store_blob(ctx, crate::storage::keys::vault_key(), &[]).unwrap();
            deploy_spec_vault(ctx);
            act(ADMIN, initVaultCall { vault: SPEC_VAULT }.abi_encode()).then(|ctx, _| {
                assert_eq!(storage::load_vault(ctx).unwrap(), SPEC_VAULT);
            })
        }),
        // ── the vault change (custody spec Q10): the pause refuses a proposal and an execution,
        // and throwing it cancels a pending change; a cancel is never refused ──
        row(
            "proposeVaultChange",
            proposeVaultChangeCall::SELECTOR,
            PauseRefuses(E_PROPOSE_PAUSED),
            |ctx, _| {
                deploy_spec_vault(ctx);
                act(ADMIN, proposeVaultChangeCall { newVault: SPEC_VAULT }.abi_encode()).then(
                    |ctx, _| {
                        let p = storage::load_pending_vault_change(ctx).unwrap().unwrap();
                        assert_eq!(p.new_vault, SPEC_VAULT);
                    },
                )
            },
        ),
        row("cancelVaultChange", cancelVaultChangeCall::SELECTOR, Unaffected, |ctx, _| {
            // Proposed while open; in a paused cell the pause already cancelled it, and the
            // cancel is the no-op success (Q16).
            deploy_spec_vault(ctx);
            ok(ctx, ADMIN, &proposeVaultChangeCall { newVault: SPEC_VAULT }.abi_encode());
            act(GUARDIAN, cancelVaultChangeCall {}.abi_encode()).then(|ctx, _| {
                assert_eq!(storage::load_pending_vault_change(ctx).unwrap(), None);
                assert_eq!(storage::load_vault(ctx).unwrap(), TEST_VAULT);
            })
        }),
        row(
            "executeVaultChange",
            executeVaultChangeCall::SELECTOR,
            PauseRefuses(E_EXECUTE_PAUSED),
            |ctx, _| {
                // A change matured at the block clock, written directly (the 72 hours are the
                // vault suite's business), to a contract (execution re-reads its code). A paused
                // cell's pause cancels it first; the pause refusal answers before "no vault
                // change pending".
                deploy_spec_vault(ctx);
                let p = PendingVaultChange { new_vault: SPEC_VAULT, executable_at: T };
                storage::save_pending_vault_change(ctx, Some(&p)).unwrap();
                act(TEST_VAULT, executeVaultChangeCall {}.abi_encode()).then(|ctx, _| {
                    assert_eq!(storage::load_vault(ctx).unwrap(), SPEC_VAULT);
                    assert_eq!(storage::load_pending_vault_change(ctx).unwrap(), None);
                })
            },
        ),
        row("getPendingVaultChange", getPendingVaultChangeCall::SELECTOR, View, |_, _| {
            query(getPendingVaultChangeCall {}.abi_encode())
        }),
        row("transferToPerp", transferToPerpCall::SELECTOR, Unaffected, |ctx, _| {
            let before = balances(ctx, ALICE);
            act(ALICE, transferToPerpCall { amount: USDC }.abi_encode())
                .then(move |ctx, _| assert_moved(ctx, before, true))
        }),
        row("transferFromPerp", transferFromPerpCall::SELECTOR, Unaffected, |ctx, _| {
            let before = balances(ctx, ALICE);
            act(ALICE, transferFromPerpCall { amount: USDC }.abi_encode())
                .then(move |ctx, _| assert_moved(ctx, before, false))
        }),
        row("transferToPerpSigned", transferToPerpSignedCall::SELECTOR, Unaffected, |ctx, sk| {
            let before = balances(ctx, ALICE);
            relayed(signed_transfer(ctx, sk, true))
                .then(move |ctx, _| assert_moved(ctx, before, true))
        }),
        row("transferFromPerpSigned", transferFromPerpSignedCall::SELECTOR, Unaffected, |ctx, sk| {
            let before = balances(ctx, ALICE);
            relayed(signed_transfer(ctx, sk, false))
                .then(move |ctx, _| assert_moved(ctx, before, false))
        }),
        row("internalTransfer", internalTransferCall::SELECTOR, Unaffected, |ctx, _| {
            let (from, to) = (balances(ctx, ALICE), balances(ctx, KEEPER));
            let input =
                internalTransferCall { to: KEEPER, fromWallet: 0, toWallet: 0, amount: USDC };
            act(ALICE, input.abi_encode()).then(move |ctx, _| {
                assert_eq!(balances(ctx, ALICE), (from.0 - USDC as i128, from.1), "spot −1");
                assert_eq!(balances(ctx, KEEPER), (to.0 + USDC as i128, to.1), "spot +1");
            })
        }),
        // ── accounts and keys ──
        row("createSubAccount", createSubAccountCall::SELECTOR, Unaffected, |_, _| {
            act(ALICE, createSubAccountCall { name: "spec".to_string() }.abi_encode()).then(
                |ctx, d| {
                    let sub = createSubAccountCall::abi_decode_returns(d.ret).unwrap();
                    let master = storage::load_account(ctx, sub).unwrap().master;
                    assert_eq!(master, Some(ALICE), "the sub-account exists, ALICE's");
                },
            )
        }),
        row("registerApiKey", registerApiKeyCall::SELECTOR, Unaffected, |_, _| {
            let input = registerApiKeyCall { keyId: 9, pubkey: FixedBytes([0x11; 32]), expiry: 0 };
            act(ALICE, input.abi_encode()).then(|ctx, _| {
                let key = storage::load_api_key(ctx, ALICE, 9).unwrap().expect("registered");
                assert_eq!(key.pubkey, [0x11; 32]);
            })
        }),
        // v46 D (spec §3.6): no trading status or switch refuses a registration.
        row(
            "registerApiKeyWithPermissions",
            registerApiKeyWithPermissionsCall::SELECTOR,
            Unaffected,
            |_, _| {
                let input = registerApiKeyWithPermissionsCall {
                    keyId: 9,
                    pubkey: FixedBytes([0x11; 32]),
                    expiry: 0,
                    permissions: 0,
                    marketIds: vec![MARKET_ID],
                };
                act(ALICE, input.abi_encode()).then(|ctx, _| {
                    let key = storage::load_api_key(ctx, ALICE, 9).unwrap().expect("registered");
                    let got = (key.pubkey, key.permissions, key.markets);
                    assert_eq!(got, ([0x11; 32], 0, vec![MARKET_ID]));
                })
            },
        ),
        row("revokeApiKey", revokeApiKeyCall::SELECTOR, Unaffected, |_, _| {
            act(ALICE, revokeApiKeyCall { keyId: 0 }.abi_encode()).then(|ctx, _| {
                assert!(storage::load_api_key(ctx, ALICE, 0).unwrap().is_none(), "revoked");
            })
        }),
        // v46 A2: a key revokes itself — never refused.
        row("revokeApiKeySigned", revokeApiKeySignedCall::SELECTOR, Unaffected, |ctx, sk| {
            relayed(signed_key_revoke(ctx, sk)).then(|ctx, _| {
                assert!(storage::load_api_key(ctx, ALICE, 0).unwrap().is_none(), "revoked");
            })
        }),
        // ── the oracle, the book-derived index, the keeper (§5) ──
        row("updateIndexPrice", updateIndexPriceCall::SELECTOR, OraclePush, |ctx, _| {
            push_index(ctx, ENTRY_PRICE, 975);
            let frozen = storage::load_mark_price(ctx, MARKET_ID).unwrap();
            act(ORACLE, index_input(12_000, 990)).then(move |ctx, d| {
                let e = one_mark_event(d.logs);
                let mark = storage::load_mark_price(ctx, MARKET_ID).unwrap();
                let index = storage::load_index_price_state(ctx, MARKET_ID).unwrap();
                assert_eq!((index.index_price, index.timestamp), (12_000, 990), "the index");
                assert_eq!((e.markPrice, e.indexPrice), (mark, 12_000), "the event");
                if d.halted() {
                    assert_eq!(mark, frozen, "a halted push keeps the mark frozen");
                    assert_eq!(e.nextFundingTime, 0, "no epoch runs on a halted market");
                } else {
                    assert_ne!(mark, frozen, "a normal or reduce-only push moves the mark");
                }
            })
        }),
        // v47: the same push as an item of a batch, with a market that does not exist beside it.
        row("updateIndexPrices", updateIndexPricesCall::SELECTOR, OraclePush, |ctx, _| {
            push_index(ctx, ENTRY_PRICE, 975);
            let frozen = storage::load_mark_price(ctx, MARKET_ID).unwrap();
            let input = updateIndexPricesCall {
                marketIds: vec![MARKET_ID, MARKET_ID + 7],
                indexPrices: vec![12_000, 12_000],
                timestamp: 990,
            };
            act(ORACLE, input.abi_encode()).then(move |ctx, d| {
                let e = one_mark_event(d.logs);
                let mark = storage::load_mark_price(ctx, MARKET_ID).unwrap();
                let index = storage::load_index_price_state(ctx, MARKET_ID).unwrap();
                assert_eq!((index.index_price, index.timestamp), (12_000, 990), "the index");
                assert_eq!((e.markPrice, e.indexPrice), (mark, 12_000), "the event");
                if d.halted() {
                    assert_eq!(mark, frozen, "a halted push keeps the mark frozen");
                    assert_eq!(index.mark_ts(), 975, "the mark keeps its own window");
                    assert_eq!(e.nextFundingTime, 0, "no epoch runs on a halted market");
                } else {
                    assert_ne!(mark, frozen, "a normal or reduce-only push moves the mark");
                }
            })
        }),
        row("updateIndexPriceFromBook", updateIndexPriceFromBookCall::SELECTOR, BookPush, |ctx, _| {
            push_index(ctx, ENTRY_PRICE, 975);
            // A bid above the index: a book push on a live market moves the index (and the mark).
            ok(ctx, MAKER, &order_input(BUY, 10_900, 0));
            let frozen = storage::load_mark_price(ctx, MARKET_ID).unwrap();
            let input = updateIndexPriceFromBookCall { marketId: MARKET_ID }.abi_encode();
            act(ORACLE, input).then(move |ctx, d| {
                let e = one_mark_event(d.logs);
                let mark = storage::load_mark_price(ctx, MARKET_ID).unwrap();
                let index = storage::load_index_price_state(ctx, MARKET_ID).unwrap();
                assert_eq!(index.timestamp, 990, "the book push stamped its window");
                assert_eq!((e.markPrice, e.indexPrice), (mark, index.index_price), "the event");
                if d.halted() {
                    assert_eq!(index.index_price, ENTRY_PRICE, "the STORED index, re-recorded");
                    assert_eq!(mark, frozen, "a halted book push keeps the mark frozen");
                    assert_eq!(index.mark_ts(), 975, "the mark keeps its own window");
                    assert_eq!(e.nextFundingTime, 0, "no epoch runs on a halted market");
                } else {
                    assert!(index.index_price > ENTRY_PRICE, "the book moved the index");
                    assert_eq!(index.mark_ts(), 990, "the mark was recomputed");
                }
            })
        }),
        row("drainDeferredWork", drainDeferredWorkCall::SELECTOR, Drain, |ctx, _| {
            // The bit an interrupted sweep leaves behind.
            storage::save_deferred_work(ctx, MARKET_ID, true).unwrap();
            let input = drainDeferredWorkCall { marketId: MARKET_ID }.abi_encode();
            act(KEEPER, input).then(|ctx, d| {
                let more = drainDeferredWorkCall::abi_decode_returns(d.ret).unwrap();
                let bit = storage::load_market(ctx, MARKET_ID).unwrap().unwrap().deferred_work;
                assert!(!more, "nothing remains either way");
                if d.halted() {
                    assert_eq!((d.writes, bit), (0, 1), "a halted drain runs and writes nothing");
                } else {
                    assert_eq!(bit, 0, "the drain ran and cleared the bit");
                }
            })
        }),
        // ── admin and roles: never touched by a switch (§4), the switches themselves included ──
        row(
            "initAdmin",
            initAdminCall::SELECTOR,
            AlwaysRefused("initAdmin: admin already initialised"),
            |_, _| act(STRANGER, initAdminCall { admin: STRANGER }.abi_encode()),
        ),
        // Two-step: `transferAdmin` only nominates; the nominee takes over with `acceptAdmin`.
        row("transferAdmin", transferAdminCall::SELECTOR, Unaffected, |_, _| {
            act(ADMIN, transferAdminCall { newAdmin: KEEPER }.abi_encode()).then(|ctx, _| {
                let nominee = storage::load_pending_admin(ctx).unwrap().map(|p| p.pending);
                assert_eq!(nominee, Some(KEEPER));
                assert_eq!(storage::load_admin(ctx).unwrap(), ADMIN);
            })
        }),
        row("acceptAdmin", acceptAdminCall::SELECTOR, Unaffected, |ctx, _| {
            ok(ctx, ADMIN, &transferAdminCall { newAdmin: KEEPER }.abi_encode());
            act(KEEPER, acceptAdminCall {}.abi_encode()).then(|ctx, _| {
                assert_eq!(storage::load_admin(ctx).unwrap(), KEEPER);
                assert_eq!(storage::load_pending_admin(ctx).unwrap(), None);
            })
        }),
        row("getPendingAdmin", getPendingAdminCall::SELECTOR, View, |_, _| {
            query(getPendingAdminCall {}.abi_encode())
        }),
        row("getPendingAdminTransfer", getPendingAdminTransferCall::SELECTOR, View, |_, _| {
            query(getPendingAdminTransferCall {}.abi_encode())
        }),
        row("setUserFeeRates", setUserFeeRatesCall::SELECTOR, Unaffected, |_, _| {
            let input = setUserFeeRatesCall { user: ALICE, makerFeePpm: 100, takerFeePpm: 200 };
            act(ADMIN, input.abi_encode()).then(|ctx, _| {
                let r = storage::load_user_fee_rates(ctx, ALICE).unwrap();
                assert_eq!((r.maker_fee_ppm, r.taker_fee_ppm), (100, 200));
            })
        }),
        // Freeze round (spec Q38): configuration calls no switch refuses.
        row("setMarketFeeRates", setMarketFeeRatesCall::SELECTOR, Unaffected, |_, _| {
            let input =
                setMarketFeeRatesCall { marketId: MARKET_ID, makerFeePpm: 200, takerFeePpm: 500 };
            act(MANAGER, input.abi_encode()).then(|ctx, _| {
                let m = storage::load_market(ctx, MARKET_ID).unwrap().unwrap();
                assert_eq!((m.maker_fee_ppm, m.taker_fee_ppm), (200, 500));
            })
        }),
        // v44 V4: the market's minimum order notional — configuration no switch refuses.
        row("setMarketMinNotional", setMarketMinNotionalCall::SELECTOR, Unaffected, |_, _| {
            let input = setMarketMinNotionalCall { marketId: MARKET_ID, minNotional: 25_000_000 };
            act(MANAGER, input.abi_encode()).then(|ctx, _| {
                let m = storage::load_market(ctx, MARKET_ID).unwrap().unwrap();
                assert_eq!(m.min_notional, 25_000_000);
            })
        }),
        row("setFeeRecipient", setFeeRecipientCall::SELECTOR, Unaffected, |_, _| {
            act(ADMIN, setFeeRecipientCall { recipient: KEEPER }.abi_encode())
                .then(|ctx, _| assert_eq!(storage::load_fee_recipient(ctx).unwrap(), KEEPER))
        }),
        // The global withdrawal limit (S2): an admin setting no switch refuses — the pause stops
        // the withdrawals themselves, not the limit's configuration.
        row("setWithdrawalLimit", setWithdrawalLimitCall::SELECTOR, Unaffected, |_, _| {
            act(ADMIN, setWithdrawalLimitCall { limit: 1_000_000_000_000_000 }.abi_encode()).then(
                |ctx, _| {
                    let w = storage::load_withdrawal_window(ctx).unwrap();
                    assert_eq!(w.limit, 1_000_000_000_000_000);
                },
            )
        }),
        row("setMaxMakerRebate", setMaxMakerRebateCall::SELECTOR, Unaffected, |_, _| {
            act(ADMIN, setMaxMakerRebateCall { maxMakerRebatePpm: 100 }.abi_encode())
                .then(|ctx, _| assert_eq!(storage::load_max_maker_rebate(ctx).unwrap(), 100))
        }),
        row("setMarketManagerAddress", setMarketManagerAddressCall::SELECTOR, Unaffected, |_, _| {
            act(ADMIN, setMarketManagerAddressCall { manager: KEEPER }.abi_encode())
                .then(|ctx, _| assert_eq!(storage::load_market_manager(ctx).unwrap(), KEEPER))
        }),
        row("setOracleAddress", setOracleAddressCall::SELECTOR, Unaffected, |_, _| {
            act(ADMIN, setOracleAddressCall { oracle: KEEPER }.abi_encode())
                .then(|ctx, _| assert_eq!(storage::load_oracle(ctx).unwrap(), KEEPER))
        }),
        row("setGuardianAddress", setGuardianAddressCall::SELECTOR, Unaffected, |_, _| {
            act(ADMIN, setGuardianAddressCall { guardian: KEEPER }.abi_encode())
                .then(|ctx, _| assert_eq!(storage::load_guardian(ctx).unwrap(), KEEPER))
        }),
        // Each switch can be LIFTED from any state, and by a different holder than the one that
        // threw it (the cells throw as the guardian).
        // v44 V5b (spec Q41): the market-wide cancel works ONLY on a halted market — the admin
        // or the guardian clears ALICE's book order and conditional, placed while normal, in one
        // call that ends `done`.
        row(
            "cancelMarketOrders",
            cancelMarketOrdersCall::SELECTOR,
            OnlyWhenHalted(E_MARKET_CANCEL_NOT_HALTED),
            |ctx, _| {
                let (id, algo) = (rest_bid(ctx), rest_algo(ctx));
                act(GUARDIAN, cancelMarketOrdersCall { marketId: MARKET_ID }.abi_encode()).then(
                    move |ctx, d| {
                        assert!(d.halted(), "only a halted cell may succeed");
                        let r = cancelMarketOrdersCall::abi_decode_returns(d.ret).unwrap();
                        let got = (r.cancelledOrders, r.cancelledAlgoOrders, r.done);
                        assert_eq!(got, (1, 1, true));
                        assert_gone(ctx, id);
                        assert_gone(ctx, algo);
                    },
                )
            },
        ),
        row("setMarketStatus", setMarketStatusCall::SELECTOR, Unaffected, |_, _| {
            let input = setMarketStatusCall { marketId: MARKET_ID, status: 0 }.abi_encode();
            act(MANAGER, input).then(|ctx, _| assert_eq!(trading_status(ctx).0, 0, "lifted"))
        }),
        row("setGlobalStatus", setGlobalStatusCall::SELECTOR, Unaffected, |_, _| {
            act(ADMIN, setGlobalStatusCall { status: 0 }.abi_encode())
                .then(|ctx, _| assert_eq!(trading_status(ctx).1, 0, "lifted"))
        }),
        row("setWithdrawalsPaused", setWithdrawalsPausedCall::SELECTOR, Unaffected, |_, _| {
            act(ADMIN, setWithdrawalsPausedCall { paused: false }.abi_encode())
                .then(|ctx, _| assert!(!trading_status(ctx).3, "lifted"))
        }),
        row("addMarket", addMarketCall::SELECTOR, Unaffected, |_, _| {
            act(MANAGER, add_market_call(3, ENTRY_PRICE)).then(|ctx, _| {
                assert!(storage::load_market(ctx, 3).unwrap().is_some(), "market 3 listed");
            })
        }),
        row("updateMarket", updateMarketCall::SELECTOR, Unaffected, |_, _| {
            act(MANAGER, update_market_input()).then(|ctx, _| {
                assert_eq!(storage::load_market(ctx, MARKET_ID).unwrap().unwrap().tick_size, 2);
            })
        }),
        row("setMarginTiers", setMarginTiersCall::SELECTOR, Unaffected, |_, _| {
            act(ADMIN, margin_tiers_input(5)).then(|ctx, _| {
                let tiers = storage::load_market(ctx, MARKET_ID).unwrap().unwrap().tiers;
                let t = tiers.as_slice();
                assert_eq!((t.len(), t[0].max_leverage), (1, 5));
            })
        }),
        row("setBasisMode", setBasisModeCall::SELECTOR, Unaffected, |_, _| {
            act(MANAGER, setBasisModeCall { marketId: MARKET_ID, mode: 1 }.abi_encode()).then(
                |ctx, _| {
                    let m = storage::load_market(ctx, MARKET_ID).unwrap().unwrap();
                    assert_eq!(m.basis_mode, 1);
                },
            )
        }),
        row("depositInsuranceFund", depositInsuranceFundCall::SELECTOR, Unaffected, |ctx, _| {
            let fund = storage::load_insurance_fund(ctx).unwrap();
            act(ADMIN, depositInsuranceFundCall { amount: USDC }.abi_encode()).then(move |ctx, _| {
                assert_eq!(storage::load_insurance_fund(ctx).unwrap(), fund + i128::from(USDC));
            })
        }),
        // The 72-hour insurance-fund withdrawal (vault spec §12, Q32): no trading status and not
        // the withdrawal pause refuses any of it, and the pause does not cancel a pending one.
        row(
            "proposeInsuranceFundWithdrawal",
            proposeInsuranceFundWithdrawalCall::SELECTOR,
            Unaffected,
            |ctx, _| {
                ok(ctx, ADMIN, &depositInsuranceFundCall { amount: 2 * USDC }.abi_encode());
                act(ADMIN, proposeInsuranceFundWithdrawalCall { amount: USDC }.abi_encode()).then(
                    |ctx, _| {
                        let p = storage::load_pending_if_withdrawal(ctx).unwrap().unwrap();
                        assert_eq!(p.amount, USDC);
                    },
                )
            },
        ),
        row(
            "cancelInsuranceFundWithdrawal",
            cancelInsuranceFundWithdrawalCall::SELECTOR,
            Unaffected,
            |ctx, _| {
                // Proposed while open; unlike a vault change, a paused cell's pause leaves it
                // pending (Q32), so every cell cancels a real one.
                ok(ctx, ADMIN, &depositInsuranceFundCall { amount: 2 * USDC }.abi_encode());
                ok(ctx, ADMIN, &proposeInsuranceFundWithdrawalCall { amount: USDC }.abi_encode());
                act(GUARDIAN, cancelInsuranceFundWithdrawalCall {}.abi_encode()).then(|ctx, d| {
                    assert_eq!(storage::load_pending_if_withdrawal(ctx).unwrap(), None);
                    let cancelled = decode_events::<InsuranceFundWithdrawalCancelled>(d.logs);
                    assert_eq!((cancelled.len(), cancelled[0].amount), (1, USDC));
                })
            },
        ),
        row(
            "executeInsuranceFundWithdrawal",
            executeInsuranceFundWithdrawalCall::SELECTOR,
            Unaffected,
            |ctx, _| {
                // A withdrawal matured at the block clock, written directly (the 72 hours are the
                // insurance suite's business).
                ok(ctx, ADMIN, &depositInsuranceFundCall { amount: 2 * USDC }.abi_encode());
                let p = PendingIfWithdrawal { amount: USDC, executable_at: T };
                storage::save_pending_if_withdrawal(ctx, Some(&p)).unwrap();
                let fund = storage::load_insurance_fund(ctx).unwrap();
                act(ADMIN, executeInsuranceFundWithdrawalCall {}.abi_encode()).then(
                    move |ctx, _| {
                        let left = fund - i128::from(USDC);
                        assert_eq!(storage::load_insurance_fund(ctx).unwrap(), left);
                        assert_eq!(storage::load_pending_if_withdrawal(ctx).unwrap(), None);
                    },
                )
            },
        ),
        row(
            "getPendingInsuranceFundWithdrawal",
            getPendingInsuranceFundWithdrawalCall::SELECTOR,
            View,
            |_, _| query(getPendingInsuranceFundWithdrawalCall {}.abi_encode()),
        ),
        // ── every view ──
        row("getAdmin", getAdminCall::SELECTOR, View, |_, _| query(getAdminCall {}.abi_encode())),
        row("getVaultAddress", getVaultAddressCall::SELECTOR, View, |_, _| {
            query(getVaultAddressCall {}.abi_encode())
        }),
        row("getAccount", getAccountCall::SELECTOR, View, |_, _| {
            query(getAccountCall { user: ALICE }.abi_encode())
        }),
        row("getUserFeeRates", getUserFeeRatesCall::SELECTOR, View, |_, _| {
            query(getUserFeeRatesCall { user: ALICE }.abi_encode())
        }),
        row("getMarketFeeTotal", getMarketFeeTotalCall::SELECTOR, View, |_, _| {
            query(getMarketFeeTotalCall { marketId: MARKET_ID }.abi_encode())
        }),
        row("getMaxMakerRebate", getMaxMakerRebateCall::SELECTOR, View, |_, _| {
            query(getMaxMakerRebateCall {}.abi_encode())
        }),
        row("getMarketFeeRates", getMarketFeeRatesCall::SELECTOR, View, |_, _| {
            query(getMarketFeeRatesCall { marketId: MARKET_ID }.abi_encode())
        }),
        row("getMarketMinNotional", getMarketMinNotionalCall::SELECTOR, View, |_, _| {
            query(getMarketMinNotionalCall { marketId: MARKET_ID }.abi_encode())
        }),
        row("getEffectiveFeeRates", getEffectiveFeeRatesCall::SELECTOR, View, |_, _| {
            query(getEffectiveFeeRatesCall { user: ALICE, marketId: MARKET_ID }.abi_encode())
        }),
        row("getFeeRecipient", getFeeRecipientCall::SELECTOR, View, |_, _| {
            query(getFeeRecipientCall {}.abi_encode())
        }),
        row("getWithdrawalLimit", getWithdrawalLimitCall::SELECTOR, View, |_, _| {
            query(getWithdrawalLimitCall {}.abi_encode())
        }),
        row("getOpenInterest", getOpenInterestCall::SELECTOR, View, |_, _| {
            query(getOpenInterestCall { marketId: MARKET_ID }.abi_encode())
        }),
        row("getSubAccounts", getSubAccountsCall::SELECTOR, View, |_, _| {
            query(getSubAccountsCall { master: ALICE }.abi_encode())
        }),
        row("getMaster", getMasterCall::SELECTOR, View, |_, _| {
            query(getMasterCall { account: ALICE }.abi_encode())
        }),
        row("getMarketManagerAddress", getMarketManagerAddressCall::SELECTOR, View, |_, _| {
            query(getMarketManagerAddressCall {}.abi_encode())
        }),
        row("getOracleAddress", getOracleAddressCall::SELECTOR, View, |_, _| {
            query(getOracleAddressCall {}.abi_encode())
        }),
        row("getGuardianAddress", getGuardianAddressCall::SELECTOR, View, |_, _| {
            query(getGuardianAddressCall {}.abi_encode())
        }),
        row("getTradingStatus", getTradingStatusCall::SELECTOR, View, |_, _| {
            query(getTradingStatusCall { marketId: MARKET_ID }.abi_encode())
        }),
        row("getMarkPrice", getMarkPriceCall::SELECTOR, View, |_, _| {
            query(getMarkPriceCall { marketId: MARKET_ID }.abi_encode())
        }),
        row("getMarket", getMarketCall::SELECTOR, View, |_, _| {
            query(getMarketCall { marketId: MARKET_ID }.abi_encode())
        }),
        row("getPriceBand", getPriceBandCall::SELECTOR, View, |_, _| {
            query(getPriceBandCall { marketId: MARKET_ID }.abi_encode())
        }),
        row("getMarginTiers", getMarginTiersCall::SELECTOR, View, |_, _| {
            query(getMarginTiersCall { marketId: MARKET_ID }.abi_encode())
        }),
        row("getSymbolConfig", getSymbolConfigCall::SELECTOR, View, |_, _| {
            query(getSymbolConfigCall { user: ALICE, marketId: MARKET_ID }.abi_encode())
        }),
        row("getOrder", getOrderCall::SELECTOR, View, |ctx, _| {
            let id = rest_bid(ctx);
            query(getOrderCall { orderId: FixedBytes(id), marketId: MARKET_ID }.abi_encode())
        }),
        row("getOrderTpsl", getOrderTpslCall::SELECTOR, View, |ctx, _| {
            let id: [u8; 32] = ok(ctx, ALICE, &tpsl_input())[..32].try_into().unwrap();
            query(getOrderTpslCall { orderId: FixedBytes(id) }.abi_encode())
        }),
        row("getOpenOrders", getOpenOrdersCall::SELECTOR, View, |ctx, _| {
            rest_bid(ctx);
            query(getOpenOrdersCall { user: ALICE, marketId: MARKET_ID }.abi_encode())
        }),
        row("getBookPrices", getBookPricesCall::SELECTOR, View, |ctx, _| {
            rest_bid(ctx);
            query(getBookPricesCall { marketId: MARKET_ID, side: BUY }.abi_encode())
        }),
        row("getBookLevel", getBookLevelCall::SELECTOR, View, |ctx, _| {
            rest_bid(ctx);
            query(getBookLevelCall { marketId: MARKET_ID, side: BUY, price: BID }.abi_encode())
        }),
        row("getPosition", getPositionCall::SELECTOR, View, |_, _| {
            query(getPositionCall { user: ALICE, marketId: MARKET_ID }.abi_encode())
        }),
        row("getPositionRisk", getPositionRiskCall::SELECTOR, View, |_, _| {
            query(getPositionRiskCall { user: ALICE, marketId: MARKET_ID }.abi_encode())
        }),
        row("getAccountMargin", getAccountMarginCall::SELECTOR, View, |_, _| {
            query(getAccountMarginCall { user: ALICE, marketIds: vec![MARKET_ID] }.abi_encode())
        }),
        row("getApiKey", getApiKeyCall::SELECTOR, View, |_, _| {
            query(getApiKeyCall { user: ALICE, keyId: 0 }.abi_encode())
        }),
        row("getApiKeys", getApiKeysCall::SELECTOR, View, |_, _| {
            query(getApiKeysCall { user: ALICE }.abi_encode())
        }),
        row("getApiKeyPermissions", getApiKeyPermissionsCall::SELECTOR, View, |_, _| {
            query(getApiKeyPermissionsCall { user: ALICE, keyId: 0 }.abi_encode())
        }),
        row("getLiquidationQuarantine", getLiquidationQuarantineCall::SELECTOR, View, |_, _| {
            query(getLiquidationQuarantineCall { user: ALICE }.abi_encode())
        }),
        row("getInsuranceFund", getInsuranceFundCall::SELECTOR, View, |_, _| {
            query(getInsuranceFundCall {}.abi_encode())
        }),
        row("getAlgoOrder", getAlgoOrderCall::SELECTOR, View, |ctx, _| {
            let id = rest_algo(ctx);
            query(getAlgoOrderCall { algoId: FixedBytes(id) }.abi_encode())
        }),
        row("getOpenAlgoOrders", getOpenAlgoOrdersCall::SELECTOR, View, |ctx, _| {
            rest_algo(ctx);
            query(getOpenAlgoOrdersCall { user: ALICE, marketId: MARKET_ID }.abi_encode())
        }),
        row("getIndexPrice", getIndexPriceCall::SELECTOR, View, |ctx, _| {
            push_index(ctx, ENTRY_PRICE, 975);
            query(getIndexPriceCall { marketId: MARKET_ID }.abi_encode())
        }),
        row("getPriceStaleness", getPriceStalenessCall::SELECTOR, View, |_, _| {
            query(getPriceStalenessCall { marketId: MARKET_ID }.abi_encode())
        }),
        row("getIndexMode", getIndexModeCall::SELECTOR, View, |_, _| {
            query(getIndexModeCall { marketId: MARKET_ID }.abi_encode())
        }),
        row("getFundingState", getFundingStateCall::SELECTOR, View, |_, _| {
            query(getFundingStateCall { marketId: MARKET_ID }.abi_encode())
        }),
        row("getAveragePremiumIndex", getAveragePremiumIndexCall::SELECTOR, View, |_, _| {
            query(getAveragePremiumIndexCall { marketId: MARKET_ID }.abi_encode())
        }),
    ]
}

// ── the fixture ──────────────────────────────────────────────────────────────────────────────

/// `roles_fixture` (admin, ORACLE, MANAGER, market 1 at a $100 mark) plus GUARDIAN, the block clock
/// at [`T`], ALICE's healthy isolated long, the returned key registered as key 0 of ALICE and of
/// KEEPER (a flat account, for the margin-type rows), the test vault installed, and ALICE with
/// $100 on her spot balance, deposited through it. Every switch is off.
fn fixture() -> (TestCtx, SigningKey) {
    let mut ctx = roles_fixture();
    ctx.block.timestamp = U256::from(T);
    // v46 C: the market's mark is FRESH at the clock every cell runs at — re-stamped at `T` (the
    // fixture set it at the genesis block), so no row meets the stale-price guard. Its own matrix
    // is `stale_price_spec`.
    storage::save_mark_price(&mut ctx, MARKET_ID, ENTRY_PRICE).unwrap();
    for a in [GUARDIAN, STRANGER, VICTIM, WHALE] {
        JournalTr::load_account(ctx.journal_mut(), a).unwrap();
    }
    ok(&mut ctx, ADMIN, &setGuardianAddressCall { guardian: GUARDIAN }.abi_encode());
    seed_position_account(&mut ctx, ALICE, QTY, -ENTRY_VALUE, ALICE_MARGIN, 3, ALICE_WALLET);
    let sk = SigningKey::from_bytes(&[0x5e; 32]);
    for user in [ALICE, KEEPER] {
        let key = ApiKey::legacy(sk.verifying_key().to_bytes(), 0);
        storage::save_api_key(&mut ctx, user, 0, key).unwrap();
    }
    install_test_vault(&mut ctx);
    ok(&mut ctx, TEST_VAULT, &vault_deposit_input(ALICE, 100 * USDC));
    let _ = JournalTr::take_logs(ctx.journal_mut());
    (ctx, sk)
}

/// Throws the switches as GUARDIAN — the market's own status, the global one, the pause — and
/// checks what `getTradingStatus` reports.
fn throw(ctx: &mut TestCtx, market: u8, global: u8, paused: bool) {
    if market != 0 {
        let input = setMarketStatusCall { marketId: MARKET_ID, status: market };
        ok(ctx, GUARDIAN, &input.abi_encode());
    }
    if global != 0 {
        ok(ctx, GUARDIAN, &setGlobalStatusCall { status: global }.abi_encode());
    }
    if paused {
        ok(ctx, GUARDIAN, &setWithdrawalsPausedCall { paused: true }.abi_encode());
    }
    assert_eq!(trading_status(ctx), (market, global, market.max(global), paused));
}

// ── shell helpers ────────────────────────────────────────────────────────────────────────────

fn reason(out: &crate::PerpOutput) -> String {
    use alloy_sol_types::SolError as _;
    alloy_sol_types::Revert::abi_decode(&out.bytes)
        .map(|r| r.reason)
        .unwrap_or_else(|_| format!("<not an Error(string)>: {:?}", out.bytes))
}

/// A call that must succeed; returns its return data (its logs are drained).
fn ok(ctx: &mut TestCtx, caller: Address, input: &[u8]) -> Bytes {
    let out = run_perp_dex_call(input, GAS, caller, U256::ZERO, false, ctx)
        .expect("a call must succeed or revert cleanly, not hard-fail");
    assert!(!out.reverted, "unexpected revert: {}", reason(&out));
    let _ = JournalTr::take_logs(ctx.journal_mut());
    out.bytes
}

fn writes(ctx: &mut TestCtx) -> u64 {
    JournalTr::perp_write_count(ctx.journal_mut())
}

/// `(marketStatus, globalStatus, effectiveStatus, withdrawalsPaused)` of the test market.
fn trading_status(ctx: &mut TestCtx) -> (u8, u8, u8, bool) {
    trading_status_of(ctx, MARKET_ID)
}

fn trading_status_of(ctx: &mut TestCtx, market: u64) -> (u8, u8, u8, bool) {
    let input = getTradingStatusCall { marketId: market }.abi_encode();
    let out = run_perp_dex_call(&input, GAS, STRANGER, U256::ZERO, true, ctx).unwrap();
    assert!(!out.reverted, "{}", reason(&out));
    let r = getTradingStatusCall::abi_decode_returns(&out.bytes).unwrap();
    (r.marketStatus, r.globalStatus, r.effectiveStatus, r.withdrawalsPaused)
}

fn enc<V: serde::Serialize>(v: &V) -> Vec<u8> {
    perp_core::codec::encode(v).unwrap()
}

/// Everything a refused call could have moved, ENCODED: every actor's account, position, order
/// lists and conditionals, the book, the market, its price and funding state, the insurance fund,
/// the roles and the global switches. "Unchanged" means bit-identical.
fn world(ctx: &mut TestCtx) -> Vec<Vec<u8>> {
    let mut w = Vec::new();
    for u in [ALICE, KEEPER, MAKER, VICTIM, WHALE, ADMIN] {
        w.push(enc(&storage::load_account(ctx, u).unwrap()));
        w.push(enc(&storage::load_position(ctx, u, MARKET_ID).unwrap()));
        w.push(enc(&storage::load_buy_orders(ctx, u, MARKET_ID).unwrap()));
        w.push(enc(&storage::load_sell_orders(ctx, u, MARKET_ID).unwrap()));
        w.push(enc(&storage::load_user_algo_orders(ctx, u, MARKET_ID).unwrap()));
    }
    w.push(enc(&storage::load_bid_prices(ctx, MARKET_ID).unwrap()));
    w.push(enc(&storage::load_ask_prices(ctx, MARKET_ID).unwrap()));
    w.push(enc(&storage::load_market(ctx, MARKET_ID).unwrap()));
    w.push(enc(&storage::load_index_price_state(ctx, MARKET_ID).unwrap()));
    w.push(enc(&storage::load_funding_state(ctx, MARKET_ID).unwrap()));
    w.push(storage::load_insurance_fund(ctx).unwrap().to_be_bytes().to_vec());
    w.push(enc(&storage::load_global_trading_state(ctx).unwrap()));
    for a in [
        storage::load_admin(ctx).unwrap(),
        storage::load_guardian(ctx).unwrap(),
        storage::load_oracle(ctx).unwrap(),
        storage::load_market_manager(ctx).unwrap(),
        storage::load_vault(ctx).unwrap(),
    ] {
        w.push(a.to_vec());
    }
    w.push(enc(&storage::load_pending_admin(ctx).unwrap()));
    w.push(enc(&storage::load_pending_vault_change(ctx).unwrap()));
    w
}

// ── calldata and arrangements ────────────────────────────────────────────────────────────────

fn order_input(side: u8, price: u64, flags: u8) -> Vec<u8> {
    placeOrderCall {
        marketId: MARKET_ID,
        side,
        price,
        quantity: 1,
        orderType: 0,
        tif: 0,
        clientOrderId: FixedBytes::default(),
        flags,
    }
    .abi_encode()
}

fn cancel_input(id: [u8; 32]) -> Vec<u8> {
    cancelOrderCall { orderId: FixedBytes(id), marketId: MARKET_ID }.abi_encode()
}

fn algo_input() -> Vec<u8> {
    placeAlgoOrderCall {
        algoType: 0,
        marketId: MARKET_ID,
        side: SELL,
        orderType: AlgoOrderType::StopMarket as u8,
        triggerPrice: STOP,
        price: 0,
        quantity: 1,
        tif: 0,
        workingType: 0,
        clientAlgoId: FixedBytes::default(),
        flags: RO,
    }
    .abi_encode()
}

fn index_input(index: u64, ts: u64) -> Vec<u8> {
    updateIndexPriceCall { marketId: MARKET_ID, indexPrice: index, timestamp: ts }.abi_encode()
}

/// An accepted oracle push, while the market is normal.
fn push_index(ctx: &mut TestCtx, index: u64, ts: u64) {
    ok(ctx, ORACLE, &index_input(index, ts));
}

/// `[a plain BUY at BID, a reduce-only SELL at ASK]`.
fn batch_items() -> Vec<PlaceItem> {
    let item = |side, price, flags| PlaceItem {
        marketId: MARKET_ID,
        side,
        price,
        quantity: 1,
        orderType: 0,
        tif: 0,
        clientOrderId: FixedBytes([flags; 16]),
        flags,
    };
    vec![item(BUY, BID, 0), item(SELL, ASK, RO)]
}

/// ALICE's plain bid, rested while the market is normal; its id.
fn rest_bid(ctx: &mut TestCtx) -> [u8; 32] {
    ok(ctx, ALICE, &order_input(BUY, BID, 0))[..32].try_into().unwrap()
}

/// ALICE's plain bid for 2 of which MAKER has sold her 1; its id.
fn rest_half_filled_bid(ctx: &mut TestCtx) -> [u8; 32] {
    let bid = |quantity| placeOrderCall {
        marketId: MARKET_ID,
        side: BUY,
        price: BID,
        quantity,
        orderType: 0,
        tif: 0,
        clientOrderId: FixedBytes::default(),
        flags: 0,
    };
    let id = ok(ctx, ALICE, &bid(2).abi_encode())[..32].try_into().unwrap();
    ok(ctx, MAKER, &placeOrderCall { side: SELL, tif: 1, ..bid(1) }.abi_encode());
    assert_eq!(storage::load_order(ctx, &id).unwrap().unwrap().filled, 1);
    id
}

/// Where a `modifyOrder` row moves [`rest_bid`]'s order.
const MOVED_BID: u64 = BID - 100;

/// ALICE's `modifyOrder` of `id`; `[0, 0]` keeps its TP/SL.
fn modify_order_input(id: [u8; 32], price: u64, total: u64, [tp, sl]: [u64; 2]) -> Vec<u8> {
    modifyOrderCall {
        orderId: FixedBytes(id),
        price,
        totalQuantity: total,
        tpslMode: if tp == 0 { 0 } else { 3 },
        tpTriggerPrice: tp,
        slTriggerPrice: sl,
    }
    .abi_encode()
}

/// [`modify_order_input`], signed.
fn signed_modify_order(
    ctx: &TestCtx,
    sk: &SigningKey,
    id: [u8; 32],
    price: u64,
    total: u64,
    [tp, sl]: [u64; 2],
) -> Signed {
    let mode = if tp == 0 { 0 } else { 3 };
    let fields: [&[u8]; 10] = [
        ALICE.as_slice(),
        &id,
        &price.to_be_bytes(),
        &total.to_be_bytes(),
        &[mode],
        &tp.to_be_bytes(),
        &sl.to_be_bytes(),
        &T.to_be_bytes(),
        &RECV.to_be_bytes(),
        &[0],
    ];
    let signature = sign(ctx, sk, b"perpdex_v1_single_modify", &fields);
    let input = modifyOrderSignedCall {
        account: ALICE,
        orderId: FixedBytes(id),
        price,
        totalQuantity: total,
        tpslMode: mode,
        tpTriggerPrice: tp,
        slTriggerPrice: sl,
        timestamp: T,
        recvWindow: RECV,
        keyId: 0,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

/// The order `id` is live at `price` with these triggers.
fn assert_modified_order(ctx: &mut TestCtx, id: [u8; 32], price: u64, tpsl: [u64; 2]) {
    let o = storage::load_order(ctx, &id).unwrap().expect("the order is still the same order");
    assert_eq!((o.price, [o.attached.tp, o.attached.sl]), (price, tpsl));
}

/// ALICE's reduce-only stop, placed while the market is normal; its id.
fn rest_algo(ctx: &mut TestCtx) -> [u8; 32] {
    ok(ctx, ALICE, &algo_input())[..32].try_into().unwrap()
}

/// A sub-account of ALICE with $200 moved from her perp wallet into its own (the default 1x
/// leverage of a never-traded position asks the whole notional).
fn funded_sub(ctx: &mut TestCtx) -> Address {
    let ret = ok(ctx, ALICE, &createSubAccountCall { name: "desk".to_string() }.abi_encode());
    let sub = createSubAccountCall::abi_decode_returns(&ret).unwrap();
    let fund = internalTransferCall { to: sub, fromWallet: 1, toWallet: 1, amount: 200 * USDC };
    ok(ctx, ALICE, &fund.abi_encode());
    sub
}

/// The margin type KEEPER does NOT hold in force: switching to it is always a change.
fn other_margin_type(ctx: &mut TestCtx) -> u8 {
    let pos = storage::load_position(ctx, KEEPER, MARKET_ID).unwrap();
    match crate::margin::margin_type::effective_margin_type(&pos) {
        MarginType::Crossed => MarginType::Isolated.code(),
        MarginType::Isolated => MarginType::Crossed.code(),
    }
}

/// The order (or conditional) whose id an allowed placement returned is live, reduce-only as
/// `reduce_only` says.
fn assert_rests(ctx: &mut TestCtx, ret: &Bytes, reduce_only: bool) {
    let id: [u8; 32] = ret[..32].try_into().unwrap();
    let order = storage::load_order(ctx, &id).unwrap().expect("the placed order is live");
    assert_eq!(order.reduce_only, reduce_only, "its reduce-only flag");
}

/// [`assert_rests`] for `tpsl_input` / `signed_tpsl`: the triggers are on the order.
fn assert_rests_with_tpsl(ctx: &mut TestCtx, ret: &Bytes) {
    assert_rests(ctx, ret, false);
    let id: [u8; 32] = ret[..32].try_into().unwrap();
    let attached = storage::load_order(ctx, &id).unwrap().unwrap().attached;
    assert_eq!((attached.tp, attached.sl), (TP, SL));
}

fn assert_gone(ctx: &mut TestCtx, id: [u8; 32]) {
    assert!(storage::load_order(ctx, &id).unwrap().is_none(), "the cancelled order is gone");
}

/// A cancel-all of ALICE's book order `id` and conditional `algo` (her only orders): both gone,
/// and the return counts them, `(1, 1)`.
fn assert_all_cancelled(ctx: &mut TestCtx, ret: &Bytes, id: [u8; 32], algo: [u8; 32]) {
    let r = cancelAllOrdersCall::abi_decode_returns(ret).unwrap();
    assert_eq!((r.cancelledOrders, r.cancelledAlgoOrders), (1, 1));
    assert_gone(ctx, id);
    assert_gone(ctx, algo);
}

/// Every item a batch ACCEPTED rests on the book under the id its record carries, with the
/// item's reduce-only flag (`batch_items`: a plain BUY, then a reduce-only SELL).
fn assert_accepted_items_rest(ctx: &mut TestCtx, ret: &Bytes) {
    let statuses = batchPlaceOrdersCall::abi_decode_returns(ret).unwrap();
    for (i, r) in statuses.chunks(BATCH_STATUS_RECORD_LEN).enumerate() {
        if (r[0], r[33]) != ACCEPTED {
            continue;
        }
        let id: [u8; 32] = r[1..33].try_into().unwrap();
        let order = storage::load_order(ctx, &id).unwrap().expect("an accepted item rests");
        assert_eq!(order.reduce_only, i == 1, "item {i}'s reduce-only flag");
    }
}

const MODIFY_ALLOW: u8 = crate::interface::MODIFY_MODE_ALLOW_FAILURE;
const MODIFY_STOP: u8 = crate::interface::MODIFY_MODE_STOP_ON_FAILURE;

fn modify_input(id: [u8; 32], mode: u8) -> Vec<u8> {
    modifyOrdersCall { mode, cancelOrderIds: vec![FixedBytes(id)], newOrders: batch_items() }
        .abi_encode()
}

/// What an allowed modify did: its cancel landed (the id echoed, the order gone), and every new
/// order its place blob ACCEPTED rests (`assert_accepted_items_rest`'s rule).
fn assert_modified(ctx: &mut TestCtx, d: &Done<'_>, id: [u8; 32]) {
    let r = modifyOrdersCall::abi_decode_returns(d.ret).unwrap();
    assert_eq!(r.cancelStatuses.len(), BATCH_STATUS_RECORD_LEN);
    assert_eq!((r.cancelStatuses[0], r.cancelStatuses[33]), ACCEPTED, "the cancel landed");
    assert_eq!(&r.cancelStatuses[1..33], id.as_slice(), "its id echoed");
    assert_gone(ctx, id);
    for (i, rec) in r.placeStatuses.chunks(BATCH_STATUS_RECORD_LEN).enumerate() {
        if (rec[0], rec[33]) != ACCEPTED {
            continue;
        }
        let oid: [u8; 32] = rec[1..33].try_into().unwrap();
        let order = storage::load_order(ctx, &oid).unwrap().expect("an accepted item rests");
        assert_eq!(order.reduce_only, i == 1, "item {i}'s reduce-only flag");
    }
}

/// The leverage an allowed `setLeverage(+Signed)` row moves ALICE to (from 3x).
const NEW_LEVERAGE: u64 = 5;

/// `setMarginTiers` of one tier capped at `max_leverage` (maintenance derived).
fn margin_tiers_input(max_leverage: u32) -> Vec<u8> {
    setMarginTiersCall {
        marketId: MARKET_ID,
        lowerBounds: vec![0],
        maxLeverages: vec![max_leverage],
        maintMarginRatesPpm: vec![0],
        notionalCap: 0,
    }
    .abi_encode()
}

/// Opens the market's tier table to `max_leverage` (ADMIN, while normal): the default caps it at
/// ALICE's 3x, and an isolated position may only RAISE its leverage, so without this no allowed
/// `setLeverage` could change anything.
fn allow_leverage(ctx: &mut TestCtx, max_leverage: u64) {
    ok(ctx, ADMIN, &margin_tiers_input(u32::try_from(max_leverage).unwrap()));
}

fn assert_leverage(ctx: &mut TestCtx, leverage: u64) {
    assert_eq!(position(ctx, ALICE).leverage, leverage, "the leverage moved");
}

/// `(spot, perp wallet)` of `user`, in quote units.
fn balances(ctx: &mut TestCtx, user: Address) -> (i128, i128) {
    let a = storage::load_account(ctx, user).unwrap();
    let spot: U256 = a.usdc_balance.clone().into();
    (i128::try_from(spot).unwrap(), a.perp_wallet_balance)
}

/// ALICE's spot → perp (`to_perp`) or perp → spot transfer of 1 USDC moved both balances.
fn assert_moved(ctx: &mut TestCtx, before: (i128, i128), to_perp: bool) {
    let d = if to_perp { USDC as i128 } else { -(USDC as i128) };
    assert_eq!(balances(ctx, ALICE), (before.0 - d, before.1 + d), "the transfer moved 1 USDC");
}

/// A batch's `(tag, reason)` per item.
fn verdicts(ret: &Bytes) -> Vec<(u8, u8)> {
    records(&batchPlaceOrdersCall::abi_decode_returns(ret).unwrap())
}

/// A modify's `(tag, reason)` per NEW order (its place blob; v46 B).
fn modify_verdicts(ret: &Bytes) -> Vec<(u8, u8)> {
    records(&modifyOrdersCall::abi_decode_returns(ret).unwrap().placeStatuses)
}

fn records(statuses: &[u8]) -> Vec<(u8, u8)> {
    assert_eq!(statuses.len() % BATCH_STATUS_RECORD_LEN, 0);
    statuses.chunks(BATCH_STATUS_RECORD_LEN).map(|r| (r[0], r[33])).collect()
}

fn one_mark_event(logs: &[primitives::Log]) -> MarkPriceUpdated {
    let evs: Vec<MarkPriceUpdated> = logs
        .iter()
        .filter(|l| l.data.topics().first() == Some(&MarkPriceUpdated::SIGNATURE_HASH))
        .map(|l| MarkPriceUpdated::decode_raw_log(l.data.topics(), &l.data.data).unwrap())
        .collect();
    assert_eq!(evs.len(), 1, "exactly one MarkPriceUpdated per accepted push");
    evs.into_iter().next().unwrap()
}

// ── signed calldata ──────────────────────────────────────────────────────────────────────────

/// A signed calldata and the hash its replay marker is keyed on.
struct Signed {
    input: Vec<u8>,
    hash: [u8; 32],
}

/// `prefix || chainId || fields…`, signed by `sk`.
fn sign(ctx: &TestCtx, sk: &SigningKey, prefix: &[u8], fields: &[&[u8]]) -> Bytes {
    let len = prefix.len() + 8 + fields.iter().map(|f| f.len()).sum::<usize>();
    let mut msg = vec![0u8; len];
    let mut c = write_signed_header(&mut msg, prefix, ctx.chain_id());
    for f in fields {
        c = put(&mut msg, c, f);
    }
    assert_eq!(c, msg.len());
    sk.sign(&msg).to_bytes().to_vec().into()
}

fn signed(input: Vec<u8>, signature: &Bytes) -> Signed {
    Signed { input, hash: keccak256(signature.as_ref()).0 }
}

/// ALICE's signed GTC limit for 1.
fn signed_order(ctx: &TestCtx, sk: &SigningKey, side: u8, price: u64, flags: u8) -> Signed {
    let client = [0x0c; 16];
    let signature = sign(
        ctx,
        sk,
        b"perpdex_v1_order",
        &[
            ALICE.as_slice(),
            &MARKET_ID.to_be_bytes(),
            &[side],
            &price.to_be_bytes(),
            &1u64.to_be_bytes(),
            &[0, 0],
            &client,
            &T.to_be_bytes(),
            &RECV.to_be_bytes(),
            &[0, flags],
        ],
    );
    let input = placeOrderSignedCall {
        account: ALICE,
        marketId: MARKET_ID,
        side,
        price,
        quantity: 1,
        orderType: 0,
        tif: 0,
        clientOrderId: FixedBytes(client),
        timestamp: T,
        recvWindow: RECV,
        keyId: 0,
        flags,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

/// The take-profit and the stop-loss of an entry at [`BID`] (v47).
const TP: u64 = 10_500;
const SL: u64 = 9_000;

/// ALICE's GTC buy of 1 at [`BID`] with TP/SL (v47).
fn tpsl_input() -> Vec<u8> {
    placeOrderWithTpslCall {
        marketId: MARKET_ID,
        side: BUY,
        price: BID,
        quantity: 1,
        orderType: 0,
        tif: 0,
        clientOrderId: FixedBytes::default(),
        flags: 0,
        tpTriggerPrice: TP,
        slTriggerPrice: SL,
    }
    .abi_encode()
}

/// [`tpsl_input`], signed.
fn signed_tpsl(ctx: &TestCtx, sk: &SigningKey) -> Signed {
    let client = [0x0c; 16];
    let signature = sign(
        ctx,
        sk,
        b"perpdex_v1_tpsl_order",
        &[
            ALICE.as_slice(),
            &MARKET_ID.to_be_bytes(),
            &[BUY],
            &BID.to_be_bytes(),
            &1u64.to_be_bytes(),
            &[0, 0],
            &client,
            &TP.to_be_bytes(),
            &SL.to_be_bytes(),
            &T.to_be_bytes(),
            &RECV.to_be_bytes(),
            &[0, 0],
        ],
    );
    let input = placeOrderWithTpslSignedCall {
        account: ALICE,
        marketId: MARKET_ID,
        side: BUY,
        price: BID,
        quantity: 1,
        orderType: 0,
        tif: 0,
        clientOrderId: FixedBytes(client),
        tpTriggerPrice: TP,
        slTriggerPrice: SL,
        timestamp: T,
        recvWindow: RECV,
        keyId: 0,
        flags: 0,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

/// ALICE's signed modify (v46 B): cancel `id`, then place `batch_items()`.
fn signed_modify(ctx: &TestCtx, sk: &SigningKey, id: [u8; 32], mode: u8) -> Signed {
    let ids = vec![FixedBytes(id)];
    let orders = batch_items();
    let msg =
        crate::trading::modify_message(ctx.chain_id(), ALICE, 0, T, RECV, mode, &ids, &orders);
    let signature: Bytes = sk.sign(&msg).to_bytes().to_vec().into();
    let input = modifyOrdersSignedCall {
        account: ALICE,
        keyId: 0,
        timestamp: T,
        recvWindow: RECV,
        mode,
        cancelOrderIds: ids,
        newOrders: orders,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

fn signed_batch(ctx: &TestCtx, sk: &SigningKey) -> Signed {
    let orders = batch_items();
    let msg = crate::trading::batch_place_message(ctx.chain_id(), ALICE, 0, T, RECV, &orders);
    let signature: Bytes = sk.sign(&msg).to_bytes().to_vec().into();
    let input = batchPlaceOrdersSignedCall {
        account: ALICE,
        keyId: 0,
        timestamp: T,
        recvWindow: RECV,
        orders,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

fn signed_cancel(ctx: &TestCtx, sk: &SigningKey, id: [u8; 32]) -> Signed {
    let fields: [&[u8]; 6] = [
        ALICE.as_slice(),
        &id,
        &MARKET_ID.to_be_bytes(),
        &T.to_be_bytes(),
        &RECV.to_be_bytes(),
        &[0],
    ];
    let signature = sign(ctx, sk, b"perpdex_v1_cancel", &fields);
    let input = cancelOrderSignedCall {
        account: ALICE,
        orderId: FixedBytes(id),
        marketId: MARKET_ID,
        timestamp: T,
        recvWindow: RECV,
        keyId: 0,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

fn signed_batch_cancel(ctx: &TestCtx, sk: &SigningKey, id: [u8; 32]) -> Signed {
    let ids = vec![FixedBytes(id)];
    let msg = crate::trading::batch_cancel_message(ctx.chain_id(), ALICE, 0, T, RECV, &ids);
    let signature: Bytes = sk.sign(&msg).to_bytes().to_vec().into();
    let input = batchCancelOrdersSignedCall {
        account: ALICE,
        keyId: 0,
        timestamp: T,
        recvWindow: RECV,
        orderIds: ids,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

/// ALICE's signed reduce-only SELL STOP_MARKET for 1 at [`STOP`].
fn signed_algo(ctx: &TestCtx, sk: &SigningKey) -> Signed {
    let kind = AlgoOrderType::StopMarket as u8;
    let client = [0x0a; 16];
    let signature = sign(
        ctx,
        sk,
        b"perpdex_v1_algo",
        &[
            ALICE.as_slice(),
            &[0],
            &MARKET_ID.to_be_bytes(),
            &[SELL, kind],
            &STOP.to_be_bytes(),
            &0u64.to_be_bytes(),
            &1u64.to_be_bytes(),
            &[0, 0],
            &client,
            &[RO],
            &T.to_be_bytes(),
            &RECV.to_be_bytes(),
            &[0],
        ],
    );
    let input = placeAlgoOrderSignedCall {
        account: ALICE,
        algoType: 0,
        marketId: MARKET_ID,
        side: SELL,
        orderType: kind,
        triggerPrice: STOP,
        price: 0,
        quantity: 1,
        tif: 0,
        workingType: 0,
        clientAlgoId: FixedBytes(client),
        flags: RO,
        timestamp: T,
        recvWindow: RECV,
        keyId: 0,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

fn signed_algo_cancel(ctx: &TestCtx, sk: &SigningKey, id: [u8; 32]) -> Signed {
    let fields: [&[u8]; 6] = [
        ALICE.as_slice(),
        &id,
        &MARKET_ID.to_be_bytes(),
        &T.to_be_bytes(),
        &RECV.to_be_bytes(),
        &[0],
    ];
    let signature = sign(ctx, sk, b"perpdex_v1_algocancel", &fields);
    let input = cancelAlgoOrderSignedCall {
        account: ALICE,
        algoId: FixedBytes(id),
        marketId: MARKET_ID,
        timestamp: T,
        recvWindow: RECV,
        keyId: 0,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

/// ALICE's signed `cancelAllOrders(MARKET_ID)` (v44 V5a, prefix `perpdex_v1_mass_cancel`).
fn signed_cancel_all(ctx: &TestCtx, sk: &SigningKey) -> Signed {
    let fields: [&[u8]; 5] =
        [ALICE.as_slice(), &MARKET_ID.to_be_bytes(), &T.to_be_bytes(), &RECV.to_be_bytes(), &[0]];
    let signature = sign(ctx, sk, b"perpdex_v1_mass_cancel", &fields);
    let input = cancelAllOrdersSignedCall {
        account: ALICE,
        marketId: MARKET_ID,
        timestamp: T,
        recvWindow: RECV,
        keyId: 0,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

/// ALICE's signed `setLeverage(MARKET_ID, leverage)`.
fn signed_leverage(ctx: &TestCtx, sk: &SigningKey, leverage: u64) -> Signed {
    let fields: [&[u8]; 6] = [
        ALICE.as_slice(),
        &MARKET_ID.to_be_bytes(),
        &leverage.to_be_bytes(),
        &T.to_be_bytes(),
        &RECV.to_be_bytes(),
        &[0],
    ];
    let signature = sign(ctx, sk, b"perpdex_v1_leverage", &fields);
    let input = setLeverageSignedCall {
        account: ALICE,
        marketId: MARKET_ID,
        leverage,
        timestamp: T,
        recvWindow: RECV,
        keyId: 0,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

/// KEEPER's signed `setMarginType(MARKET_ID, margin_type)`.
fn signed_margin_type(ctx: &TestCtx, sk: &SigningKey, margin_type: u8) -> Signed {
    let fields: [&[u8]; 6] = [
        KEEPER.as_slice(),
        &MARKET_ID.to_be_bytes(),
        &[margin_type],
        &T.to_be_bytes(),
        &RECV.to_be_bytes(),
        &[0],
    ];
    let signature = sign(ctx, sk, b"perpdex_v1_margintype", &fields);
    let input = setMarginTypeSignedCall {
        account: KEEPER,
        marketId: MARKET_ID,
        marginType: margin_type,
        timestamp: T,
        recvWindow: RECV,
        keyId: 0,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

/// ALICE's signed 1 USDC transfer, spot → perp (`to_perp`) or perp → spot.
fn signed_transfer(ctx: &TestCtx, sk: &SigningKey, to_perp: bool) -> Signed {
    let fields: [&[u8]; 5] =
        [ALICE.as_slice(), &USDC.to_be_bytes(), &T.to_be_bytes(), &RECV.to_be_bytes(), &[0]];
    let prefix: &[u8] = if to_perp { b"perpdex_v1_xfer_to" } else { b"perpdex_v1_xfer_from" };
    let signature = sign(ctx, sk, prefix, &fields);
    let input = if to_perp {
        transferToPerpSignedCall {
            account: ALICE,
            amount: USDC,
            timestamp: T,
            recvWindow: RECV,
            keyId: 0,
            signature: signature.clone(),
        }
        .abi_encode()
    } else {
        transferFromPerpSignedCall {
            account: ALICE,
            amount: USDC,
            timestamp: T,
            recvWindow: RECV,
            keyId: 0,
            signature: signature.clone(),
        }
        .abi_encode()
    };
    signed(input, &signature)
}

/// ALICE's key 0 revoking itself (v46 A2).
fn signed_key_revoke(ctx: &TestCtx, sk: &SigningKey) -> Signed {
    let fields: [&[u8]; 4] = [ALICE.as_slice(), &T.to_be_bytes(), &RECV.to_be_bytes(), &[0]];
    let signature = sign(ctx, sk, b"perpdex_v1_key_revoke", &fields);
    let input = revokeApiKeySignedCall {
        account: ALICE,
        timestamp: T,
        recvWindow: RECV,
        keyId: 0,
        signature: signature.clone(),
    }
    .abi_encode();
    signed(input, &signature)
}

/// ALICE's signed `addPositionMargin` (`add`) or `removePositionMargin` of 1 USDC (v46 A1).
fn signed_position_margin(ctx: &TestCtx, sk: &SigningKey, add: bool) -> Signed {
    let fields: [&[u8]; 6] = [
        ALICE.as_slice(),
        &MARKET_ID.to_be_bytes(),
        &USDC.to_be_bytes(),
        &T.to_be_bytes(),
        &RECV.to_be_bytes(),
        &[0],
    ];
    let prefix: &[u8] = if add { b"perpdex_v1_margin_add" } else { b"perpdex_v1_margin_remove" };
    let signature = sign(ctx, sk, prefix, &fields);
    let input = if add {
        addPositionMarginSignedCall {
            account: ALICE,
            marketId: MARKET_ID,
            amount: USDC,
            timestamp: T,
            recvWindow: RECV,
            keyId: 0,
            signature: signature.clone(),
        }
        .abi_encode()
    } else {
        removePositionMarginSignedCall {
            account: ALICE,
            marketId: MARKET_ID,
            amount: USDC,
            timestamp: T,
            recvWindow: RECV,
            keyId: 0,
            signature: signature.clone(),
        }
        .abi_encode()
    };
    signed(input, &signature)
}

// ── §9 the rule table ────────────────────────────────────────────────────────────────────────

/// One cell: a fresh fixture, the row's arrangement on a normal market, the switches, the call.
fn run_cell(row: &Row, (market, global, how): (u8, u8, &str), paused: bool) {
    let label = format!("{} | {how}, withdrawals paused: {paused}", row.name);
    let (mut ctx, sk) = fixture();
    let act = (row.arrange)(&mut ctx, &sk);
    assert_eq!(act.input[..4], row.selector, "[{label}] the call is not the row's selector");
    throw(&mut ctx, market, global, paused);
    let effective = market.max(global);
    let is_view = matches!(row.rule, Rule::View);

    let _ = JournalTr::take_logs(ctx.journal_mut());
    let before = world(&mut ctx);
    let w0 = writes(&mut ctx);
    if let Some(hash) = act.burns {
        assert!(!storage::is_signature_seen(&mut ctx, &hash).unwrap(), "[{label}] seen before");
    }
    let out = run_perp_dex_call(&act.input, GAS, act.caller, U256::ZERO, is_view, &mut ctx)
        .unwrap_or_else(|e| panic!("[{label}] hard failure: {e:?}"));
    let logs = JournalTr::take_logs(ctx.journal_mut());
    let wrote = writes(&mut ctx) - w0;

    match want(row.rule, effective, paused) {
        Want::Refused(text) => {
            assert!(out.reverted, "[{label}] expected the refusal `{text}`, the call succeeded");
            assert_eq!(reason(&out), text, "[{label}]");
            assert!(logs.is_empty(), "[{label}] a refusal logged");
            assert!(world(&mut ctx) == before, "[{label}] a refusal moved stored state");
            match act.burns {
                // A move is refused with the order taken out, and rolled back (`world` above).
                None if row.name.starts_with("modifyOrder (move") => {}
                // Unsigned: refused before its first write.
                None => assert_eq!(wrote, 0, "[{label}] a refusal wrote"),
                // Signed: the signature is spent (the burn precedes every refusal that can lift),
                // and nothing else moved.
                Some(hash) => assert!(
                    storage::is_signature_seen(&mut ctx, &hash).unwrap(),
                    "[{label}] the refused signature was not spent"
                ),
            }
        }
        Want::Ok => {
            assert!(!out.reverted, "[{label}] expected success, got `{}`", reason(&out));
            let done = Done { ret: &out.bytes, logs: &logs, writes: wrote, effective };
            match &act.then {
                Some(check) => check(&mut ctx, &done),
                None => assert!(is_view, "[{label}] an allowed row must check its effect"),
            }
        }
        Want::Items(items) => {
            assert!(!out.reverted, "[{label}] the batch reverted: {}", reason(&out));
            let got = if matches!(row.rule, Rule::Modify(_)) {
                modify_verdicts(&out.bytes)
            } else {
                verdicts(&out.bytes)
            };
            assert_eq!(got, items.to_vec(), "[{label}] the per-item verdicts");
            // (A modify's cancel writes whatever its new orders meet.)
            if items == [R_HALTED, R_HALTED]
                && act.burns.is_none()
                && matches!(row.rule, Rule::BatchPlace)
            {
                assert_eq!(wrote, 0, "[{label}] an all-refused batch wrote");
            }
            let done = Done { ret: &out.bytes, logs: &logs, writes: wrote, effective };
            let check = act.then.as_ref().unwrap_or_else(|| panic!("[{label}] no effect check"));
            check(&mut ctx, &done);
        }
    }
}

/// **§9 "规则表测试": every selector × every effective status (normal, reduce-only, halted — the
/// last two reached through the market's own status and through the global one) × the withdrawal
/// pause, allowed or refused with the exact text.** The table is checked against the shell's
/// selector table first: same selector set, views exactly the static selectors.
#[test]
fn every_selector_follows_the_spec_rule_table() {
    let table = spec_table();
    let names: BTreeSet<&str> = table.iter().map(|r| r.name).collect();
    assert_eq!(names.len(), table.len(), "duplicate row name");
    let ours: BTreeSet<[u8; 4]> = table.iter().map(|r| r.selector).collect();
    let shell: BTreeSet<[u8; 4]> = crate::tests::fork_table::latest_selectors().collect();
    assert_eq!(
        ours, shell,
        "the shell's selector table and the spec's rule table differ — classify the new selector \
         here (spec §4) before it ships"
    );
    // 91 selectors (the vault round: −deposit −withdraw +vaultDeposit +vaultWithdraw +initVault
    // +getVaultAddress, then +proposeVaultChange +cancelVaultChange +executeVaultChange
    // +getPendingVaultChange +acceptAdmin +getPendingAdmin, then −withdrawInsuranceFund
    // +proposeInsuranceFundWithdrawal +cancelInsuranceFundWithdrawal
    // +executeInsuranceFundWithdrawal +getPendingInsuranceFundWithdrawal, then the freeze round's
    // +setMarketFeeRates +getMarketFeeRates +getEffectiveFeeRates +setFeeRecipient
    // +getFeeRecipient +setWithdrawalLimit +getWithdrawalLimit +getOpenInterest, then v44's
    // +getPriceBand +getPendingAdminTransfer +setMarketMinNotional +getMarketMinNotional
    // +cancelAllOrders +cancelAllOrdersSigned +cancelMarketOrders); placeOrder and placeOrderSigned
    // twice (plain and reduce-only); then v46 A1's +addPositionMarginSigned
    // +removePositionMarginSigned; then v46 A2's +revokeApiKeySigned; then v46 B's +modifyOrders
    // +modifyOrdersSigned, each twice (ALLOW_FAILURE and STOP_ON_FAILURE); then v46 D's
    // +registerApiKeyWithPermissions +getApiKeyPermissions; then v46 E's +rearmLiquidation
    // +getLiquidationQuarantine; then v46 C's +getPriceStaleness; then v47's +placeOrderWithTpsl
    // +placeOrderWithTpslSigned +getOrderTpsl +updateIndexPrices, and +modifyOrder in four rows and
    // +modifyOrderSigned in three.
    assert_eq!((shell.len(), table.len()), (122, 131));
    for r in &table {
        let is_static = selectors_map()[&r.selector].1;
        assert_eq!(matches!(r.rule, Rule::View), is_static, "{}: view iff static", r.name);
    }

    for row in &table {
        for cell in CELLS {
            for paused in [false, true] {
                run_cell(row, cell, paused);
            }
        }
    }
}

/// The verdict function itself, cell by cell for the gated rules — so a slip in [`want`] cannot
/// silently relax the table above.
#[test]
fn the_verdicts_are_the_spec_section_4_table() {
    use Rule::*;
    use Want::{Items, Ok as Yes, Refused as No};
    let t = "t";
    for paused in [false, true] {
        // `[normal, reduce-only, halted]`.
        let w = |rule| [0, 1, 2].map(|effective| want(rule, effective, paused));
        assert_eq!(w(PlainOrder), [Yes, No(E_REDUCE_ONLY), No(E_HALTED)]);
        assert_eq!(w(ReduceOnlyOrder), [Yes, Yes, No(E_HALTED)]);
        assert_eq!(w(HaltRefuses(t)), [Yes, Yes, No(t)]);
        assert_eq!(w(OnlyWhenHalted(t)), [No(t), No(t), Yes]);
        assert_eq!(
            w(BatchPlace),
            [
                Items([ACCEPTED, ACCEPTED]),
                Items([R_REDUCE_ONLY, ACCEPTED]),
                Items([R_HALTED, R_HALTED]),
            ]
        );
        assert_eq!(w(Modify(None)), w(BatchPlace), "a modify's new orders are batch items");
        assert_eq!(w(Modify(Some(("h", "r")))), [Yes, No("r"), No("h")]);
        for rule in [Unaffected, View, OraclePush, BookPush, Drain] {
            assert_eq!(w(rule), [Yes, Yes, Yes], "{rule:?}");
        }
        assert_eq!(w(AlwaysRefused(t)), [No(t), No(t), No(t)]);
        let pause = if paused { No(t) } else { Yes };
        assert_eq!(w(PauseRefuses(t)), [pause, pause, pause]);
    }
    assert_eq!((R_HALTED.1, R_REDUCE_ONLY.1), (17, 36), "the batch reason codes (spec §6)");
}

// ── §6 the ABI delta ─────────────────────────────────────────────────────────────────────────

/// **The ABI delta a backend consumes, pinned literally** (spec §6). The selectors and topic0s are
/// keccak256 of the canonical signatures computed OUTSIDE this codebase (an independent Keccak-256
/// implementation), so a signature drifting in `interface.rs` fails here rather than passing
/// because the test and the engine share `sol!`. `updateMarket` and `MarketUpdated` moved (the
/// `bool active` is gone); `getMarket` kept its selector, its return changing `bool active` to
/// `uint8 status` in place.
#[test]
fn the_abi_delta_is_pinned() {
    use crate::interface::IPerpDex::MarketUpdated;
    use primitives::hex;
    for (name, got, want) in [
        ("setGuardianAddress(address)", setGuardianAddressCall::SELECTOR, hex!("dbe0090c")),
        ("getGuardianAddress()", getGuardianAddressCall::SELECTOR, hex!("5c51bc73")),
        ("setMarketStatus(uint64,uint8)", setMarketStatusCall::SELECTOR, hex!("be538ea9")),
        ("setGlobalStatus(uint8)", setGlobalStatusCall::SELECTOR, hex!("24b62cd0")),
        ("setWithdrawalsPaused(bool)", setWithdrawalsPausedCall::SELECTOR, hex!("b6737162")),
        ("getTradingStatus(uint64)", getTradingStatusCall::SELECTOR, hex!("6131f56c")),
        // Was 0xddfaba62 with `bool active` after `priceUpdateInterval`.
        ("updateMarket(…11 args)", updateMarketCall::SELECTOR, hex!("88a6a3ad")),
        ("getMarket(uint64)", getMarketCall::SELECTOR, hex!("6e919cda")),
    ] {
        assert_eq!(got, want, "{name}");
    }
    for (name, got, want) in [
        (
            "GuardianUpdated(address,address)",
            GuardianUpdated::SIGNATURE_HASH,
            hex!("064d28d3d3071c5cbc271a261c10c2f0f0d9e319390397101aa0eb23c6bad909"),
        ),
        (
            "MarketStatusChanged(uint64,uint8,uint8,address)",
            MarketStatusChanged::SIGNATURE_HASH,
            hex!("dc2b80bdcb5c8cfc6fa145c7621b429afab7efa34c0b8f3989c3689b19ce4a7a"),
        ),
        (
            "GlobalStatusChanged(uint8,uint8,address)",
            GlobalStatusChanged::SIGNATURE_HASH,
            hex!("5123db52dab9d14d3f21f98187e0dc1d752f03f7bae65d26465d5887760a35d7"),
        ),
        (
            "WithdrawalsPausedChanged(bool,address)",
            WithdrawalsPausedChanged::SIGNATURE_HASH,
            hex!("0f9cf859d80c476fbc40cb0c80336de77a630042839a7c8f4601f8383e6ca869"),
        ),
        // Was 0xc69fee7e…fbd8 with `bool active`.
        (
            "MarketUpdated(…11 fields)",
            MarketUpdated::SIGNATURE_HASH,
            hex!("9a76423edf6d0e1481a4d325801a7df78462c787363dbf47f3d2ce0c39fb5601"),
        ),
    ] {
        assert_eq!(got.0, want, "{name}");
    }
}

/// **The custody-vault ABI delta, pinned literally** (`docs/perpdex-vault-custody-spec.md` §3;
/// `cast sig` / `cast sig-event`, outside this codebase). `Deposit` / `Withdraw` keep their topic0
/// (now emitted by `vaultDeposit` / `vaultWithdraw`), and the deleted `deposit(uint256)` /
/// `withdraw(uint256)` are no longer routed.
#[test]
fn the_vault_abi_delta_is_pinned() {
    use primitives::hex;
    for (name, got, want) in [
        ("vaultDeposit(address,uint256)", vaultDepositCall::SELECTOR, hex!("042bbe3a")),
        ("vaultWithdraw(address,uint256)", vaultWithdrawCall::SELECTOR, hex!("0fe31eb1")),
        ("initVault(address)", initVaultCall::SELECTOR, hex!("2ebe3fbb")),
        ("getVaultAddress()", getVaultAddressCall::SELECTOR, hex!("65cacaa4")),
        ("proposeVaultChange(address)", proposeVaultChangeCall::SELECTOR, hex!("8e6708de")),
        ("cancelVaultChange()", cancelVaultChangeCall::SELECTOR, hex!("a9772f03")),
        ("executeVaultChange()", executeVaultChangeCall::SELECTOR, hex!("a775945d")),
        ("getPendingVaultChange()", getPendingVaultChangeCall::SELECTOR, hex!("2ca6348f")),
        // `transferAdmin` keeps its selector (its meaning became "nominate").
        ("transferAdmin(address)", transferAdminCall::SELECTOR, hex!("75829def")),
        ("acceptAdmin()", acceptAdminCall::SELECTOR, hex!("0e18b681")),
        ("getPendingAdmin()", getPendingAdminCall::SELECTOR, hex!("d0468156")),
    ] {
        assert_eq!(got, want, "{name}");
        assert!(selectors_map().contains_key(&got), "{name} is not routed");
    }
    let gone_selectors =
        [("deposit(uint256)", hex!("b6b55f25")), ("withdraw(uint256)", hex!("2e1a7d4d"))];
    for (name, gone) in gone_selectors {
        assert!(!selectors_map().contains_key(&gone), "{name} is still routed");
    }
    for (name, got, want) in [
        (
            "VaultChanged(address,address)",
            VaultChanged::SIGNATURE_HASH,
            hex!("16e2accad9173abff57b295b56993ec5d86b3cbf791fea02f02a6616463754ea"),
        ),
        (
            "Deposit(address,uint256)",
            Deposit::SIGNATURE_HASH,
            hex!("e1fffcc4923d04b559f4d29a8bfc6cda04eb5b0d3c460751c2402c5c5cc9109c"),
        ),
        (
            "Withdraw(address,uint256)",
            Withdraw::SIGNATURE_HASH,
            hex!("884edad9ce6fa2440d8a54cc123490eb96d2768479d49ff9c7366125a9424364"),
        ),
        (
            "VaultChangeProposed(address,address,uint64,uint64)",
            VaultChangeProposed::SIGNATURE_HASH,
            hex!("9a8f59d095399aecf1dec78f6c59600483c9095a3edc7fcbb0b27d1b18544b3b"),
        ),
        (
            "VaultChangeCancelled(address,address)",
            VaultChangeCancelled::SIGNATURE_HASH,
            hex!("50ccaeb9129ed14d988cbaf2c15832e548440dc13da59c0f9980727afc5c877b"),
        ),
        (
            "AdminTransferStarted(address,address)",
            AdminTransferStarted::SIGNATURE_HASH,
            hex!("e5cd1c804f1c9cc6d7009e4c0fb532f0e2d8863524c3323a6b3790c3f80bf25c"),
        ),
        // Unchanged; now emitted by `acceptAdmin`.
        (
            "AdminTransferred(address,address)",
            AdminTransferred::SIGNATURE_HASH,
            hex!("f8ccb027dfcd135e000e9d45e6cc2d662578a8825d4c45b5e32e0adf67e79ec6"),
        ),
    ] {
        assert_eq!(got.0, want, "{name}");
    }
    // Q8 gas, Q-static: the custody calls 40_000, the admin-side calls 30_000, the getters 5_000
    // views.
    for (name, sel, want) in [
        ("vaultDeposit", vaultDepositCall::SELECTOR, (40_000, false)),
        ("vaultWithdraw", vaultWithdrawCall::SELECTOR, (40_000, false)),
        ("initVault", initVaultCall::SELECTOR, (30_000, false)),
        ("getVaultAddress", getVaultAddressCall::SELECTOR, (5_000, true)),
        ("proposeVaultChange", proposeVaultChangeCall::SELECTOR, (30_000, false)),
        ("cancelVaultChange", cancelVaultChangeCall::SELECTOR, (30_000, false)),
        ("executeVaultChange", executeVaultChangeCall::SELECTOR, (30_000, false)),
        ("getPendingVaultChange", getPendingVaultChangeCall::SELECTOR, (5_000, true)),
        ("transferAdmin", transferAdminCall::SELECTOR, (30_000, false)),
        ("acceptAdmin", acceptAdminCall::SELECTOR, (30_000, false)),
        ("getPendingAdmin", getPendingAdminCall::SELECTOR, (5_000, true)),
    ] {
        assert_eq!(selectors_map()[&sel], want, "{name}");
        assert!(!crate::call::is_signed_selector(sel), "{name} must stay callable by a contract");
    }
}

/// **The insurance-fund ABI delta, pinned literally** (`docs/perpdex-vault-custody-spec.md` §11.2,
/// §12.2; `cast sig` / `cast sig-event`, outside this codebase): the four withdrawal selectors and
/// three events, `InsuranceFundChanged`'s new topic0 (`newBalance` is `int128`), the unchanged
/// `getInsuranceFund` selector and `InsuranceFundDepleted` topic0, the deleted
/// `withdrawInsuranceFund(uint64)` no longer routed, and the gas / static flags of §12.2.
#[test]
fn the_insurance_fund_abi_delta_is_pinned() {
    use crate::interface::IPerpDex::getInsuranceFundCall;
    use primitives::hex;
    for (name, got, want) in [
        (
            "proposeInsuranceFundWithdrawal(uint64)",
            proposeInsuranceFundWithdrawalCall::SELECTOR,
            hex!("1636b970"),
        ),
        (
            "cancelInsuranceFundWithdrawal()",
            cancelInsuranceFundWithdrawalCall::SELECTOR,
            hex!("bbe7662f"),
        ),
        (
            "executeInsuranceFundWithdrawal()",
            executeInsuranceFundWithdrawalCall::SELECTOR,
            hex!("930f5d28"),
        ),
        (
            "getPendingInsuranceFundWithdrawal()",
            getPendingInsuranceFundWithdrawalCall::SELECTOR,
            hex!("4b77e71f"),
        ),
        // Unchanged: its return word moved from `uint128` to `int128`.
        ("getInsuranceFund()", getInsuranceFundCall::SELECTOR, hex!("158626f7")),
    ] {
        assert_eq!(got, want, "{name}");
        assert!(selectors_map().contains_key(&got), "{name} is not routed");
    }
    assert!(
        !selectors_map().contains_key(&hex!("53b0f02a")),
        "withdrawInsuranceFund(uint64) is still routed"
    );
    for (name, got, want) in [
        (
            "InsuranceFundWithdrawalProposed(uint64,uint64,uint64)",
            InsuranceFundWithdrawalProposed::SIGNATURE_HASH,
            hex!("0cbed2284386b7dbfb6f90eba7b9f65448af6d2dad02b51ac99f1cecadd09702"),
        ),
        (
            "InsuranceFundWithdrawalCancelled(uint64,address)",
            InsuranceFundWithdrawalCancelled::SIGNATURE_HASH,
            hex!("c249f659fea36175f53c0d5b927ba124eb904d8041ba998acb5b0e09e985b52d"),
        ),
        (
            "InsuranceFundWithdrawalExecuted(address,uint64)",
            InsuranceFundWithdrawalExecuted::SIGNATURE_HASH,
            hex!("9b906f0bbff134c2535c500678e0986a195058c63c9be7f72b675e489eb59075"),
        ),
        // Was 0x97a40c1d…3f27d9 with `uint128 newBalance`.
        (
            "InsuranceFundChanged(int64,int128)",
            InsuranceFundChanged::SIGNATURE_HASH,
            hex!("fd87ccdfb75498130b03b05cbe2bc825c8e0f9170d19c02804205772c76fed1a"),
        ),
        // Unchanged (its meaning changed, Q22).
        (
            "InsuranceFundDepleted(uint64,uint64)",
            InsuranceFundDepleted::SIGNATURE_HASH,
            hex!("ee9ffdc720c3461d0a855a2d3b5de6d87a299e6cdad09807a9558d5a391bd3ba"),
        ),
    ] {
        assert_eq!(got.0, want, "{name}");
    }
    // §12.2 gas and static flags; none signed, so a contract (a multisig) may call them.
    for (name, sel, want) in [
        ("proposeIFW", proposeInsuranceFundWithdrawalCall::SELECTOR, (30_000, false)),
        ("cancelIFW", cancelInsuranceFundWithdrawalCall::SELECTOR, (30_000, false)),
        ("executeIFW", executeInsuranceFundWithdrawalCall::SELECTOR, (40_000, false)),
        ("getPendingIFW", getPendingInsuranceFundWithdrawalCall::SELECTOR, (5_000, true)),
        ("getInsuranceFund", getInsuranceFundCall::SELECTOR, (5_000, true)),
    ] {
        assert_eq!(selectors_map()[&sel], want, "{name}");
        assert!(!crate::call::is_signed_selector(sel), "{name} must stay callable by a contract");
    }
}

/// **The freeze round's ABI delta (D1 market default fee rates, D5 fee recipient), pinned
/// literally** (`docs/perpdex-freeze-round-spec.md` §3; keccak256 computed OUTSIDE this codebase,
/// ethers v6 `id()`): five selectors and two topic0s, the gas / static flags (Q9, Q36), none signed
/// (Q38: a multisig may CALL them) and none whitelisted for `asSubAccount` (pinned by the
/// sub-account spec table). Plus the event SHAPES — which words are topics — built by hand.
#[test]
fn the_freeze_round_fee_abi_delta_is_pinned() {
    use primitives::{hex, LogData, B256};
    for (name, got, want, gas) in [
        (
            "setMarketFeeRates(uint64,uint64,uint64)",
            setMarketFeeRatesCall::SELECTOR,
            hex!("0b288817"),
            (50_000, false),
        ),
        (
            "getMarketFeeRates(uint64)",
            getMarketFeeRatesCall::SELECTOR,
            hex!("7e812805"),
            (5_000, true),
        ),
        (
            "getEffectiveFeeRates(address,uint64)",
            getEffectiveFeeRatesCall::SELECTOR,
            hex!("03ef895b"),
            (5_000, true),
        ),
        (
            "setFeeRecipient(address)",
            setFeeRecipientCall::SELECTOR,
            hex!("e74b981b"),
            (30_000, false),
        ),
        ("getFeeRecipient()", getFeeRecipientCall::SELECTOR, hex!("4ccb20c0"), (5_000, true)),
    ] {
        assert_eq!(got, want, "{name}");
        assert_eq!(selectors_map()[&got], gas, "{name}: gas / static");
        assert!(!crate::call::is_signed_selector(got), "{name} must stay callable by a contract");
    }
    for (name, got, want) in [
        (
            "MarketFeeRatesUpdated(uint64,uint64,uint64,address)",
            MarketFeeRatesUpdated::SIGNATURE_HASH,
            hex!("b093e4adc725d78e06efd58fed88e8f1846d2671847390220e678125364be261"),
        ),
        (
            "FeeRecipientUpdated(address,address)",
            FeeRecipientUpdated::SIGNATURE_HASH,
            hex!("aaebcf1bfa00580e41d966056b48521fa9f202645c86d4ddf28113e617c1b1d3"),
        ),
    ] {
        assert_eq!(got.0, want, "{name}");
    }
    // The shapes: `marketId` and `by` indexed, the two rates data; both recipients indexed.
    use alloy_primitives::IntoLogData;
    let (a, b) = (
        address!("a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1"),
        address!("b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2"),
    );
    let addr = |x: Address| B256::left_padding_from(x.as_slice());
    let uint = |v: u64| B256::from(U256::from(v));
    let words = |ws: &[B256]| ws.iter().flat_map(|w| w.0).collect::<Vec<u8>>();
    let event = |name: &str, log: LogData, topics: &[B256], data: &[B256]| {
        assert_eq!(log.topics(), topics, "{name}: topics (indexed parameters)");
        assert_eq!(log.data.as_ref(), words(data).as_slice(), "{name}: data words");
    };
    event(
        "MarketFeeRatesUpdated",
        MarketFeeRatesUpdated { marketId: 7, makerFeePpm: 200, takerFeePpm: 500, by: a }
            .to_log_data(),
        &[MarketFeeRatesUpdated::SIGNATURE_HASH, uint(7), addr(a)],
        &[uint(200), uint(500)],
    );
    event(
        "FeeRecipientUpdated",
        FeeRecipientUpdated { previousRecipient: a, newRecipient: b }.to_log_data(),
        &[FeeRecipientUpdated::SIGNATURE_HASH, addr(a), addr(b)],
        &[],
    );
    // The getters' return words: `getMarketFeeRates` two `uint64`; `getEffectiveFeeRates` an
    // `int64` maker rate — a rebate's negative rate sign-extended over the whole word — and a
    // `uint64` taker rate; `getFeeRecipient` two address words, `stored` first, then `effective`
    // (unset here: stored 0, effective the admin).
    use crate::interface::IPerpDex::{
        getEffectiveFeeRatesReturn, getFeeRecipientReturn, getMarketFeeRatesReturn,
    };
    let ret = getMarketFeeRatesCall::abi_encode_returns(&getMarketFeeRatesReturn {
        makerFeePpm: 200,
        takerFeePpm: 500,
    });
    assert_eq!(ret, words(&[uint(200), uint(500)]), "getMarketFeeRates");
    let ret = getEffectiveFeeRatesCall::abi_encode_returns(&getEffectiveFeeRatesReturn {
        makerFeePpm: -50,
        takerFeePpm: 500,
    });
    let minus_50 = B256::from(U256::MAX - U256::from(49u64));
    assert_eq!(ret, words(&[minus_50, uint(500)]), "getEffectiveFeeRates");
    let ret = getFeeRecipientCall::abi_encode_returns(&getFeeRecipientReturn {
        stored: Address::ZERO,
        effective: b,
    });
    assert_eq!(ret, words(&[addr(Address::ZERO), addr(b)]), "getFeeRecipient");
    let back = getFeeRecipientCall::abi_decode_returns(&words(&[addr(a), addr(b)])).unwrap();
    assert_eq!((back.stored, back.effective), (a, b), "getFeeRecipient: stored, then effective");
    assert_eq!(
        getFeeRecipientCall::SIGNATURE,
        "getFeeRecipient()",
        "the selector ignores the return types: still 0x4ccb20c0"
    );
}

/// **The freeze round's ABI delta for D2 (the global withdrawal limit) and D3 (open interest),
/// pinned literally** (`docs/perpdex-freeze-round-spec.md` §3; keccak256 computed OUTSIDE this
/// codebase, ethers v6 `id()`): three selectors and one topic0, the gas / static flags (Q20, Q25:
/// `vaultWithdraw` keeps its 40_000), none signed (Q38) and none whitelisted for `asSubAccount`
/// (the sub-account spec table). Plus the event's SHAPE (no indexed parameter: both limits are
/// data) and the getters' return words.
#[test]
fn the_freeze_round_limit_and_oi_abi_delta_is_pinned() {
    use primitives::{hex, B256};
    for (name, got, want, gas) in [
        (
            "setWithdrawalLimit(uint128)",
            setWithdrawalLimitCall::SELECTOR,
            hex!("39033e81"),
            (30_000, false),
        ),
        (
            "getWithdrawalLimit()",
            getWithdrawalLimitCall::SELECTOR,
            hex!("b73dfadd"),
            (5_000, true),
        ),
        (
            "getOpenInterest(uint64)",
            getOpenInterestCall::SELECTOR,
            hex!("0178ff8c"),
            (5_000, true),
        ),
    ] {
        assert_eq!(got, want, "{name}");
        assert_eq!(selectors_map()[&got], gas, "{name}: gas / static");
        assert!(!crate::call::is_signed_selector(got), "{name} must stay callable by a contract");
    }
    assert_eq!(selectors_map()[&vaultWithdrawCall::SELECTOR], (40_000, false), "Q20");
    assert_eq!(
        WithdrawalLimitUpdated::SIGNATURE_HASH.0,
        hex!("b4f1f7bfae5d60e63fdc90df4e3059426a38270da9b2ebf9327a038f25bf289a"),
        "WithdrawalLimitUpdated(uint128,uint128)"
    );
    // The shape: topic0 only; both limits are data words.
    use alloy_primitives::IntoLogData;
    let uint = |v: u128| B256::from(U256::from(v));
    let log = WithdrawalLimitUpdated { previousLimit: u128::MAX, newLimit: 7 }.to_log_data();
    assert_eq!(log.topics(), &[WithdrawalLimitUpdated::SIGNATURE_HASH]);
    let data: Vec<u8> = [uint(u128::MAX), uint(7)].iter().flat_map(|w| w.0).collect();
    assert_eq!(log.data.as_ref(), data.as_slice());
    // The getters' return words: `(limit, usedInWindow, remaining)` and one `uint128`.
    let ret = getWithdrawalLimitCall::abi_encode_returns(
        &crate::interface::IPerpDex::getWithdrawalLimitReturn {
            limit: 1,
            usedInWindow: 2,
            remaining: u128::MAX,
        },
    );
    let want: Vec<u8> = [uint(1), uint(2), uint(u128::MAX)].iter().flat_map(|w| w.0).collect();
    assert_eq!(ret, want);
    let ret = getOpenInterestCall::abi_encode_returns(&(u128::from(u64::MAX) + 1));
    assert_eq!(ret, uint(u128::from(u64::MAX) + 1).0.to_vec());
}

/// **v44's admin-hardening ABI delta, pinned literally** (`docs/perpdex-v44-spec.md` §3.1, §2.9;
/// keccak256 computed OUTSIDE this codebase, ethers v6 `id()`): the new views, their gas / static
/// flags, none signed (§3.6) and none whitelisted for `asSubAccount` (the sub-account spec table),
/// plus their return words.
#[test]
fn the_v44_admin_hardening_abi_delta_is_pinned() {
    use primitives::{hex, B256};
    for (name, got, want, gas) in [
        ("getPriceBand(uint64)", getPriceBandCall::SELECTOR, hex!("17add854"), (5_000, true)),
        (
            "getPendingAdminTransfer()",
            getPendingAdminTransferCall::SELECTOR,
            hex!("0d44029d"),
            (5_000, true),
        ),
    ] {
        assert_eq!(got, want, "{name}");
        assert_eq!(selectors_map()[&got], gas, "{name}: gas / static");
        assert!(!crate::call::is_signed_selector(got), "{name} must stay callable by a contract");
    }
    // `getPriceBand`: two `uint32` words, `storedBps` first, then `effectiveBps`.
    let uint = |v: u64| B256::from(U256::from(v));
    let ret = getPriceBandCall::abi_encode_returns(
        &crate::interface::IPerpDex::getPriceBandReturn { storedBps: 0, effectiveBps: 1_000 },
    );
    let want: Vec<u8> = [uint(0), uint(1_000)].iter().flat_map(|w| w.0).collect();
    assert_eq!(ret, want, "getPriceBand");
    // `getPendingAdminTransfer`: an address word, then two `uint64` words — the shape of
    // `getPendingVaultChange`.
    let who = address!("a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1");
    let ret = getPendingAdminTransferCall::abi_encode_returns(
        &crate::interface::IPerpDex::getPendingAdminTransferReturn {
            pendingAdmin: who,
            nominatedAt: 7,
            expiresAt: 7 + 604_800,
        },
    );
    let want: Vec<u8> = [B256::left_padding_from(who.as_slice()), uint(7), uint(604_807)]
        .iter()
        .flat_map(|w| w.0)
        .collect();
    assert_eq!(ret, want, "getPendingAdminTransfer");
}

/// **v44's minimum-notional ABI delta, pinned literally** (`docs/perpdex-v44-spec.md` §3.1–§3.3,
/// §2.9; keccak256 computed OUTSIDE this codebase, ethers v6 `id()`): the setter and the getter,
/// their gas / static flags, neither signed (§3.6) nor whitelisted for `asSubAccount` (the
/// sub-account spec table), the event's topic0 and shape (`marketId` and `by` indexed, the value
/// a data word), the getter's return word, and batch reason 37.
#[test]
fn the_v44_min_notional_abi_delta_is_pinned() {
    use alloy_primitives::IntoLogData;
    use primitives::{hex, B256};
    for (name, got, want, gas) in [
        (
            "setMarketMinNotional(uint64,uint64)",
            setMarketMinNotionalCall::SELECTOR,
            hex!("1dc43ceb"),
            (50_000, false),
        ),
        (
            "getMarketMinNotional(uint64)",
            getMarketMinNotionalCall::SELECTOR,
            hex!("2b5fd4b0"),
            (5_000, true),
        ),
    ] {
        assert_eq!(got, want, "{name}");
        assert_eq!(selectors_map()[&got], gas, "{name}: gas / static");
        assert!(!crate::call::is_signed_selector(got), "{name} must stay callable by a contract");
    }
    assert_eq!(
        MarketMinNotionalUpdated::SIGNATURE_HASH.0,
        hex!("3d17fa6009b7f5ec612a11fd179c5e69a82ef83a5ec51dce937efe4f2750d2f6"),
        "MarketMinNotionalUpdated(uint64,uint64,address)"
    );
    let a = address!("a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1");
    let uint = |v: u64| B256::from(U256::from(v));
    let log = MarketMinNotionalUpdated { marketId: 7, minNotional: 10_000_000, by: a }.to_log_data();
    assert_eq!(
        log.topics(),
        &[MarketMinNotionalUpdated::SIGNATURE_HASH, uint(7), B256::left_padding_from(a.as_slice())],
        "MarketMinNotionalUpdated: topics (indexed parameters)"
    );
    assert_eq!(log.data.as_ref(), uint(10_000_000).0.as_slice(), "MarketMinNotionalUpdated: data");
    // `getMarketMinNotional`: one `uint64` word.
    let ret = getMarketMinNotionalCall::abi_encode_returns(&10_000_000u64);
    assert_eq!(ret, uint(10_000_000).0.to_vec(), "getMarketMinNotional");
    assert_eq!(crate::batch::PerpBatchReason::NotionalBelowMinimum as u8, 37);
}

/// **v44's user cancel-all ABI delta, pinned literally** (`docs/perpdex-v44-spec.md` §3.1, §2.9,
/// §3.6; keccak256 computed OUTSIDE this codebase, ethers v6 `id()`): the two selectors, their
/// gas / static flags, which one is signed (the signed twin is EOA-direct only), and the shared
/// return — two `uint32` words, the book count first.
#[test]
fn the_v44_cancel_all_abi_delta_is_pinned() {
    use primitives::{hex, B256};
    for (name, got, want, signed) in [
        ("cancelAllOrders(uint64)", cancelAllOrdersCall::SELECTOR, hex!("73b92455"), false),
        (
            "cancelAllOrdersSigned(address,uint64,uint64,uint64,uint8,bytes)",
            cancelAllOrdersSignedCall::SELECTOR,
            hex!("8c03f535"),
            true,
        ),
    ] {
        assert_eq!(got, want, "{name}");
        assert_eq!(selectors_map()[&got], (200_000, false), "{name}: gas / static");
        assert_eq!(crate::call::is_signed_selector(got), signed, "{name}: signed");
    }
    let uint = |v: u64| B256::from(U256::from(v));
    let want: Vec<u8> = [uint(3), uint(2)].iter().flat_map(|w| w.0).collect();
    let ret = cancelAllOrdersCall::abi_encode_returns(
        &crate::interface::IPerpDex::cancelAllOrdersReturn {
            cancelledOrders: 3,
            cancelledAlgoOrders: 2,
        },
    );
    assert_eq!(ret, want, "cancelAllOrders");
    let ret = cancelAllOrdersSignedCall::abi_encode_returns(
        &crate::interface::IPerpDex::cancelAllOrdersSignedReturn {
            cancelledOrders: 3,
            cancelledAlgoOrders: 2,
        },
    );
    assert_eq!(ret, want, "cancelAllOrdersSigned");
}

/// **v44's market-wide cancel ABI delta, pinned literally** (`docs/perpdex-v44-spec.md` §3.1–§3.3,
/// §2.9, §3.6; keccak256 computed OUTSIDE this codebase, ethers v6 `id()`): the selector, its gas /
/// static flags and that it is not signed, its three-word return, the event's topic0 and shape
/// (`marketId` and `by` indexed; the two counts and `done` data words), and `CancelReason` 13.
#[test]
fn the_v44_market_cancel_abi_delta_is_pinned() {
    use alloy_primitives::IntoLogData;
    use primitives::{hex, B256};
    let sel = cancelMarketOrdersCall::SELECTOR;
    assert_eq!(sel, hex!("4f31f3b2"), "cancelMarketOrders(uint64)");
    assert_eq!(selectors_map()[&sel], (50_000, false), "cancelMarketOrders: gas / static");
    assert!(!crate::call::is_signed_selector(sel), "a contract (a multisig guardian) may call it");
    assert_eq!(
        MarketOrdersCancelled::SIGNATURE_HASH.0,
        hex!("411e79a786da7dee5aa3ee12cbf1d95ccbf5ae43bf9a6339fbaf2fc61265e14b"),
        "MarketOrdersCancelled(uint64,uint32,uint32,bool,address)"
    );
    let uint = |v: u64| B256::from(U256::from(v));
    let by = address!("a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1");
    let log = MarketOrdersCancelled {
        marketId: 7,
        cancelledOrders: 200,
        cancelledAlgoOrders: 56,
        done: false,
        by,
    }
    .to_log_data();
    assert_eq!(
        log.topics(),
        &[MarketOrdersCancelled::SIGNATURE_HASH, uint(7), B256::left_padding_from(by.as_slice())],
        "MarketOrdersCancelled: topics (indexed parameters)"
    );
    let data: Vec<u8> = [uint(200), uint(56), uint(0)].iter().flat_map(|w| w.0).collect();
    assert_eq!(log.data.as_ref(), data.as_slice(), "MarketOrdersCancelled: data");
    let ret = cancelMarketOrdersCall::abi_encode_returns(
        &crate::interface::IPerpDex::cancelMarketOrdersReturn {
            cancelledOrders: 3,
            cancelledAlgoOrders: 2,
            done: true,
        },
    );
    let want: Vec<u8> = [uint(3), uint(2), uint(1)].iter().flat_map(|w| w.0).collect();
    assert_eq!(ret, want, "cancelMarketOrders");
    assert_eq!(crate::types::CancelReason::MarketCancel as u8, 13);
}

/// **v47's ABI delta, pinned literally** (`docs/perpdex-v47-attached-tpsl-spec.md` §2; selectors
/// and topic0s computed OUTSIDE this codebase, a stand-alone keccak256 in python): the three
/// selectors with their gas / static / signed flags, the view's four return words, the three
/// events' topics and data words, and the codes.
#[test]
fn the_v47_abi_delta_is_pinned() {
    use crate::interface::IPerpDex::{
        getOrderTpslReturn, AlgoOrderReduced, OrderTpslAttached, OrderTpslResolved,
    };
    use alloy_primitives::IntoLogData;
    use primitives::{b256, hex, B256};
    for (name, got, want, gas, is_static, signed) in [
        (
            "placeOrderWithTpsl(uint64,uint8,uint64,uint64,uint8,uint8,bytes16,uint8,uint64,\
             uint64)",
            placeOrderWithTpslCall::SELECTOR,
            hex!("7c9f23e1"),
            600_000,
            false,
            false,
        ),
        (
            "placeOrderWithTpslSigned(address,uint64,uint8,uint64,uint64,uint8,uint8,bytes16,\
             uint64,uint64,uint64,uint64,uint8,uint8,bytes)",
            placeOrderWithTpslSignedCall::SELECTOR,
            hex!("c37e1243"),
            600_000,
            false,
            true,
        ),
        (
            "getOrderTpsl(bytes32)",
            getOrderTpslCall::SELECTOR,
            hex!("f2ca5d6d"),
            5_000,
            true,
            false,
        ),
    ] {
        assert_eq!(got, want, "{name}");
        assert_eq!(selectors_map()[&got], (gas, is_static), "{name}: gas / static");
        assert_eq!(crate::call::is_signed_selector(got), signed, "{name}: signed");
    }

    let uint = |v: u64| B256::from(U256::from(v));
    let words = |w: &[B256]| -> Vec<u8> { w.iter().flat_map(|w| w.0).collect() };
    let (id, tp_id, sl_id) = (B256::repeat_byte(1), B256::repeat_byte(2), B256::repeat_byte(3));
    let ret = getOrderTpslReturn {
        tpTriggerPrice: 11,
        slTriggerPrice: 9,
        tpAlgoId: tp_id,
        slAlgoId: sl_id,
    };
    assert_eq!(
        getOrderTpslCall::abi_encode_returns(&ret),
        words(&[uint(11), uint(9), tp_id, sl_id]),
        "getOrderTpsl"
    );

    let subject = [B256::left_padding_from(ALICE.as_slice()), uint(7), id];
    for (name, log, topic0, data) in [
        (
            "OrderTpslAttached(address,uint64,bytes32,uint64,uint64,bytes32,bytes32)",
            OrderTpslAttached {
                user: ALICE,
                marketId: 7,
                orderId: id,
                tpTriggerPrice: 11,
                slTriggerPrice: 9,
                tpAlgoId: tp_id,
                slAlgoId: sl_id,
            }
            .to_log_data(),
            b256!("7ad167efd219ff8884d939db0d5f865c5c13e33a75c6bcdd932ee5ad2f46bd4d"),
            words(&[uint(11), uint(9), tp_id, sl_id]),
        ),
        (
            "OrderTpslResolved(address,uint64,bytes32,uint64,uint8)",
            OrderTpslResolved { user: ALICE, marketId: 7, orderId: id, quantity: 5, outcome: 2 }
                .to_log_data(),
            b256!("1c61840b9c7168c8e4a1c9cfa28796b6b3edf427695171c4687a6b9b8427fd83"),
            words(&[uint(5), uint(2)]),
        ),
        (
            "AlgoOrderReduced(address,uint64,bytes32,uint64)",
            AlgoOrderReduced { user: ALICE, marketId: 7, algoId: id, quantity: 5 }.to_log_data(),
            b256!("42bcaadcdab283ad1dd606adef9f3801d54a6cb94d449d984d892fa0de917dbc"),
            words(&[uint(5)]),
        ),
    ] {
        assert_eq!(log.topics()[0], topic0, "{name}");
        assert_eq!(log.topics()[1..], subject, "{name}: user, marketId and the id are indexed");
        assert_eq!(log.data.as_ref(), data.as_slice(), "{name}: data");
    }
    assert_eq!(crate::types::CancelReason::OcoSiblingFilled as u8, 14);
}

/// **The batch price update's ABI, pinned literally** (`docs/perpdex-v47-batch-price-spec.md` §2,
/// §5; selector and topic0 from the same stand-alone keccak256).
#[test]
fn the_v47_price_batch_abi_is_pinned() {
    use crate::interface::IPerpDex::IndexPriceStepSkipped;
    use alloy_primitives::IntoLogData;
    use primitives::{b256, hex, B256};
    let got = updateIndexPricesCall::SELECTOR;
    assert_eq!(updateIndexPricesCall::SIGNATURE, "updateIndexPrices(uint64[],uint64[],uint64)");
    assert_eq!(got, hex!("b69a4e23"));
    // The table entry is the floor; the charge is `batch::batch_dynamic_gas`.
    assert_eq!(selectors_map()[&got], (20_000, false));
    assert!(!crate::call::is_signed_selector(got));

    let log = IndexPriceStepSkipped { marketId: 7, stage: 2, reason: "ab".into() }.to_log_data();
    let uint = |v: u64| B256::from(U256::from(v));
    let topic0 = b256!("af22369eeadff76791d46bdff4e392f7f05b3924b8b472bdd34fcbaa6c2b2ac5");
    assert_eq!(log.topics(), [topic0, uint(7)], "marketId is indexed");
    let mut text = B256::ZERO;
    text[..2].copy_from_slice(b"ab");
    let words = [uint(2), uint(0x40), uint(2), text];
    assert_eq!(log.data.as_ref(), words.iter().flat_map(|w| w.0).collect::<Vec<u8>>());
}

/// **`modifyOrder`'s ABI, pinned literally** (`docs/perpdex-v47-modify-order-spec.md` §1, §3, §7;
/// selectors and topic0 from the same stand-alone keccak256).
#[test]
fn the_v47_modify_order_abi_is_pinned() {
    use crate::interface::{IPerpDex::OrderModified, MODIFY_TPSL_SET_SL, MODIFY_TPSL_SET_TP};
    use alloy_primitives::IntoLogData;
    use primitives::{b256, hex, B256};
    for (signature, want, got, literal, signed) in [
        (
            "modifyOrder(bytes32,uint64,uint64,uint8,uint64,uint64)",
            modifyOrderCall::SIGNATURE,
            modifyOrderCall::SELECTOR,
            hex!("6cbd8a68"),
            false,
        ),
        (
            "modifyOrderSigned(address,bytes32,uint64,uint64,uint8,uint64,uint64,uint64,uint64,\
             uint8,bytes)",
            modifyOrderSignedCall::SIGNATURE,
            modifyOrderSignedCall::SELECTOR,
            hex!("dce5ac97"),
            true,
        ),
    ] {
        assert_eq!((signature, literal), (want, got));
        assert_eq!(selectors_map()[&got], (680_000, false), "{signature}: gas / static");
        assert_eq!(crate::call::is_signed_selector(got), signed, "{signature}");
    }
    assert_eq!((MODIFY_TPSL_SET_TP, MODIFY_TPSL_SET_SL), (1, 2));
    assert_eq!(crate::types::TpslOutcome::Removed as u8, 4);

    let id = B256::repeat_byte(1);
    let log = OrderModified {
        user: ALICE,
        marketId: 7,
        orderId: id,
        price: 11,
        quantity: 10,
        filledQuantity: 4,
    }
    .to_log_data();
    let uint = |v: u64| B256::from(U256::from(v));
    let topic0 = b256!("0cef72bce9cb130e102cbd44ce019fc2fa568ff68538a604a4aeb5dee7bed6c1");
    let subject = [topic0, B256::left_padding_from(ALICE.as_slice()), uint(7), id];
    assert_eq!(log.topics(), subject, "user, marketId and the id are indexed");
    let words = [uint(11), uint(10), uint(4)];
    assert_eq!(log.data.as_ref(), words.iter().flat_map(|w| w.0).collect::<Vec<u8>>());
}

/// **v46's ABI delta, pinned literally** (`docs/perpdex-v46-spec.md` §3.1, §2.8, §3.6; the
/// selectors computed OUTSIDE this codebase, ethers v6): each new selector, its gas / static flags
/// and whether it is signed (a signed selector is EOA-direct only).
#[test]
fn the_v46_abi_delta_is_pinned() {
    use primitives::hex;
    // `(signature, selector, its spec value, gas, static, signed)`.
    for (name, got, want, gas, is_static, signed) in [
        (
            "addPositionMarginSigned(address,uint64,uint64,uint64,uint64,uint8,bytes)",
            addPositionMarginSignedCall::SELECTOR,
            hex!("2fd1aaf1"),
            40_000,
            false,
            true,
        ),
        (
            "removePositionMarginSigned(address,uint64,uint64,uint64,uint64,uint8,bytes)",
            removePositionMarginSignedCall::SELECTOR,
            hex!("faa6c047"),
            40_000,
            false,
            true,
        ),
        (
            "revokeApiKeySigned(address,uint64,uint64,uint8,bytes)",
            revokeApiKeySignedCall::SELECTOR,
            hex!("03a33d4a"),
            20_000,
            false,
            true,
        ),
        // The table entry is the floor; the charge is `batch::modify_gas` (spec Q27).
        (
            "modifyOrders(uint8,bytes32[],\
             (uint64,uint8,uint64,uint64,uint8,uint8,bytes16,uint8)[])",
            modifyOrdersCall::SELECTOR,
            hex!("e7e26ac6"),
            20_000,
            false,
            false,
        ),
        (
            "modifyOrdersSigned(address,uint8,uint64,uint64,uint8,bytes32[],\
             (uint64,uint8,uint64,uint64,uint8,uint8,bytes16,uint8)[],bytes)",
            modifyOrdersSignedCall::SELECTOR,
            hex!("321d89f8"),
            20_000,
            false,
            true,
        ),
        // v46 D (spec §2.8).
        (
            "registerApiKeyWithPermissions(uint8,bytes32,uint64,uint8,uint64[])",
            registerApiKeyWithPermissionsCall::SELECTOR,
            hex!("e9359fe4"),
            50_000,
            false,
            false,
        ),
        (
            "getApiKeyPermissions(address,uint8)",
            getApiKeyPermissionsCall::SELECTOR,
            hex!("5387e463"),
            10_000,
            true,
            false,
        ),
        // v46 C (spec §2.8): `getIndexPrice`'s tier.
        (
            "getPriceStaleness(uint64)",
            getPriceStalenessCall::SELECTOR,
            hex!("b1912d7d"),
            5_000,
            true,
            false,
        ),
        // v46 E (spec §2.8).
        (
            "rearmLiquidation(address,uint64,uint8)",
            rearmLiquidationCall::SELECTOR,
            hex!("2bf78c01"),
            30_000,
            false,
            false,
        ),
        (
            "getLiquidationQuarantine(address)",
            getLiquidationQuarantineCall::SELECTOR,
            hex!("63009556"),
            20_000,
            true,
            false,
        ),
    ] {
        assert_eq!(got, want, "{name}");
        assert_eq!(selectors_map()[&got], (gas, is_static), "{name}: gas / static");
        assert_eq!(crate::call::is_signed_selector(got), signed, "{name}: signed");
    }
    // The new events' signatures and topic0s (spec §3.2).
    use crate::interface::IPerpDex::{ApiKeyPermissionsSet, LiquidationRearmed, SweepBacklog};
    for (name, (sig, got), want) in [
        (
            "ApiKeyPermissionsSet(address,uint8,uint8,uint64[])",
            (ApiKeyPermissionsSet::SIGNATURE, ApiKeyPermissionsSet::SIGNATURE_HASH),
            primitives::b256!("0afea95d9f8970c666c5ac451a3706453d894ae3cdf0f088ec1df1ae0359f6ec"),
        ),
        (
            "LiquidationRearmed(address,uint64,uint8,address)",
            (LiquidationRearmed::SIGNATURE, LiquidationRearmed::SIGNATURE_HASH),
            primitives::b256!("49ad5ead3374a6052e0afd290bb2b7510828542e4c3d09da2f3494ebd89ef55d"),
        ),
        (
            "SweepBacklog(uint64,bool,uint8,uint32,uint16,uint16,uint16)",
            (SweepBacklog::SIGNATURE, SweepBacklog::SIGNATURE_HASH),
            primitives::b256!("e1bf283669baf675727e35d69a4f4954d4898998b7cecf35d4484fd5ff9f64a1"),
        ),
    ] {
        assert_eq!((sig, got), (name, want), "{name}");
    }
    // The C and F constants (spec §3.3).
    assert_eq!(crate::interface::STALE_PRICE_INTERVALS, 5);
    assert_eq!(
        [
            crate::interface::SWEEP_LEG_BAND_EXPIRY,
            crate::interface::SWEEP_LEG_TRIGGERS,
            crate::interface::SWEEP_LEG_TRAILING_FIRES,
            crate::interface::SWEEP_LEG_TRAILING_ACTIVATIONS,
            crate::interface::SWEEP_LEG_LIQUIDATIONS,
            crate::interface::SWEEP_LEG_STALE_MARK,
        ],
        [1, 2, 4, 8, 16, 32]
    );
    // The D constants (spec §3.3), equal to the engine's own.
    assert_eq!(
        (
            crate::interface::API_KEY_PERM_TRANSFER,
            crate::interface::API_KEY_PERMISSIONS_LEGACY,
            crate::interface::MAX_API_KEY_MARKETS,
        ),
        (1, 0x01, 30)
    );
    assert_eq!(
        (
            crate::types::API_KEY_PERM_TRANSFER,
            crate::types::API_KEY_PERMISSIONS_LEGACY,
            crate::types::MAX_API_KEY_MARKETS,
        ),
        (
            crate::interface::API_KEY_PERM_TRANSFER,
            crate::interface::API_KEY_PERMISSIONS_LEGACY,
            crate::interface::MAX_API_KEY_MARKETS,
        )
    );
    // The modify constants and the two-blob return: two offsets, then each `bytes` (length word,
    // data padded to a word).
    assert_eq!(
        (
            crate::interface::MODIFY_MODE_STOP_ON_FAILURE,
            crate::interface::MODIFY_MODE_ALLOW_FAILURE
        ),
        (0, 1)
    );
    let uint = |v: u64| primitives::B256::from(U256::from(v));
    let (a, b) = (vec![0xaa; 34], vec![0xbb; 68]);
    let pad = |v: &[u8]| {
        let mut w = v.to_vec();
        w.resize(v.len().div_ceil(32) * 32, 0);
        w
    };
    let mut want: Vec<u8> = [uint(0x40), uint(0x40 + 0x20 + 64)].iter().flat_map(|w| w.0).collect();
    want.extend(uint(34).0);
    want.extend(pad(&a));
    want.extend(uint(68).0);
    want.extend(pad(&b));
    let ret = crate::interface::IPerpDex::modifyOrdersReturn {
        cancelStatuses: a.clone().into(),
        placeStatuses: b.clone().into(),
    };
    assert_eq!(modifyOrdersCall::abi_encode_returns(&ret), want, "modifyOrders returns");
    let ret = crate::interface::IPerpDex::modifyOrdersSignedReturn {
        cancelStatuses: a.into(),
        placeStatuses: b.into(),
    };
    let signed = modifyOrdersSignedCall::abi_encode_returns(&ret);
    assert_eq!(signed, want, "modifyOrdersSigned returns");
}

/// **The vault round's event and getter SHAPES, pinned word by word** — which parameters are
/// `indexed` (a topic) and which are data, and the return tuples of the getters. topic0 (pinned
/// above) cannot catch an `indexed` drift: the signature hash ignores `indexed`, and every decode
/// in these tests goes through the same `sol!`, so a moved `indexed` would keep topic0 and
/// mis-decode silently in an ethers / backend consumer. The expected topics and data words are
/// built by hand here, from the spec's declarations (§3, §11.2, §12.2).
#[test]
fn the_vault_round_event_and_getter_shapes_are_pinned() {
    use crate::interface::IPerpDex::{
        executeVaultChangeReturn, getPendingInsuranceFundWithdrawalReturn,
        getPendingVaultChangeReturn,
    };
    use primitives::{FixedBytes, LogData, B256};
    let (a, b, c) = (
        address!("a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1"),
        address!("b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2"),
        address!("c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3"),
    );
    // ABI words: an address right-aligned, a uint right-aligned, an int sign-extended, a bytes4
    // left-aligned.
    let addr = |x: Address| B256::left_padding_from(x.as_slice());
    let uint = |x: u64| B256::left_padding_from(&x.to_be_bytes());
    let int = |x: i128| {
        let mut w = if x < 0 { [0xff; 32] } else { [0; 32] };
        w[16..].copy_from_slice(&x.to_be_bytes());
        B256::from(w)
    };
    let bytes4 = |x: [u8; 4]| B256::right_padding_from(&x);
    let words = |ws: &[B256]| ws.iter().flat_map(|w| w.0).collect::<Vec<u8>>();
    let event = |name: &str, log: LogData, topics: &[B256], data: &[B256]| {
        assert_eq!(log.topics(), topics, "{name}: topics (indexed parameters)");
        assert_eq!(log.data.as_ref(), words(data).as_slice(), "{name}: data words");
    };

    // §3: the vault events — every address indexed, the times data.
    event(
        "VaultChanged",
        VaultChanged { previousVault: a, newVault: b }.to_log_data(),
        &[VaultChanged::SIGNATURE_HASH, addr(a), addr(b)],
        &[],
    );
    event(
        "VaultChangeProposed",
        VaultChangeProposed { currentVault: a, newVault: b, executableAt: 7, expiresAt: 9 }
            .to_log_data(),
        &[VaultChangeProposed::SIGNATURE_HASH, addr(a), addr(b)],
        &[uint(7), uint(9)],
    );
    event(
        "VaultChangeCancelled",
        VaultChangeCancelled { newVault: b, by: c }.to_log_data(),
        &[VaultChangeCancelled::SIGNATURE_HASH, addr(b), addr(c)],
        &[],
    );
    event(
        "AdminTransferStarted",
        AdminTransferStarted { currentAdmin: a, pendingAdmin: b }.to_log_data(),
        &[AdminTransferStarted::SIGNATURE_HASH, addr(a), addr(b)],
        &[],
    );
    event(
        "AdminTransferred",
        AdminTransferred { previousAdmin: a, newAdmin: b }.to_log_data(),
        &[AdminTransferred::SIGNATURE_HASH, addr(a), addr(b)],
        &[],
    );
    event(
        "Deposit",
        Deposit { user: a, amount: U256::from(5u64) }.to_log_data(),
        &[Deposit::SIGNATURE_HASH, addr(a)],
        &[uint(5)],
    );
    event(
        "Withdraw",
        Withdraw { user: a, amount: U256::from(5u64) }.to_log_data(),
        &[Withdraw::SIGNATURE_HASH, addr(a)],
        &[uint(5)],
    );
    event(
        "WithdrawalsPausedChanged",
        WithdrawalsPausedChanged { paused: true, by: c }.to_log_data(),
        &[WithdrawalsPausedChanged::SIGNATURE_HASH, addr(c)],
        &[uint(1)],
    );
    // §11.2 / §12.2: the insurance-fund events — only the caller / admin / market indexed.
    event(
        "InsuranceFundWithdrawalProposed",
        InsuranceFundWithdrawalProposed { amount: 5, executableAt: 7, expiresAt: 9 }.to_log_data(),
        &[InsuranceFundWithdrawalProposed::SIGNATURE_HASH],
        &[uint(5), uint(7), uint(9)],
    );
    event(
        "InsuranceFundWithdrawalCancelled",
        InsuranceFundWithdrawalCancelled { amount: 5, by: c }.to_log_data(),
        &[InsuranceFundWithdrawalCancelled::SIGNATURE_HASH, addr(c)],
        &[uint(5)],
    );
    event(
        "InsuranceFundWithdrawalExecuted",
        InsuranceFundWithdrawalExecuted { admin: a, amount: 5 }.to_log_data(),
        &[InsuranceFundWithdrawalExecuted::SIGNATURE_HASH, addr(a)],
        &[uint(5)],
    );
    event(
        "InsuranceFundChanged",
        InsuranceFundChanged { delta: -3, newBalance: -10 }.to_log_data(),
        &[InsuranceFundChanged::SIGNATURE_HASH],
        &[int(-3), int(-10)],
    );
    event(
        "InsuranceFundDepleted",
        InsuranceFundDepleted { marketId: 4, badDebt: 5 }.to_log_data(),
        &[InsuranceFundDepleted::SIGNATURE_HASH, uint(4)],
        &[uint(5)],
    );

    // The getters' and the custody calls' return words.
    let ret = |name: &str, got: Vec<u8>, want: &[B256]| {
        assert_eq!(got, words(want), "{name}: return words");
    };
    ret(
        "getPendingVaultChange",
        getPendingVaultChangeCall::abi_encode_returns(&getPendingVaultChangeReturn {
            newVault: b,
            executableAt: 7,
            expiresAt: 9,
        }),
        &[addr(b), uint(7), uint(9)],
    );
    ret(
        "getPendingInsuranceFundWithdrawal",
        getPendingInsuranceFundWithdrawalCall::abi_encode_returns(
            &getPendingInsuranceFundWithdrawalReturn { amount: 5, executableAt: 7, expiresAt: 9 },
        ),
        &[uint(5), uint(7), uint(9)],
    );
    ret(
        "executeVaultChange",
        executeVaultChangeCall::abi_encode_returns(&executeVaultChangeReturn {
            magic: FixedBytes(executeVaultChangeCall::SELECTOR),
            newVault: b,
        }),
        &[bytes4(executeVaultChangeCall::SELECTOR), addr(b)],
    );
    ret(
        "vaultDeposit",
        vaultDepositCall::abi_encode_returns(&FixedBytes(vaultDepositCall::SELECTOR)),
        &[bytes4(vaultDepositCall::SELECTOR)],
    );
    ret(
        "vaultWithdraw",
        vaultWithdrawCall::abi_encode_returns(&FixedBytes(vaultWithdrawCall::SELECTOR)),
        &[bytes4(vaultWithdrawCall::SELECTOR)],
    );
    ret("getVaultAddress", getVaultAddressCall::abi_encode_returns(&b), &[addr(b)]);
    ret("getPendingAdmin", getPendingAdminCall::abi_encode_returns(&b), &[addr(b)]);
    ret("getInsuranceFund", getInsuranceFundCall::abi_encode_returns(&-10i128), &[int(-10)]);
}

// ── §3 / §9 the role matrix ──────────────────────────────────────────────────────────────────

/// One switch of the role matrix: its name, its two calls (stricter, then back), the roles it is
/// granted to, and the text every other caller gets.
struct Switch {
    name: &'static str,
    tighten: Vec<u8>,
    relax: Vec<u8>,
    granted: &'static [Address],
    refusal: &'static str,
}

const NEW_GUARDIAN: Address = address!("9b9b9b9b9b9b9b9b9b9b9b9b9b9b9b9b9b9b9b9b");

/// The vault the `initVault` row sets (the fixture's test vault cleared first), and the one the
/// vault-change rows propose and switch to.
const SPEC_VAULT: Address = address!("5afe00000000000000000000000000000000beef");

/// Gives [`SPEC_VAULT`] contract code (what `initVault` / `proposeVaultChange` / `executeVaultChange`
/// check).
fn deploy_spec_vault(ctx: &mut TestCtx) {
    let j = ctx.journal_mut();
    j.load_account(SPEC_VAULT).unwrap();
    j.set_code(SPEC_VAULT, state::Bytecode::new_raw(TEST_VAULT_CODE.to_vec().into()));
}

fn switches(guardian: Address) -> Vec<Switch> {
    vec![
        Switch {
            name: "setGuardianAddress",
            tighten: setGuardianAddressCall { guardian: NEW_GUARDIAN }.abi_encode(),
            relax: setGuardianAddressCall { guardian }.abi_encode(),
            granted: &[ADMIN],
            refusal: E_NOT_ADMIN,
        },
        Switch {
            name: "setMarketStatus",
            tighten: setMarketStatusCall { marketId: MARKET_ID, status: 2 }.abi_encode(),
            relax: setMarketStatusCall { marketId: MARKET_ID, status: 0 }.abi_encode(),
            granted: &[ADMIN, GUARDIAN, MANAGER],
            refusal: E_NOT_SWITCH_ROLE,
        },
        Switch {
            name: "setGlobalStatus",
            tighten: setGlobalStatusCall { status: 2 }.abi_encode(),
            relax: setGlobalStatusCall { status: 0 }.abi_encode(),
            granted: &[ADMIN, GUARDIAN],
            refusal: E_NOT_ADMIN_OR_GUARDIAN,
        },
        Switch {
            name: "setWithdrawalsPaused",
            tighten: setWithdrawalsPausedCall { paused: true }.abi_encode(),
            relax: setWithdrawalsPausedCall { paused: false }.abi_encode(),
            granted: &[ADMIN, GUARDIAN],
            refusal: E_NOT_ADMIN_OR_GUARDIAN,
        },
    ]
}

fn decode<E: SolEvent>(logs: &[primitives::Log]) -> Vec<E> {
    logs.iter()
        .filter(|l| l.data.topics().first() == Some(&E::SIGNATURE_HASH))
        .map(|l| E::decode_raw_log(l.data.topics(), &l.data.data).unwrap())
        .collect()
}

/// The one event a switch call logged, as `(previous, new, by)` (the guardian's `by` is the admin,
/// the only caller it is granted to).
fn switch_event(name: &str, logs: &[primitives::Log]) -> (String, String, Address) {
    assert_eq!(logs.len(), 1, "{name}: exactly one event");
    let s = |v: &dyn std::fmt::Debug| format!("{v:?}");
    match name {
        "setGuardianAddress" => {
            let e = &decode::<GuardianUpdated>(logs)[0];
            (s(&e.previousGuardian), s(&e.newGuardian), ADMIN)
        }
        "setMarketStatus" => {
            let e = &decode::<MarketStatusChanged>(logs)[0];
            assert_eq!(e.marketId, MARKET_ID);
            (s(&e.previousStatus), s(&e.newStatus), e.by)
        }
        "setGlobalStatus" => {
            let e = &decode::<GlobalStatusChanged>(logs)[0];
            (s(&e.previousStatus), s(&e.newStatus), e.by)
        }
        _ => {
            let e = &decode::<WithdrawalsPausedChanged>(logs)[0];
            (s(&!e.paused), s(&e.paused), e.by)
        }
    }
}

/// The state a switch call moves: the guardian and the market's three statuses with the pause.
fn switch_state(ctx: &mut TestCtx) -> (Address, (u8, u8, u8, bool)) {
    (storage::load_guardian(ctx).unwrap(), trading_status(ctx))
}

/// **Spec §3 / §9 "权限": admin, guardian, market manager, oracle and a stranger × the four
/// setters**, with the guardian installed and then revoked (`setGuardianAddress(0)`), each cell on
/// a fresh fixture. A holder tightens the switch and relaxes it again — both succeed, each logging
/// one event naming the caller (`GuardianUpdated` previous → new for the guardian itself); anyone
/// else is refused with the exact text, writing, logging and moving nothing.
#[test]
fn who_may_throw_each_switch_is_the_spec_role_table() {
    let callers = [
        ("admin", ADMIN),
        ("guardian", GUARDIAN),
        ("market manager", MANAGER),
        ("oracle", ORACLE),
        ("stranger", STRANGER),
    ];
    for revoked in [false, true] {
        let guardian = if revoked { Address::ZERO } else { GUARDIAN };
        for sw in switches(guardian) {
            for (who, caller) in callers {
                let label = format!("{} by the {who}, guardian revoked: {revoked}", sw.name);
                let (mut ctx, _) = fixture();
                if revoked {
                    ok(&mut ctx, ADMIN, &setGuardianAddressCall { guardian }.abi_encode());
                }
                let _ = JournalTr::take_logs(ctx.journal_mut());
                let start = switch_state(&mut ctx);
                let granted =
                    sw.granted.contains(&caller) && !(revoked && caller == GUARDIAN);
                if granted {
                    for (step, input) in [("tighten", &sw.tighten), ("relax", &sw.relax)] {
                        let out =
                            run_perp_dex_call(input, GAS, caller, U256::ZERO, false, &mut ctx)
                                .unwrap();
                        assert!(!out.reverted, "[{label}, {step}] {}", reason(&out));
                        let logs = JournalTr::take_logs(ctx.journal_mut());
                        let (_, _, by) = switch_event(sw.name, &logs);
                        assert_eq!(by, caller, "[{label}, {step}] the event names the caller");
                        if step == "tighten" {
                            assert_ne!(switch_state(&mut ctx), start, "[{label}] moved nothing");
                        }
                    }
                    assert_eq!(switch_state(&mut ctx), start, "[{label}] not relaxed back");
                } else {
                    let w0 = writes(&mut ctx);
                    let out =
                        run_perp_dex_call(&sw.tighten, GAS, caller, U256::ZERO, false, &mut ctx)
                            .unwrap();
                    assert!(out.reverted, "[{label}] expected `{}`", sw.refusal);
                    assert_eq!(reason(&out), sw.refusal, "[{label}]");
                    assert_eq!(writes(&mut ctx), w0, "[{label}] a refusal wrote");
                    assert!(JournalTr::take_logs(ctx.journal_mut()).is_empty(), "[{label}]");
                    assert_eq!(switch_state(&mut ctx), start, "[{label}] a refusal moved state");
                }
            }
        }
    }
}

/// The guardian's event pair, previous → new, both ways (the matrix above checks `by` only).
#[test]
fn set_guardian_address_logs_previous_and_new() {
    let (mut ctx, _) = fixture();
    let _ = JournalTr::take_logs(ctx.journal_mut());
    let set = |g: Address| setGuardianAddressCall { guardian: g }.abi_encode();
    run_perp_dex_call(&set(NEW_GUARDIAN), GAS, ADMIN, U256::ZERO, false, &mut ctx).unwrap();
    let e = decode::<GuardianUpdated>(&JournalTr::take_logs(ctx.journal_mut()));
    assert_eq!((e.len(), e[0].previousGuardian, e[0].newGuardian), (1, GUARDIAN, NEW_GUARDIAN));
    run_perp_dex_call(&set(Address::ZERO), GAS, ADMIN, U256::ZERO, false, &mut ctx).unwrap();
    let e = decode::<GuardianUpdated>(&JournalTr::take_logs(ctx.journal_mut()));
    assert_eq!((e[0].previousGuardian, e[0].newGuardian), (NEW_GUARDIAN, Address::ZERO));
    // The replaced guardian holds no switch any more; the new one does until revoked.
    for g in [GUARDIAN, NEW_GUARDIAN] {
        let input = setGlobalStatusCall { status: 2 }.abi_encode();
        let out = run_perp_dex_call(&input, GAS, g, U256::ZERO, false, &mut ctx).unwrap();
        assert_eq!(reason(&out), E_NOT_ADMIN_OR_GUARDIAN);
    }
}

// ── §2 / §9 composition ──────────────────────────────────────────────────────────────────────

/// A plain order of ALICE's on `market`: `None` when it rests (then cancelled again), or the
/// refusal text.
fn plain_order_on(ctx: &mut TestCtx, market: u64) -> Option<String> {
    let input = placeOrderCall {
        marketId: market,
        side: BUY,
        price: BID,
        quantity: 1,
        orderType: 0,
        tif: 0,
        clientOrderId: FixedBytes::default(),
        flags: 0,
    }
    .abi_encode();
    let out = run_perp_dex_call(&input, GAS, ALICE, U256::ZERO, false, ctx).unwrap();
    let _ = JournalTr::take_logs(ctx.journal_mut());
    if out.reverted {
        return Some(reason(&out));
    }
    let id = FixedBytes::<32>::from_slice(&out.bytes[..32]);
    ok(ctx, ALICE, &cancelOrderCall { orderId: id, marketId: market }.abi_encode());
    None
}

/// An oracle push on `market`; whether its mark moved.
fn push_moves_the_mark(ctx: &mut TestCtx, market: u64, index: u64, ts: u64) -> bool {
    let before = storage::load_mark_price(ctx, market).unwrap();
    let input = updateIndexPriceCall { marketId: market, indexPrice: index, timestamp: ts };
    ok(ctx, ORACLE, &input.abi_encode());
    storage::load_mark_price(ctx, market).unwrap() != before
}

/// **Spec §2 / §9 "状态合成": the stricter status wins, and the global status returning to
/// normal leaves a market halted on its OWN still halted** — read through behaviour (orders, the
/// oracle, the drain), not only through `getTradingStatus`. Market 1 is halted by its manager,
/// market 2 is reduce-only on its own; the guardian halts everything, steps the global status down
/// to reduce-only and back to normal. Market 1's own halt outlives every global change, market 2
/// is never looser than reduce-only, and a market whose own status is lifted while the global one
/// is still on follows the global one.
#[test]
fn a_market_halted_on_its_own_stays_halted_through_every_global_change() {
    let (mut ctx, _) = fixture();
    ok(&mut ctx, MANAGER, &add_market_call(2, ENTRY_PRICE));
    let market = |m: u64, s: u8| setMarketStatusCall { marketId: m, status: s }.abi_encode();
    let global = |s: u8| setGlobalStatusCall { status: s }.abi_encode();
    ok(&mut ctx, MANAGER, &market(1, 2));
    ok(&mut ctx, MANAGER, &market(2, 1));
    // The bit an interrupted sweep leaves on market 1: its drain must stay a no-op while halted.
    storage::save_deferred_work(&mut ctx, 1, true).unwrap();
    let halted = Some(E_HALTED.to_string());
    let reduce_only = Some(E_REDUCE_ONLY.to_string());

    let mut ts = 900;
    let mut index = ENTRY_PRICE;
    for (g, m1, m2) in [(2u8, 2u8, 2u8), (1, 2, 1), (0, 2, 1)] {
        ok(&mut ctx, GUARDIAN, &global(g));
        let case = format!("global {g}");
        assert_eq!(trading_status_of(&mut ctx, 1), (2, g, m1, false), "[{case}] market 1");
        assert_eq!(trading_status_of(&mut ctx, 2), (1, g, m2, false), "[{case}] market 2");
        assert_eq!(plain_order_on(&mut ctx, 1), halted, "[{case}] market 1 is halted");
        let want_2 = if m2 == 2 { &halted } else { &reduce_only };
        assert_eq!(&plain_order_on(&mut ctx, 2), want_2, "[{case}] market 2");
        ts += 15;
        index += 500;
        assert!(!push_moves_the_mark(&mut ctx, 1, index, ts), "[{case}] market 1's mark frozen");
        assert_eq!(push_moves_the_mark(&mut ctx, 2, index, ts), m2 != 2, "[{case}] market 2");
        let w0 = writes(&mut ctx);
        let out = ok(&mut ctx, KEEPER, &drainDeferredWorkCall { marketId: 1 }.abi_encode());
        assert!(!drainDeferredWorkCall::abi_decode_returns(&out).unwrap(), "[{case}]");
        assert_eq!(writes(&mut ctx), w0, "[{case}] market 1's drain wrote");
    }

    // Market 1's own halt lifted while the global status is reduce-only: it follows the global.
    ok(&mut ctx, GUARDIAN, &global(1));
    ok(&mut ctx, MANAGER, &market(1, 0));
    assert_eq!(trading_status_of(&mut ctx, 1), (0, 1, 1, false));
    assert_eq!(plain_order_on(&mut ctx, 1), reduce_only, "market 1 follows the global status");
    // Global back to normal: market 1 trades; market 2 keeps its own reduce-only.
    ok(&mut ctx, GUARDIAN, &global(0));
    assert_eq!(trading_status_of(&mut ctx, 1), (0, 0, 0, false));
    assert_eq!(plain_order_on(&mut ctx, 1), None, "market 1 trades again");
    assert_eq!(plain_order_on(&mut ctx, 2), reduce_only, "market 2 keeps its own status");
    // And the pending drain finally runs.
    ok(&mut ctx, KEEPER, &drainDeferredWorkCall { marketId: 1 }.abi_encode());
    assert_eq!(storage::load_market(&mut ctx, 1).unwrap().unwrap().deferred_work, 0);
}

/// v46 C: the stale-price guard's own rule table, over every row of [`spec_table`]
/// (`docs/perpdex-v46-spec.md` §7.2 C test 1).
mod stale_matrix;
