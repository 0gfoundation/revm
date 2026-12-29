//! The call shell: selector routing, flat gas, the caller gate, dispatch, and
//! revert-payload encoding. Extracted verbatim from the precompile entry point — the
//! revm layer keeps only a thin `PrecompileResult` adapter over [`run_perp_dex_call`].

use std::{collections::HashMap, sync::OnceLock};

use alloy_sol_types::SolCall;
use primitives::{Address, Bytes, U256};

use perp_core::PerpError;

use crate::{fork::PerpFork, host::PerpHost};
use crate::{
    account::{
        run_as_sub_account, run_create_sub_account, run_get_account,
        run_get_api_key, run_get_api_key_permissions, run_get_api_keys, run_get_master,
        run_get_sub_accounts,
        run_get_effective_fee_rates, run_get_max_maker_rebate, run_get_user_fee_rates,
        run_internal_transfer,
        run_register_api_key, run_register_api_key_with_permissions, run_revoke_api_key,
        run_revoke_api_key_signed, run_set_max_maker_rebate,
        run_set_user_fee_rates, run_transfer_from_perp, run_transfer_from_perp_signed,
        run_transfer_to_perp, run_transfer_to_perp_signed, run_vault_deposit, run_vault_withdraw,
        sub_account::{self, AS_SUB_ACCOUNT_OVERHEAD_GAS},
    },
    batch,
    interface::IPerpDex::{
        addMarketCall, addPositionMarginCall, addPositionMarginSignedCall, asSubAccountCall,
        batchCancelOrdersCall,
        batchCancelOrdersSignedCall, batchPlaceOrdersCall, batchPlaceOrdersSignedCall,
        modifyOrdersCall, modifyOrdersSignedCall, cancelAllOrdersCall, cancelAllOrdersSignedCall,
        modifyOrderCall, modifyOrderSignedCall,
        cancelMarketOrdersCall,
        cancelOrderCall, cancelOrderSignedCall, createSubAccountCall,
        depositInsuranceFundCall, getMasterCall, getSubAccountsCall, internalTransferCall,
        getAccountCall, getAccountMarginCall, getAdminCall, getApiKeyCall, getApiKeysCall,
        getApiKeyPermissionsCall, registerApiKeyWithPermissionsCall,
        getLiquidationQuarantineCall, rearmLiquidationCall,
        cancelAlgoOrderCall, cancelAlgoOrderSignedCall, drainDeferredWorkCall,
        getAlgoOrderCall, getAveragePremiumIndexCall, getBookLevelCall, getBookPricesCall,
        getOpenAlgoOrdersCall, placeAlgoOrderCall, placeAlgoOrderSignedCall,
        getFundingStateCall, getGuardianAddressCall,
        getIndexModeCall, getIndexPriceCall, getInsuranceFundCall, getMarginTiersCall,
        getPriceStalenessCall,
        getMarkPriceCall, getMarketCall, getPriceBandCall,
        getMarketFeeTotalCall, getMarketManagerAddressCall, getOpenOrdersCall,
        getOracleAddressCall, getOrderCall, getOrderTpslCall, getPositionCall,
        getPositionRiskCall,
        getSymbolConfigCall, getTradingStatusCall,
        getMaxMakerRebateCall, getUserFeeRatesCall,
        getEffectiveFeeRatesCall, getFeeRecipientCall, getMarketFeeRatesCall,
        setFeeRecipientCall, setMarketFeeRatesCall, getMarketMinNotionalCall,
        setMarketMinNotionalCall,
        getOpenInterestCall, getWithdrawalLimitCall, setWithdrawalLimitCall,
        initAdminCall, liquidateCall, placeOrderCall, placeOrderSignedCall,
        placeOrderWithTpslCall, placeOrderWithTpslSignedCall, registerApiKeyCall,
        removePositionMarginCall, removePositionMarginSignedCall, revokeApiKeyCall,
        revokeApiKeySignedCall,
        setLeverageCall, setLeverageSignedCall,
        setBasisModeCall, setMarginTiersCall, setMarginTypeCall, setMarginTypeSignedCall,
        setGlobalStatusCall, setGuardianAddressCall, setMarketManagerAddressCall,
        setMarketStatusCall, setOracleAddressCall, setWithdrawalsPausedCall,
        setMaxMakerRebateCall, setUserFeeRatesCall,
        transferAdminCall, transferFromPerpCall, transferFromPerpSignedCall, transferToPerpCall,
        transferToPerpSignedCall, updateIndexPriceCall, updateIndexPriceFromBookCall,
        updateIndexPricesCall, updateMarketCall,
        cancelInsuranceFundWithdrawalCall, executeInsuranceFundWithdrawalCall,
        getPendingInsuranceFundWithdrawalCall, proposeInsuranceFundWithdrawalCall,
        getVaultAddressCall, initVaultCall, vaultDepositCall, vaultWithdrawCall,
        acceptAdminCall, cancelVaultChangeCall, executeVaultChangeCall, getPendingAdminCall,
        getPendingAdminTransferCall,
        getPendingVaultChangeCall, proposeVaultChangeCall,
    },
    margin::margin_type::{run_set_margin_type, run_set_margin_type_signed},
    margin::view::{run_get_account_margin, run_get_position_risk},
    risk::{
        run_add_market, run_add_position_margin, run_add_position_margin_signed,
        run_deposit_insurance_fund,
        run_drain_deferred_work, run_get_admin,
        run_get_average_premium_index, run_get_funding_state, run_get_guardian_address,
        run_get_index_mode, run_get_index_price, run_get_price_staleness,
        run_get_insurance_fund, run_get_margin_tiers, run_get_mark_price, run_get_market,
        run_get_price_band,
        run_get_market_manager, run_get_oracle_address, run_get_position, run_get_symbol_config,
        run_get_trading_status, run_get_vault_address, run_init_admin, run_init_vault,
        run_accept_admin, run_cancel_vault_change, run_execute_vault_change,
        run_get_pending_admin, run_get_pending_admin_transfer, run_get_pending_vault_change,
        run_propose_vault_change,
        run_liquidate, run_remove_position_margin, run_remove_position_margin_signed,
        run_get_liquidation_quarantine, run_rearm_liquidation,
        run_set_global_status, run_set_guardian_address, run_set_leverage,
        run_set_leverage_signed, run_set_margin_tiers, run_set_market_manager,
        run_set_market_status, run_set_withdrawals_paused,
        run_set_basis_mode, run_set_oracle_address, run_transfer_admin, run_update_index_price,
        run_update_index_price_from_book, run_update_index_prices, run_update_market,
        run_cancel_insurance_fund_withdrawal, run_execute_insurance_fund_withdrawal,
        run_get_pending_insurance_fund_withdrawal, run_propose_insurance_fund_withdrawal,
        run_get_fee_recipient, run_get_market_fee_rates, run_set_fee_recipient,
        run_set_market_fee_rates, run_get_withdrawal_limit, run_set_withdrawal_limit,
        run_get_market_min_notional, run_set_market_min_notional, run_cancel_market_orders,
    },
    trading::{
        run_batch_cancel_orders, run_batch_cancel_orders_signed, run_batch_place_orders,
        run_batch_place_orders_signed, run_cancel_all_orders, run_cancel_all_orders_signed,
        run_cancel_order, run_cancel_order_signed,
        run_get_book_level, run_get_book_prices, run_get_market_fee_total, run_get_open_interest,
        run_get_open_orders, run_get_order, run_get_order_tpsl, run_modify_order,
        run_modify_order_signed, run_modify_orders,
        run_modify_orders_signed, run_place_order, run_place_order_signed,
        run_place_order_with_tpsl, run_place_order_with_tpsl_signed,
    },
    CANCEL_ORDER_GAS, MODIFY_ORDER_GAS, PLACE_ORDER_GAS, PLACE_ORDER_WITH_TPSL_GAS,
    UPDATE_INDEX_PRICE_GAS,
};

/// Output of one perp call through the shell — the engine-side mirror of revm's
/// `PrecompileOutput` (same field meanings; the adapter converts 1:1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PerpOutput {
    /// Gas charged for the call (the flat table cost, or the batch envelope).
    pub gas_used: u64,
    /// ABI-encoded return data, or the `Error(string)` payload when `reverted`.
    pub bytes: Bytes,
    /// Whether the call reverted cleanly (business reject).
    pub reverted: bool,
}

impl PerpOutput {
    /// Successful call.
    pub fn new(gas_used: u64, bytes: Bytes) -> Self {
        Self { gas_used, bytes, reverted: false }
    }
    /// Clean revert carrying an ABI-encoded reason.
    pub fn new_reverted(gas_used: u64, bytes: Bytes) -> Self {
        Self { gas_used, bytes, reverted: true }
    }
}

// ── Signed selectors ──────────────────────────────────────────────────────────

/// The seventeen signed selectors: each authenticates an explicit `account` by an ed25519 signature
/// and burns that signature with a STICKY write (the replay guard). [`run_perp_dex_call`] admits
/// them only as a transaction's own call (EOA-direct) — see its caller gate.
pub const SIGNED_SELECTORS: [[u8; 4]; 17] = [
    placeOrderSignedCall::SELECTOR,
    cancelOrderSignedCall::SELECTOR,
    batchPlaceOrdersSignedCall::SELECTOR,
    batchCancelOrdersSignedCall::SELECTOR,
    setLeverageSignedCall::SELECTOR,
    setMarginTypeSignedCall::SELECTOR,
    transferToPerpSignedCall::SELECTOR,
    transferFromPerpSignedCall::SELECTOR,
    placeAlgoOrderSignedCall::SELECTOR,
    cancelAlgoOrderSignedCall::SELECTOR,
    // v44 V5a.
    cancelAllOrdersSignedCall::SELECTOR,
    // v46 A1.
    addPositionMarginSignedCall::SELECTOR,
    removePositionMarginSignedCall::SELECTOR,
    // v46 A2.
    revokeApiKeySignedCall::SELECTOR,
    // v46 B.
    modifyOrdersSignedCall::SELECTOR,
    // v47.
    placeOrderWithTpslSignedCall::SELECTOR,
    modifyOrderSignedCall::SELECTOR,
];

/// Whether `selector` is one of the [`SIGNED_SELECTORS`].
pub fn is_signed_selector(selector: [u8; 4]) -> bool {
    SIGNED_SELECTORS.contains(&selector)
}

// ── Selector table ────────────────────────────────────────────────────────────

/// The selectors a fork introduced, with that fork; a selector not named here exists since
/// [`PerpFork::Launch`].
const FORK_SELECTORS: &[([u8; 4], PerpFork)] = &[
    #[cfg(feature = "test-fork")]
    (crate::fork::test_rules::testForkNoteCall::SELECTOR, PerpFork::TestNext),
];

/// Whether `selector` exists under the rules of `fork`. (Says nothing about an unknown selector.)
pub(crate) fn selector_active(selector: [u8; 4], fork: PerpFork) -> bool {
    FORK_SELECTORS
        .iter()
        .find(|(s, _)| *s == selector)
        .is_none_or(|(_, since)| fork.is_active(*since))
}

/// The table entry of `selector` under the rules of `fork`: `None` for an unknown selector AND for
/// one a later fork introduces, so before its activation a call to it is, to the last unit of gas,
/// the call to an unknown selector that an older binary sees. The only production reader of
/// [`selectors_map`]; a fork that changes a flat gas cost changes it here.
pub(crate) fn selector_entry(selector: [u8; 4], fork: PerpFork) -> Option<(u64, bool)> {
    let &entry = selectors_map().get(&selector)?;
    selector_active(selector, fork).then_some(entry)
}

/// `(gas_cost, can_be_called_in_static_context)`
///
/// For the `batch*` selectors, `modifyOrders(+Signed)` and `updateIndexPrices` `gas_cost` is only the
/// **envelope floor** ([`batch::BASE_BATCH_GAS`]): it drives the early `gas_cost > gas_limit`
/// rejection and the static-context check, while the real charge `BASE_BATCH_GAS + N * unit` is
/// computed from the pre-decode array length in [`run_perp_dex_call`] and is what lands in the
/// returned [`PerpOutput`].
static SELECTORS: OnceLock<HashMap<[u8; 4], (u64, bool)>> = OnceLock::new();

pub(crate) fn selectors_map() -> &'static HashMap<[u8; 4], (u64, bool)> {
    SELECTORS.get_or_init(|| {
        let mut m = HashMap::new();
        #[cfg(feature = "test-fork")]
        m.insert(crate::fork::test_rules::testForkNoteCall::SELECTOR, (30_000, false));
        // Admin
        m.insert(initAdminCall::SELECTOR, (30_000, false));
        m.insert(transferAdminCall::SELECTOR, (30_000, false));
        // Two-step admin (spec Q8): `acceptAdmin` is the admin-setter tier (two scalar writes, one
        // log); `getPendingAdmin` the scalar-getter tier.
        m.insert(acceptAdminCall::SELECTOR, (30_000, false));
        m.insert(getPendingAdminCall::SELECTOR, (5_000, true));
        // v44 V2c (spec §2.9): one small blob read for three words — the scalar-getter tier of
        // `getPendingVaultChange`, whose shape it mirrors. Not signed.
        m.insert(getPendingAdminTransferCall::SELECTOR, (5_000, true));
        m.insert(getAdminCall::SELECTOR, (5_000, true));
        // Account
        //
        // ── THE `+10_000` ON EVERY SELECTOR THAT EMITS `AccountBalanceChanged` EXACTLY ONCE ──
        //
        // Publishing one snapshot folds `margin::view::index_account_wallet_balances` over the user's
        // market index. Charging nothing for it would leave these selectors buying a fold PLUS their
        // writes for less than a read selector pays for a fold alone — and `transferToPerp(1)` /
        // `transferFromPerp(1)` are freely spammable, so the brake really would weaken. So: one
        // snapshot-fold added to each selector whose emission count is exactly 1.
        //
        // **The surcharge is 10_000, halved from the 20_000 it was.** It was set at one
        // `getAccount`-equivalent when the event carried the whole eleven-field roll-up and the emit
        // path genuinely ran `index_account_scalars`. The payload is now three BALANCES, and the fold
        // behind it is a different, much cheaper walk:
        //
        //     per market      wide fold (getAccount)      snapshot fold (now)
        //     loads           2  {market, position}       1  {position}
        //     maint. margin   ≤8-band tier walk           —
        //     unrealized PnL  calc_value_i64 + add        —
        //     ooIM            open_order_margin           —
        //
        // At `MAX_USER_MARKETS` = 16 that is ≤ 18 `_ref` loads against ≤ 33, with the per-market
        // arithmetic gone entirely: 0.55× the loads and none of the derived math. `getAccount` stays
        // at 20_000 because it still buys the wide fold, so the ratio anchors the surcharge at half of
        // it. Rounding the load ratio up to 1/2 rather than down is the deliberately conservative
        // direction, and it keeps the surcharge inside the table's "walks a per-user list" family
        // instead of dropping it to the 5_000 scalar-getter tier — this fold does still walk ≤ 16
        // markets, which is the whole reason `getAccount` was moved out of that tier.
        //
        //     deposit               70_000 → 60_000    withdraw             70_000 → 60_000
        //       (both since deleted: the custody vault's `vaultDeposit` / `vaultWithdraw` are 40_000,
        //        see "Custody vault" below)
        //     transferToPerp        40_000 → 30_000    transferFromPerp     40_000 → 30_000
        //     addPositionMargin     50_000 → 40_000    removePositionMargin 50_000 → 40_000
        //     depositInsuranceFund  50_000 → 40_000    withdrawInsuranceFund 50_000 → 40_000
        //       (`withdrawInsuranceFund` since deleted: its 72-hour successor
        //        `executeInsuranceFundWithdrawal` keeps the 40_000, see "Insurance Fund" below)
        //     setLeverage           40_000 → 30_000    setLeverageSigned    40_000 → 30_000
        //
        // Every selector in this group is a NON-TRADING path, so it is still served by the coalescing
        // drain — one snapshot per touched user per call
        // (`storage::flush_account_snapshots`) — and "emission count is exactly 1" remains a property
        // of the selector rather than a per-write coincidence: each of these touches one account. (The
        // TRADING paths no longer go through the drain; they publish per fill / per order. That does
        // not reach these entries — see the `placeOrder` note below for the one it does reach.)
        // `addPositionMargin` / `removePositionMargin` were flagged as OVER-paying even at 20_000
        // (they went from two folds to one under coalescing and nothing was clawed back); halving the
        // surcharge collects that correction in passing rather than as a separate decision.
        //
        // FLAT per selector throughout. Dynamic or per-event metering for this precompile was
        // rejected outright, so the number is one constant per selector regardless of how many users
        // a call ends up publishing for.
        //
        // ⚠️ DELIBERATELY NOT RAISED: `placeOrder` / `cancelOrder` (and therefore the batch per-item
        // units, which are defined as those constants so they cannot drift), `liquidate`,
        // `updateIndexPrice`. Reasons, per selector, are on those entries. Note the direction of the
        // count changed with the per-event granularity: these used to emit strictly FEWER events than
        // when their price was last examined (which is why none of them moved DOWN), and a
        // fill-heavy call now emits MORE — one row per maker FILL instead of one per distinct maker.
        // That is a constant factor on a term these prices already under-model by an unbounded factor
        // (N settlements, N `Trade` + N `PositionChanged` logs, N position + N account writes, all at
        // one flat price), and the marginal snapshot is the cheapest thing in a fill: it reads
        // NOTHING, because the maker's wallet is already in the registry working copy and the
        // `Σ pos.margin` leg is one `i64` captured when that maker joined. FLAT per selector
        // throughout — dynamic or per-event metering for this precompile was rejected outright.
        m.insert(transferToPerpCall::SELECTOR, (30_000, false));
        m.insert(transferFromPerpCall::SELECTOR, (30_000, false));
        // The signed variants are priced AT PARITY with their direct siblings, which is the
        // convention every other signed selector already follows (`setLeverage` /
        // `setLeverageSigned` are both 30_000; `placeOrderSigned` reuses `PLACE_ORDER_GAS`). They do
        // strictly more work — one ed25519 `verify_strict` plus the burn (two or three seen-log
        // writes) and the seen log's bounded GC (at most 11 more) — so
        // parity is a standing under-charge across the whole signed surface, not something these two
        // introduce. Worth revisiting as one decision for all seventeen signed selectors rather than
        // diverging here; the note at `transferToPerp` about `(1)`-sized calls being freely
        // spammable applies to these too.
        m.insert(transferToPerpSignedCall::SELECTOR, (30_000, false));
        m.insert(transferFromPerpSignedCall::SELECTOR, (30_000, false));
        // `getAccount` is the account-level margin roll-up over the per-user market index, so it is
        // priced in the "walks a per-user list" tier (20_000) alongside `getPositionRisk` /
        // `getOpenOrders`, NOT the 5_000 scalar-getter tier it used to sit in.
        //
        // The LOADS did not change: at 5_000 it already walked the index through
        // `derived_available_balance` (≤ MAX_USER_MARKETS = 16 markets × {market, position} = ≤ 33
        // `_ref` loads — it was ≤ 66 with the `+ {MarketHot, sell list}` the read-time `Ask` re-fold
        // needed, before the R12 freeze put both aggregates in the position blob), and the
        // index-driven roll-up reaches exactly the same set — the added work is pure arithmetic (a ≤8-band maintenance
        // tier walk and `Σ isolatedWallet`, both off values already in hand). What changed is what
        // the selector BUYS: it now returns everything `getAccountMargin` returns, which is priced
        // at 50_000 for ≤64 ids, i.e. ~781/market. Leaving `getAccount` at 5_000 would make it the
        // cheap way to buy 16 markets of the same margin math — a 16× pricing gap between two
        // selectors doing identical per-market work. 20_000 closes it with margin: it is 1.6× the
        // rate `getAccountMargin` charges for the same 16 markets (50_000 × 16/64 = 12_500).
        // FLAT per selector, never per-item — dynamic metering for this precompile was rejected.
        //
        // ⚠️ RE-EXAMINED AND DELIBERATELY LEFT AT 20_000 when the return grew `positions[]` — one
        // full `AccountPosition` row per market in place of the bare `uint64[] marketIds`. That is a
        // real change to what the selector BUYS, so it was decided rather than inherited:
        //
        // * The WALK did not move. Same market set, same `{market, position}` per member, same
        //   `≤ 33 _ref` loads. The rows are the fold's own `MarginInfo`s KEPT instead of discarded
        //   (`margin::view::fold_account_margin`) — no extra load, no second pass, no extra
        //   arithmetic. The dominant cost of this selector is untouched.
        // * What DID grow is the encoded output: 960 → 8_640 bytes at the 16-market cap (MEASURED),
        //   exactly 9×. That is one bounded allocation and ~8.6 KB of ABI encoding, orders of
        //   magnitude below a single storage load — and the caller pays the EVM's own memory-expansion
        //   and returndata gas for it separately, metered by the interpreter, not by us. The
        //   `MAX_USER_MARKETS` = 16 bound is what keeps it a constant rather than a lever.
        // * Raising it would push the wrong way. This shape exists so a backend stops issuing
        //   `getAccount` + N × `getPositionRisk`; that `1 + N` costs 20_000 + 16 × 20_000 = 340_000 and
        //   makes the node do ~64 loads instead of ~33 for the SAME answer. Pricing the consolidated
        //   call above the walk it actually performs would tax the cheaper access pattern and subsidise
        //   the more expensive one.
        // * The pre-existing asymmetry — `getAccount` doing up to 16× `getPositionRisk`'s per-market
        //   work at the same flat price — is UNCHANGED by this and is not settled here. It is a
        //   question about the whole "walks a per-user list" tier (`getOpenOrders` / `getBookPrices`
        //   are flat over per-user/per-book lists too), and it should be re-tiered as a tier if it is
        //   re-tiered at all, not opportunistically on the one selector a return-shape change touched.
        //
        //
        // ⚠️ RE-EXAMINED AND LEFT AT 20_000 AGAIN when every `positions[]` row grew
        // `liquidationPrice`. Same argument as the row array itself, one level down: the WALK does
        // not move, only the encoded output grows. The added work is a liquidation SEARCH per row,
        // and it performs ZERO storage loads — `margin::view::margin_info_of` runs it on the tier
        // table and the `(amount, vQuote, margin)` triple it is already holding, so the ≤ 33 `_ref`
        // loads that dominate this selector are untouched. What it costs is ~128 iterations of a
        // handful of `i128` multiplications plus a ≤ MAX_MARGIN_TIERS = 16 band walk — ~64 for the
        // domain bound and ~64 for the bisection — bounded by MAX_USER_MARKETS = 16 rows, i.e.
        // ~2_048 such iterations worst case against ~33 storage loads. A single load is orders of
        // magnitude more expensive than all of them together, which is the same reasoning that
        // priced `getPositionRisk` AT the tuple selector it replaced rather than above it.
        // Raising it would push the wrong way for the same reason as above, and harder: the whole
        // point of the field being on the row is that a backend rendering N markets stops issuing
        // `getAccount` + N × `getPositionRisk` (20_000 + 16 × 20_000 = 340_000 and ~64 loads) for an
        // answer this one call already holds — and, unlike the `1 + N` shape, holds CONSISTENTLY.
        // The 20_000 is asserted by `margin::view::tests::get_account`, so a silent drift fails.
        //
        // ⚠️ RE-EXAMINED AND LEFT AT 20_000 for cross P2. The walk is unchanged — the cross fold
        // (`margin::view::CrossSums`) is accumulated from the SAME `{market, position}` pair per
        // member, with no `FundingState` load (pending funding is priced off the `Market`'s mirror
        // of the funding index) — and a CROSSED row's liquidation price is the same zero-load
        // bisection with a different margin term. Two appended `int64`/`uint64` words.
        m.insert(getAccountCall::SELECTOR, (20_000, true));
        // 30_000 → 80_000 for the sub-account push-down: a master's rates are also written to each
        // of its ≤ `MAX_SUB_ACCOUNTS` = 10 subs. Each extra write is one account load plus an
        // in-place two-field `mutate_account` (no snapshot — fee rates are not in the event
        // payload) and one `UserFeeRatesUpdated` log, i.e. the 5_000 scalar tier: 30_000 for the
        // master's own write, unchanged, + 10 × 5_000. FLAT at the worst case (a full family), so the
        // price does not depend on how many subs the target happens to have. Admin-only, so this is
        // honesty rather than a spam brake.
        m.insert(setUserFeeRatesCall::SELECTOR, (80_000, false));
        m.insert(getUserFeeRatesCall::SELECTOR, (5_000, true));
        m.insert(getMarketFeeTotalCall::SELECTOR, (5_000, true));
        // The maker-rebate bound `R`: one scalar write + one log, the admin-setter tier of
        // `setOracleAddress`; the getter is the 5_000 scalar-read tier.
        m.insert(setMaxMakerRebateCall::SELECTOR, (30_000, false));
        m.insert(getMaxMakerRebateCall::SELECTOR, (5_000, true));
        // Freeze round (spec Q9 / Q36). `setMarketFeeRates`: one load-modify-save of the `Market`
        // blob and one log — `updateMarket`'s 50_000. `setFeeRecipient`: one scalar write and one
        // log plus the two vault reads of its address check — the 30_000 role-setter tier
        // (`setMarketManagerAddress`). The three reads are the 5_000 scalar-getter tier:
        // `getMarketFeeRates` one `Market` `_ref`, `getEffectiveFeeRates` that plus the account
        // `_ref`, `getFeeRecipient` one or two scalars (`frcp`, and the admin when it is unset)
        // for its two words. None signed (a multisig may CALL them).
        m.insert(setMarketFeeRatesCall::SELECTOR, (50_000, false));
        m.insert(getMarketFeeRatesCall::SELECTOR, (5_000, true));
        m.insert(getEffectiveFeeRatesCall::SELECTOR, (5_000, true));
        m.insert(setFeeRecipientCall::SELECTOR, (30_000, false));
        m.insert(getFeeRecipientCall::SELECTOR, (5_000, true));
        // v44 V4 (spec §2.9). `setMarketMinNotional`: one load-modify-save of the `Market` blob and
        // one log — `setMarketFeeRates`' 50_000. `getMarketMinNotional`: one `Market` `_ref` — the
        // 5_000 scalar-getter tier of `getMarketFeeRates`. Neither signed (a multisig may CALL
        // them). The placement check itself adds one `calc_value` on the already-loaded market and
        // no read, so `placeOrder` and the batch prices are unchanged.
        m.insert(setMarketMinNotionalCall::SELECTOR, (50_000, false));
        m.insert(getMarketMinNotionalCall::SELECTOR, (5_000, true));
        // Freeze round D2 / D3 (spec Q20, Q25). `setWithdrawalLimit`: one scalar-blob
        // load-modify-save and one log — the 30_000 admin-setter tier. `getWithdrawalLimit`: one
        // blob read (and `pvlt` when a limit is set) — the 5_000 scalar-getter tier, like
        // `getOpenInterest` (one `mhot` read). `vaultWithdraw` and `vaultDeposit` keep their 40_000
        // below although each now reads and writes the window too (Q20, §10 H1: the tier absorbs
        // one more small blob on a call off the hot path, and the backend's gas limits stay put).
        // None signed.
        m.insert(setWithdrawalLimitCall::SELECTOR, (30_000, false));
        m.insert(getWithdrawalLimitCall::SELECTOR, (5_000, true));
        m.insert(getOpenInterestCall::SELECTOR, (5_000, true));
        // Custody vault (spec Q8). `vaultDeposit` / `vaultWithdraw` are one account RMW + one
        // snapshot — `transferToPerp`'s 30_000 work — plus one scalar read (the vault address; and
        // the withdrawal pause for `vaultWithdraw`): the 40_000 tier of `addPositionMargin` /
        // `depositInsuranceFund`. The retired `deposit` / `withdraw` (60_000) also paid for two
        // ERC-20 slot read-modify-writes that no longer exist. Not static: both write. Called by
        // the vault, a contract, with CALL — allowed by the caller gate (not a signed selector).
        m.insert(vaultDepositCall::SELECTOR, (40_000, false));
        m.insert(vaultWithdrawCall::SELECTOR, (40_000, false));
        // `initVault`: the admin-setter tier (`setGuardianAddress`), one more cold account read
        // (the code-kind check) inside it. `getVaultAddress`: the scalar-getter tier.
        m.insert(initVaultCall::SELECTOR, (30_000, false));
        m.insert(getVaultAddressCall::SELECTOR, (5_000, true));
        // The vault change (spec Q8): propose / cancel / execute read and write a scalar or two
        // and log — the admin-setter tier (`proposeVaultChange`'s cold code read inside it, like
        // `initVault`'s). Not static: all three write. `executeVaultChange` is called by the vault,
        // a contract, with CALL (not a signed selector). The read is the scalar-getter tier.
        m.insert(proposeVaultChangeCall::SELECTOR, (30_000, false));
        m.insert(cancelVaultChangeCall::SELECTOR, (30_000, false));
        m.insert(executeVaultChangeCall::SELECTOR, (30_000, false));
        m.insert(getPendingVaultChangeCall::SELECTOR, (5_000, true));
        // Sub-accounts (P1)
        //
        // `createSubAccount` 50_000: two account writes (the new sub's blob, the master's
        // `sub_count`) — the work `setUserFeeRates` priced at 30_000 for one — plus the three guard
        // loads on the derived address (account, market index, API-key ids) and a string-carrying
        // log. Rounded UP to the retired `deposit`'s pre-surcharge base (its 60_000 less the 10_000
        // snapshot surcharge, which does not apply here) rather than down because every call creates a
        // PERMANENT account record (no delete), so this is the price of state growth, capped at 10
        // per master. It publishes no `AccountBalanceChanged` (no balance moves), so no snapshot
        // surcharge applies.
        m.insert(createSubAccountCall::SELECTOR, (50_000, false));
        // `asSubAccount`: the table entry is only the wrapper's OVERHEAD and the floor (see
        // `sub_account::AS_SUB_ACCOUNT_OVERHEAD_GAS`). The real charge — inner selector's cost (its
        // batch `BASE_BATCH_GAS + N * unit` for an inner batch) + overhead — is computed pre-dispatch
        // in `run_perp_dex_call`, exactly like the batch selectors' dynamic gas. Not static: every
        // whitelisted inner selector mutates.
        m.insert(asSubAccountCall::SELECTOR, (AS_SUB_ACCOUNT_OVERHEAD_GAS, false));
        // `internalTransfer` 50_000 = `transferFromPerp`'s 30_000 (one account RMW, the derived-
        // available fold on a PERP source, one snapshot) + 10_000 for the SECOND account RMW + 10_000
        // for the SECOND `AccountBalanceChanged` snapshot (the "+10_000 per snapshot" rule at the top
        // of this block). FLAT at that worst case (two distinct accounts); the `from == to` shape
        // touches one and still pays it.
        m.insert(internalTransferCall::SELECTOR, (50_000, false));
        // Views: one account `_ref` load (+ ≤ 10 keccaks of a 42-byte preimage for the list) — the
        // scalar-getter tier.
        m.insert(getSubAccountsCall::SELECTOR, (5_000, true));
        m.insert(getMasterCall::SELECTOR, (5_000, true));
        // Roles
        m.insert(setMarketManagerAddressCall::SELECTOR, (30_000, false));
        m.insert(getMarketManagerAddressCall::SELECTOR, (5_000, true));
        m.insert(setOracleAddressCall::SELECTOR, (30_000, false));
        m.insert(getOracleAddressCall::SELECTOR, (5_000, true));
        m.insert(setGuardianAddressCall::SELECTOR, (30_000, false));
        m.insert(getGuardianAddressCall::SELECTOR, (5_000, true));
        // Emergency stop: every setter is one role check plus one small read-modify-write (the
        // `Market` blob, or the global blob) and one log — the `setOracleAddress` admin-setter
        // tier, flat. An idempotent repeat writes nothing and pays the same. The read is the
        // 5_000 scalar-getter tier (one market `_ref` + one global blob).
        m.insert(setMarketStatusCall::SELECTOR, (30_000, false));
        m.insert(setGlobalStatusCall::SELECTOR, (30_000, false));
        m.insert(setWithdrawalsPausedCall::SELECTOR, (30_000, false));
        m.insert(getTradingStatusCall::SELECTOR, (5_000, true));
        // v44 V5b (spec §2.9 — a placeholder in an existing tier; the chain team decides): the
        // subsidised sweep tier of `updateIndexPrice` (oracle-only) and `drainDeferredWork`
        // (permissionless), 50_000, below. FLAT for up to `MAX_MARKET_CANCEL_PER_CALL` = 256
        // removals — each a cancel-sized operation (a book detach or a conditional retire, an
        // order delete, one log), no matching, no settlement — plus at most one rewrite per
        // trigger level and the basis reset. Callable only by the admin or the guardian, only on a
        // HALTED market, and every unit of it is permanent progress: the drain converges in
        // ⌈live / 256⌉ calls and then pays 50_000 for a few reads.
        m.insert(cancelMarketOrdersCall::SELECTOR, (50_000, false));
        // Market management
        m.insert(addMarketCall::SELECTOR, (100_000, false));
        m.insert(updateMarketCall::SELECTOR, (50_000, false));
        m.insert(getMarkPriceCall::SELECTOR, (5_000, true));
        m.insert(getMarketCall::SELECTOR, (5_000, true));
        // v44 V2a (spec §2.9): one `Market` `_ref` for two words — the scalar-getter tier of
        // `getMarketFeeRates`. Not signed (a multisig may CALL it).
        m.insert(getPriceBandCall::SELECTOR, (5_000, true));
        // Risk table: setter mirrors addMarket's admin-write cost; getter is a plain view (its
        // derived effective-rate / `cum` / cap columns are arithmetic over the table already
        // inside the one `Market` blob it reads — no extra load).
        m.insert(setMarginTiersCall::SELECTOR, (100_000, false));
        // Mirrors setMarginTiers: an admin load-modify-save of one Market blob.
        m.insert(setBasisModeCall::SELECTOR, (100_000, false));
        m.insert(getMarginTiersCall::SELECTOR, (5_000, true));
        // Leverage
        //
        // +10_000 each, and it is NO LONGER for a snapshot: `setLeverage` publishes NO
        // `AccountBalanceChanged` at all.
        //
        // The surcharge was added when the trigger widened to the position write, on the grounds that
        // `setLeverage` "now publishes exactly one". The note added in the same breath conceded the
        // problem — "the narrowed payload makes this snapshot carry no CHANGED field" — and it was
        // kept as the fail-safe direction. Adding `reason` removed that option: a row with no changed
        // field has no truthful reason, and every available label is one a consumer would act on. So
        // the write now takes `storage::save_position_leverage_only`, which marks nobody, and the
        // selector is silent for the same reason a pure placement and a pure cancel are — nothing it
        // can move is in the payload. Full argument on that function.
        //
        // The number stays at 30_000 anyway, and not out of inertia:
        // `risk::rebalance_order_margin_for_leverage` walks the per-user market index on its own
        // (`margin::view::derived_available_balance_with`), which is exactly the "walks a per-user
        // list" work this 10_000 tier prices. Dropping it back to 20_000 would weaken a spam brake to
        // reflect the removal of work that is still being done by a different line.
        m.insert(setLeverageCall::SELECTOR, (30_000, false));
        m.insert(setLeverageSignedCall::SELECTOR, (30_000, false));
        // Margin type (cross P1): priced WITH `setLeverage`, both paths, flat — the same shape of
        // work: one market + one position `_ref` load, a settings-only position write that marks
        // nobody, one log, and (signed) the same verify + burn. In place of `setLeverage`'s
        // per-user index walk it reads the three per-(user, market) order lists (`-4047`: book
        // buys, book sells, conditionals), and from cross P2 the account for `-2023`. No
        // `AccountBalanceChanged` is published (see `storage::save_position_margin_type_only`),
        // so there is no snapshot surcharge to add.
        m.insert(setMarginTypeCall::SELECTOR, (30_000, false));
        m.insert(setMarginTypeSignedCall::SELECTOR, (30_000, false));
        // `getSymbolConfig`: priced with `getPosition` (5_000), not with the derived margin views.
        // It is the same load set as `getPosition` — one position `_ref` and one market `_ref`, both
        // scalar blobs — and then pure in-register arithmetic: a walk of a table bounded by
        // MAX_MARGIN_TIERS = 16 that is already resident inside the `Market` it just read. No
        // per-user list, no order lists, no per-market walk, so none of the work the 20_000 tier
        // prices is present. FLAT, per selector.
        m.insert(getSymbolConfigCall::SELECTOR, (5_000, true));
        // Trading
        //
        // NOT raised for the `AccountBalanceChanged` snapshot, on purpose — and under the coalesced
        // trigger both of these now emit STRICTLY FEWER events than the price was set against:
        //
        // * `cancelOrder` emits NOTHING. A cancel moves no money (no escrow) and no position state —
        //   it only shrinks `Bid`/`Ask` — so it writes through `save_position_reservation_only`, which
        //   marks nobody. Binance is measured to push no `ACCOUNT_UPDATE` for a cancel either (R14).
        // * `placeOrder` emits nothing on a NON-CROSSING placement, for the same reason: resting is an
        //   aggregates-only write. (Two dead reasons have been recorded here before — "resting moves
        //   no money and writes no account", then "resting DOES emit, off the gate's own walk". The
        //   live reason is neither: resting genuinely moves `availableBalance`, and we are silent
        //   anyway because we are matching a measured venue. See
        //   `storage::mark_account_snapshot_dirty`.)
        //   A CROSSING placement emits **one snapshot per FILL plus one for the taker's order** —
        //   `F + 1` for F consumed maker orders, where `F ≥ N` for N distinct makers (it was `N + 1`
        //   under per-user coalescing, and `N + 4` under the original per-write emission). The
        //   marginal fill row costs **zero loads**: it is derived from the `MatchRegistry` working
        //   copy that fill just mutated, with `Σ pos.margin` reconstructed from one `i64` captured at
        //   `get_or_load`, so it is an `i64` add and a log. The taker's row is the only one that folds
        //   anything, and that fold is the three-balance one — a single account `_ref` load against
        //   state already resident.
        //   And `PLACE_ORDER_GAS` has always been flat over an
        //   unbounded-in-N match (N settlements, N `Trade` + N `PositionChanged` logs, N position + N
        //   account writes): the fold is a constant factor on a term this price already under-models.
        //   If the flat-vs-N mismatch is to be priced, it should be priced as such, not here.
        m.insert(placeOrderCall::SELECTOR, (PLACE_ORDER_GAS, false));
        // v47 (spec §2; the chain team decides): the entry and the two conditional orders it can
        // become, each at the price of placing one. Paid here, up front, because the legs are
        // created wherever the entry ends, usually in a call its owner does not pay for. For the
        // taker who ends other users' entries they are one more constant factor on the makers'
        // work this table does not price (above): at most two order writes and one list write per
        // entry, one trigger-level write per distinct trigger price and two price-list writes.
        //
        // Nor does it price the conditional orders that end with a position, whatever the selector
        // whose match ends it: the match examines up to 128
        // (`algo::MAX_DEAD_CONDITIONAL_SCANS_PER_MATCH`) and cancels the ones bound to a position
        // that ended. That is a record, a log and, for a trailing stop, its place in the trailing
        // queues each; the owner's list once per account; and the trigger levels and price lists
        // once for all of them.
        m.insert(placeOrderWithTpslCall::SELECTOR, (PLACE_ORDER_WITH_TPSL_GAS, false));
        m.insert(cancelOrderCall::SELECTOR, (CANCEL_ORDER_GAS, false));
        // v44 V5a (spec §2.9 — a placeholder in an existing tier; the chain team decides). FLAT,
        // anchored on `liquidate` (150_000), which runs the same `cancel_all_orders_for_market`
        // (≤ 200 removals: `MAX_OPEN_ORDERS_PER_MARKET` counts book and conditional orders
        // together) plus a close.
        //
        // ⚠️ DELIBERATELY much cheaper per removal than the other cancel selectors: 200 removals
        // cost 200_000 here against `BASE_BATCH_GAS + 200 × CANCEL_ORDER_GAS` = 20_000 + 200 ×
        // 80_000 = 16_020_000 through `batchCancelOrders` — same caller, same removals, about 80×
        // less per removal. The justification is the STP precedent (the `updateIndexPrice` note
        // below): every removed order already paid at least `PLACE_ORDER_GAS` (200_000) to rest,
        // more than its cancel costs. An order that leaves its price level costs a pass over the
        // level, which lists everybody's orders; the call makes one per price, however many of the
        // caller's orders rest there. An empty call is ≤ 3 reads. A per-order price would make the
        // emergency "cancel everything" button the most expensive way to reduce risk.
        m.insert(cancelAllOrdersCall::SELECTOR, (200_000, false));
        // Batch place / cancel: floor only — see the doc comment on SELECTORS.
        m.insert(
            batchCancelOrdersCall::SELECTOR,
            (batch::BASE_BATCH_GAS, false),
        );
        m.insert(
            batchPlaceOrdersCall::SELECTOR,
            (batch::BASE_BATCH_GAS, false),
        );
        // v46 B: floor only, like the batches — the real charge is `batch::modify_gas` over both
        // pre-decode lengths (spec Q27).
        m.insert(modifyOrdersCall::SELECTOR, (batch::BASE_BATCH_GAS, false));
        // v47 (`docs/perpdex-v47-modify-order-spec.md` §7; the chain team decides): one cancel and
        // one placement with TP/SL, whichever of its three outcomes the call has.
        m.insert(modifyOrderCall::SELECTOR, (MODIFY_ORDER_GAS, false));
        m.insert(getOrderCall::SELECTOR, (5_000, true));
        // v47: one order read, as `getOrder`.
        m.insert(getOrderTpslCall::SELECTOR, (5_000, true));
        m.insert(getOpenOrdersCall::SELECTOR, (20_000, true));
        m.insert(getBookPricesCall::SELECTOR, (20_000, true));
        m.insert(getBookLevelCall::SELECTOR, (20_000, true));
        // Positions
        m.insert(getPositionCall::SELECTOR, (5_000, true));
        // Derived margin views: pure reads (`can_be_static`). Priced like `getOpenOrders`
        // (20_000) because the per-market row walks the same two per-user order lists; the
        // account roll-up does that once per market id and is bounded by
        // `margin::view::MAX_MARGIN_INFO_MARKETS`.
        //
        // `getPositionRisk` INHERITED this 20_000 from `getMarginInfo`, the flat-tuple selector it
        // replaced and which is now deleted. It is a strict superset of that call and priced at it
        // deliberately: the load set is identical (one market `_ref`, one position `_ref`, and in
        // debug the same two order lists), and the extra `liquidationPrice` adds ZERO loads — it
        // bisects `is_above_maintenance_margin` over ~64 iterations of a handful of `i128`
        // multiplications plus a walk of the MAX_MARGIN_TIERS = 16 table already resident in the
        // `Market` this call read, and ~64 more for its domain bound. That is orders of magnitude
        // below one storage load. Pricing the superset above the call it supersedes would have
        // taxed the only remaining single-market accessor. FLAT, per selector.
        //
        // Cross P2: a row for an OPEN position CROSSED in force is a function of the whole cross
        // account (its liquidation price depends on the cross wallet and every other cross leg),
        // so that row also walks the user's market index — ≤ MAX_USER_MARKETS × {market, position}
        // = ≤ 33 `_ref` loads, exactly `getAccount`'s walk, which this tier already prices at
        // 20_000. Every other row (ISOLATED, or flat) keeps its two loads.
        m.insert(getPositionRiskCall::SELECTOR, (20_000, true));
        m.insert(getAccountMarginCall::SELECTOR, (50_000, true));
        // +10_000 each for the single `AccountBalanceChanged` snapshot they emit (see "Account").
        m.insert(addPositionMarginCall::SELECTOR, (40_000, false));
        m.insert(removePositionMarginCall::SELECTOR, (40_000, false));
        // v46 A1 (spec §2.8 — a placeholder in an existing tier; the chain team decides): at parity
        // with the direct pair, the signed-parity convention (see `transferToPerpSigned`).
        m.insert(addPositionMarginSignedCall::SELECTOR, (40_000, false));
        m.insert(removePositionMarginSignedCall::SELECTOR, (40_000, false));
        // Liquidation
        //
        // NOT raised: a liquidation emits one snapshot per maker FILL in the close sweep (those makers
        // are ordinary counterparties, so they get the per-fill rule), plus one per DISTINCT other
        // address from the drain — the liquidated user and each ADL counterparty, whose residual,
        // clearance fee and ADL legs all still coalesce into a single settled row each. The liquidated
        // user is deliberately NOT published at the close (`match_order` skips the taker emit when
        // `liquidation_close`): the close is one leg of a liquidation that goes on to charge a
        // clearance fee and possibly settle a residual, so a row there would be a half-liquidated
        // account. It is protocol-driven risk work whose flat price already spans an orderbook close
        // plus an ADL loop bounded only by `adl_budget` — the same flat-vs-unbounded structure as
        // `placeOrder`, and a zero-load row per fill does not move it.
        m.insert(liquidateCall::SELECTOR, (150_000, false));
        // v46 E (spec §2.8, placeholders in existing tiers; the chain team decides). The re-arm is
        // an admin setter writing one flag (a position's or the account's) and one log — the
        // `setMarketStatus` tier; the view walks the per-user market index — `getAccount`'s tier.
        m.insert(rearmLiquidationCall::SELECTOR, (30_000, false));
        m.insert(getLiquidationQuarantineCall::SELECTOR, (20_000, true));
        // API key management
        m.insert(registerApiKeyCall::SELECTOR, (30_000, false));
        m.insert(revokeApiKeyCall::SELECTOR, (20_000, false));
        // v46 A2 (spec §2.8, a placeholder): at parity with `revokeApiKey`.
        m.insert(revokeApiKeySignedCall::SELECTOR, (20_000, false));
        m.insert(getApiKeyCall::SELECTOR, (5_000, true));
        m.insert(getApiKeysCall::SELECTOR, (10_000, true));
        // v46 D (spec §2.8, placeholders in existing tiers; the chain team decides). The scoped
        // registration loads up to `MAX_API_KEY_MARKETS` = 30 markets to check them, so it sits in
        // the 50_000 tier of `updateIndexPrice` / `drainDeferredWork`; the view reads one key, in
        // `getApiKeys`' tier.
        m.insert(registerApiKeyWithPermissionsCall::SELECTOR, (50_000, false));
        m.insert(getApiKeyPermissionsCall::SELECTOR, (10_000, true));
        // Signed order submission (relayer path)
        m.insert(placeOrderSignedCall::SELECTOR, (PLACE_ORDER_GAS, false));
        // v47: at parity with `placeOrderWithTpsl`, the signed-parity convention.
        m.insert(placeOrderWithTpslSignedCall::SELECTOR, (PLACE_ORDER_WITH_TPSL_GAS, false));
        m.insert(modifyOrderSignedCall::SELECTOR, (MODIFY_ORDER_GAS, false));
        m.insert(cancelOrderSignedCall::SELECTOR, (CANCEL_ORDER_GAS, false));
        // v44 V5a: at parity with `cancelAllOrders` (the signed-parity convention above; see the
        // `cancelAllOrders` entry for why 200_000 is flat).
        m.insert(cancelAllOrdersSignedCall::SELECTOR, (200_000, false));
        // Batch place / cancel (signed): floor only — see the doc comment on SELECTORS.
        m.insert(
            batchCancelOrdersSignedCall::SELECTOR,
            (batch::BASE_BATCH_GAS, false),
        );
        m.insert(
            batchPlaceOrdersSignedCall::SELECTOR,
            (batch::BASE_BATCH_GAS, false),
        );
        // v46 B: floor only, as `modifyOrders`.
        m.insert(modifyOrdersSignedCall::SELECTOR, (batch::BASE_BATCH_GAS, false));
        // Insurance Fund
        // +10_000 each for the single `AccountBalanceChanged` snapshot they emit (see "Account").
        m.insert(depositInsuranceFundCall::SELECTOR, (40_000, false));
        m.insert(getInsuranceFundCall::SELECTOR, (5_000, true));
        // The 72-hour withdrawal (spec §12.2; `withdrawInsuranceFund` is deleted, Q25). Propose and
        // cancel read and write a scalar or two and log — the admin-setter tier, like the vault
        // change. Execute also reads and writes the admin's account and the fund and publishes the
        // admin's snapshot: the deleted immediate withdrawal's 40_000. The read is a 5_000 view.
        // Not static: the three write. None is signed, so a contract (a multisig) may CALL them.
        m.insert(proposeInsuranceFundWithdrawalCall::SELECTOR, (30_000, false));
        m.insert(cancelInsuranceFundWithdrawalCall::SELECTOR, (30_000, false));
        m.insert(executeInsuranceFundWithdrawalCall::SELECTOR, (40_000, false));
        m.insert(getPendingInsuranceFundWithdrawalCall::SELECTOR, (5_000, true));
        // Index price
        //
        // NOT raised: the in-process liquidation sweep here can emit many snapshots (one per maker fill
        // across a cap-50 sweep, plus one per distinct other address from the drain), and this selector
        // was ALREADY the largest flat-price-vs-work gap in the table for exactly that reason. It is
        // oracle-only (v44 V2b), not user-spammable, and pricing the sweep is a separate decision
        // from this event.
        //
        // STILL NOT RAISED for the out-of-band expiry sweep added alongside the liquidation sweep
        // (`risk::run_out_of_band_expiry_sweep`), and the numbers are why. Its cap is
        // `MAX_BAND_EXPIRIES_PER_UPDATE` = 64 orders, each costing roughly what one `cancelOrder`
        // costs INSIDE the engine (a book detach, a per-user entry removal, an aggregates-only
        // position write, an order delete, one log — no matching, no settlement, no account write;
        // like `cancelOrder`, it also creates the legs of an entry with TP/SL that had filled: two
        // records, the owner's conditional list, their places in the trigger index, three logs).
        // Priced at the `CANCEL_ORDER_GAS` rate that would be 64 × 80_000 = 5_120_000; the sweep it
        // sits next to is already 50 liquidations, each of which does a cancel-ALL plus a full
        // market-order close through the book plus settlement plus up to `ADL_BUDGET_PER_UPDATE`
        // = 128 ADL fills. So the addition is a small fraction of a gap this entry already accepts
        // deliberately, on a selector no user can call. Raising 50_000 by 5.1M to "cover" the new
        // term while leaving the far larger existing term uncovered would be arbitrary; the honest
        // statement is that this selector is subsidised by design and the new work does not change
        // that. FLAT, per selector — dynamic or per-item metering for this precompile was rejected
        // outright.
        //
        // NOR for self-trade prevention on the trigger leg. A fired conditional walks the book
        // under the STP mode it inherited, and under `EXPIRE_MAKER` there is no per-order cancel
        // limit: one fire cancels every own order it meets on the opposite side, at most
        // `MAX_OPEN_ORDERS_PER_MARKET` - 1 = 199 (the conditional counted against its owner's 200
        // and left its list before it was placed). The trigger leg places at most
        // `MAX_TRIGGER_ACTIONS_PER_UPDATE` = 30 orders per call (v44 V3; the liquidations get the
        // rest of `MAX_SWEEP_ACTIONS_PER_UPDATE` = 50), so STP adds at most 30 × 199 = 5_970
        // cancel-sized operations per tick (and per `drainDeferredWork`, which runs the same
        // sweeps). That is the same order as the liquidation leg's cancel-all — up to 200 orders
        // for each of 50 liquidated owners — and it is bounded by the per-market open-order cap.
        // Unlike that leg it needs no insolvency: anyone holding a conditional and opposite-side
        // orders can queue the work into the oracle transaction. But every unit of it removes an
        // order that already paid `PLACE_ORDER_GAS` to rest, which is more than the cancel costs.
        // Deliberately not priced, for the reasons above. A fire that places nothing walks no book
        // and adds no STP; those are capped on their own at `MAX_NOOP_FIRES_PER_UPDATE` = 64 per
        // call (v44 V3), each a level rewrite, a per-user list write, a delete and two logs with no
        // matching — at most 64 retirements, the size of the band GC above, and not priced either.
        //
        // NOR for the conditional orders that end with a position (v47; `placeOrderWithTpsl` above
        // says what one costs). The placing fires and the liquidation closes of a tick are at most
        // 50 matches, so at most 50 × 128 = 6_400 cancels, about as many as self-trade prevention
        // can add. As there, each removes an order that paid at least `PLACE_ORDER_GAS` when it was
        // placed.
        m.insert(updateIndexPriceCall::SELECTOR, (UPDATE_INDEX_PRICE_GAS, false));
        // v47: floor only, like the batches. The real charge is one `updateIndexPrice` per market
        // of the pre-decode length, `BASE_BATCH_GAS + N × UPDATE_INDEX_PRICE_GAS`: 320_000 for six,
        // 820_000 for the cap of 16. The sweeps stay unpriced for the reasons above; every cap
        // counted there is per MARKET, so one call can do the work of N pushes.
        m.insert(updateIndexPricesCall::SELECTOR, (batch::BASE_BATCH_GAS, false));
        // Same 50_000 as `updateIndexPrice`: the two run the IDENTICAL downstream tail (mark
        // recompute, premium accumulation, band expiry, liquidation sweep), and the book path
        // trades one external-price validation for one MarketHot read plus one small blob.
        m.insert(updateIndexPriceFromBookCall::SELECTOR, (50_000, false));
        // Same 50_000 as `updateIndexPrice`, for the same reason: it runs the SAME two sweeps and
        // nothing else, so it cannot cost more than the call it is draining after. Permissionless,
        // so the subsidy is open to anyone — bounded because the work is bounded (the sweep caps)
        // AND because every unit of it is permanent progress: a spammer calling it in a loop drains
        // the backlog and then pays 50_000 for a market read and a `false`.
        // Conditional (algo) orders. Placement writes one order blob, one level FIFO, one sorted
        // price list and one per-user list — four small blobs and no matching, so it is cheaper
        // than `placeOrder`, which may walk the book. Priced AT `placeOrder` anyway rather than
        // lower: the two are substitutes from a spammer's point of view and pricing the cheaper
        // one below the dearer one would just move spam onto it.
        m.insert(placeAlgoOrderCall::SELECTOR, (PLACE_ORDER_GAS, false));
        m.insert(placeAlgoOrderSignedCall::SELECTOR, (PLACE_ORDER_GAS, false));
        m.insert(cancelAlgoOrderCall::SELECTOR, (CANCEL_ORDER_GAS, false));
        m.insert(cancelAlgoOrderSignedCall::SELECTOR, (CANCEL_ORDER_GAS, false));
        m.insert(getAlgoOrderCall::SELECTOR, (5_000, true));
        m.insert(getOpenAlgoOrdersCall::SELECTOR, (5_000, true));
        m.insert(drainDeferredWorkCall::SELECTOR, (50_000, false));
        m.insert(getIndexPriceCall::SELECTOR, (5_000, true));
        // v46 C (spec §2.8): `getIndexPrice`'s tier — one `Market` read.
        m.insert(getPriceStalenessCall::SELECTOR, (5_000, true));
        m.insert(getIndexModeCall::SELECTOR, (5_000, true));
        m.insert(getFundingStateCall::SELECTOR, (5_000, true));
        m.insert(getAveragePremiumIndexCall::SELECTOR, (5_000, true));
        m
    })
}

// ── Revert encoding ───────────────────────────────────────────────────────────

/// Encode `msg` as a Solidity `Error(string)` revert payload so that ethers.js
/// can decode `e.reason` from the returned bytes.
///
/// Layout: selector(4) | offset(32) | length(32) | data(padded to 32)
/// selector = keccak256("Error(string)")[0..4] = 0x08c379a0
fn encode_revert_string(msg: &str) -> primitives::Bytes {
    const SELECTOR: [u8; 4] = [0x08, 0xc3, 0x79, 0xa0];
    let msg_bytes = msg.as_bytes();
    let msg_len = msg_bytes.len();
    let padded = (msg_len + 31) / 32 * 32;

    let mut data = Vec::with_capacity(4 + 32 + 32 + padded);
    data.extend_from_slice(&SELECTOR);
    // offset to the string data = 0x20 (32)
    let mut buf = [0u8; 32];
    buf[31] = 0x20;
    data.extend_from_slice(&buf);
    // string length
    let mut buf = [0u8; 32];
    buf[24..].copy_from_slice(&(msg_len as u64).to_be_bytes());
    data.extend_from_slice(&buf);
    // string bytes, right-padded with zeros
    data.extend_from_slice(msg_bytes);
    data.resize(4 + 32 + 32 + padded, 0u8);

    primitives::Bytes::from(data)
}


// ── Entry point ───────────────────────────────────────────────────────────────

pub fn run_perp_dex_call<H: PerpHost>(
    input_bytes: &[u8],
    gas_limit: u64,
    caller: Address,
    _value: U256,
    is_static: bool,
    context: &mut H,
) -> Result<PerpOutput, PerpError> {
    // #16d: the perp commitment is folded ONCE at block end (`finalize_block_commitment` from the
    // block executor), not per call — so there is no per-call commitment work in this entry point.
    let selector: [u8; 4] = input_bytes
        .get(..4)
        .and_then(|s| s.try_into().ok())
        .ok_or(PerpError::StatefulInvalidInput)?;

    let fork = context.fork();
    let base_gas_used = match selector_entry(selector, fork) {
        Some((gas_cost, can_be_static)) => {
            if gas_cost > gas_limit {
                return Err(PerpError::OutOfGas);
            }
            if is_static && !can_be_static {
                return Err(PerpError::StaticRestrictionViolation);
            }
            gas_cost
        }
        None => return Err(PerpError::StatefulInvalidInput),
    };

    // Dynamic-gas batch selectors. The table cost checked above is only the envelope FLOOR; the real
    // charge is `BASE_BATCH_GAS + N * unit`, where `N` is read PRE-DECODE from the calldata (this
    // decision has to precede ABI decoding). Done here — before the dispatch, before any write — so
    // an insufficient `gas_limit` is a clean `OutOfGas` with zero writes, exactly like the fixed-cost
    // check above. `None` means "not a batch selector", or "the length word is untrustworthy", in
    // which case only the floor is charged and the handler produces the clean revert.
    //
    // `asSubAccount` takes the same path: its real charge is its INNER selector's charge (flat, or
    // that inner batch's dynamic cost) plus a fixed overhead, decided here from the calldata alone
    // so an under-funded wrapper is the same clean pre-write `OutOfGas`. See
    // `sub_account::as_sub_account_dynamic_gas`.
    let mut charged_gas = base_gas_used;
    if let Some(cost) = batch::batch_dynamic_gas(selector, fork, input_bytes)
        .or_else(|| sub_account::as_sub_account_dynamic_gas(selector, fork, input_bytes))
    {
        if cost > gas_limit {
            return Err(PerpError::OutOfGas);
        }
        charged_gas = cost;
    }

    // Who may call. Decided before any write and before the call's own checkpoint below (which
    // raises the depth). Frame depth: a transaction's own call executes at depth 1 (0 when unit
    // tests invoke this entry directly); a call a contract makes is deeper.
    //
    // * A contract may call with CALL (and STATICCALL, for the views): `caller` is then the
    //   contract itself, so it acts on its OWN account and nobody else's (a multisig admin, a smart
    //   wallet) — or, for the custody vault, in the one role only the current vault holds
    //   (`vaultDeposit` / `vaultWithdraw` / `executeVaultChange`, checked by those handlers against
    //   `caller`). That is
    //   sound because the call is atomic with its caller: the call's writes sit under the EVM frame
    //   checkpoints, so a frame above that reverts later rolls them back too — perp state on both
    //   tiers and logs (see the backstop). A vault whose token transfer fails after the engine
    //   debited a withdrawal reverts, and the debit is undone with it.
    // * DELEGATECALL / CALLCODE are refused: they run this code on behalf of the calling contract,
    //   and a DELEGATECALL also inherits ITS caller — a contract a user merely calls could act as
    //   that user (place orders, `internalTransfer` their funds out), or one the vault calls could
    //   act as the vault. The handler records the
    //   call's target; it is this address only for a direct call.
    // * A host that cannot tell (no target recorded) keeps the old rule: EOA-direct only.
    // * Signed selectors stay EOA-direct only. Their replay burn is STICKY — it survives every
    //   revert in the transaction — so from a contract, anyone holding a user's signed payload
    //   could run it and then revert the frame above: the action undone, the signature burned.
    //
    // The in-process liquidation sweep is a plain function call inside this same frame, unaffected.
    //
    // A refusal is a clean revert with its reason (charged like any business reject), so the
    // calling contract can read it; nothing has been written, so there is nothing to roll back.
    let depth = context.call_depth();
    let refusal = match context.call_target() {
        Some(target) if target != crate::PERP_DEX_ADDRESS => {
            Some("perpdex: DELEGATECALL and CALLCODE are not allowed")
        }
        None if depth > 1 => Some("perpdex: EOA direct calls only"),
        _ if depth > 1 && is_signed_selector(selector) => {
            Some("perpdex: signed calls must be sent directly by an EOA")
        }
        _ => None,
    };
    if let Some(reason) = refusal {
        return Ok(PerpOutput::new_reverted(charged_gas, encode_revert_string(reason)));
    }

    // Write witnesses, sampled before the call's own checkpoint: a REVERTED exit that wrote more
    // than its sticky writes and those its handler declared means validate-then-apply was violated
    // (the backstop below rolls it back; see `record_backstop_rollback`). Diagnostic only.
    let writes_before = context.perp_write_count();
    let sticky_before = context.perp_sticky_write_count();

    // ── The undo backstop: the call's own savepoint ──
    //
    // Every failed call is rolled back to here, whatever it wrote — perp state on both tiers
    // (sticky writes re-applied, so a rejected signed call keeps its signature burned), logs, and
    // the EVM journal's warm marks. validate-then-apply stays the rule for business rejects: a
    // reject still decides before it writes, except the refused placement of a `modifyOrder`, which
    // relies on this rollback and declares its writes (`storage::declare_rollback`). And this is
    // what guarantees that an overflow or any other unexpected error fails only its own transaction
    // and never leaves a partial perp write set behind.
    //
    // Below it, a SYSTEM transaction's sweeps catch a faulted ITEM themselves (T4,
    // `crate::sweep_skip`): the item's own checkpoint rolls it back and the loop skips it, so one
    // bad liquidation candidate, trigger fire or out-of-band expiry never reaches this backstop
    // and the tick stands. A `Fatal` is caught by neither. (Structural faults — a corrupt index,
    // trailing structure, level FIFO or registry — are outside every item and still come here:
    // amendment A11. In `updateIndexPrices` they end at the market's step instead, which has its
    // own checkpoint too, `risk::run_update_index_prices`.)
    //
    // Taken before `begin_perp_call`, the call's first touch of the live store: a store installed
    // by this call is covered too (it starts with an empty undo log; see the journal's
    // `perp_live_init`).
    let cp = context.checkpoint();

    // Open the call for `AccountBalanceChanged` coalescing: drop any marks a PREVIOUS call left
    // un-drained (it reverted, so it published nothing — see `storage::flush_account_snapshots`).
    // This has to be here and not at a tx/block boundary: the set lives in the live typed store,
    // which the journal keeps for the whole BLOCK.
    crate::storage::begin_perp_call(context);
    #[cfg(test)]
    let undo_start = context.live().undo_len();

    // Dispatch — note: no `?` here; errors are caught below and converted to
    // clean REVERT output so ethers.js can read `e.reason`.
    let result = dispatch(selector, input_bytes, caller, context);

    // ── The coalesced account snapshots: one per STILL-marked user, in address order, LAST ──
    //
    // SUCCESS PATH ONLY, and this is the whole reason it sits between the dispatch and the output:
    // a reverted call must publish nothing (the backstop rolls back whatever it wrote, logs
    // included), and a snapshot taken after the dispatch is a settled account state rather
    // than one of the half-updated intermediates the old per-write emission produced. Never
    // nested: the engine makes no EVM call of its own, so no other perp call can start inside this
    // one and no inner call can drain early (a contract's several perp calls in one transaction run
    // one after another); the liquidation sweep and the batch drivers are plain calls in this same
    // frame and coalesce into this drain. See `storage::flush_account_snapshots`.
    //
    // "STILL-marked" is the granularity change: the trading paths publish at their own economic
    // events — one per FILL for a maker, one per ORDER for a taker — and clear those users' marks
    // (`storage::clear_account_snapshot_mark`), so what reaches this drain is the non-trading writes
    // plus the incidental fee recipient. A user who moved AGAIN after their direct emit stays marked
    // and is drained here too, which is the fail-safe direction.
    //
    // A drain failure is folded back into `result` so it takes the same clean-revert path a dispatch
    // error takes (rolled back by the backstop, counted by the same witness). Only a pathological
    // account can get there — the same exposure the write-site emission had.
    let result = result.and_then(|bytes| {
        crate::storage::flush_account_snapshots(context)?;
        // The fault sweeps' last failpoint (a deferred fault, or one after the call's last write
        // reaching here): an inlined no-op without the test-only `fault-inject` feature.
        crate::fault::check()?;
        Ok(bytes)
    });

    match result {
        Ok(bytes) => {
            #[cfg(test)]
            crate::storage::level_check::check_call(context, undo_start);
            context.checkpoint_commit();
            // The snapshots are FREE — the call is charged only `charged_gas` (the flat per-selector
            // cost, or `BASE_BATCH_GAS + N * unit` for a batch selector, or the inner charge +
            // overhead for `asSubAccount`). Never per event, never dynamic: per-event metering for
            // this precompile was rejected outright.
            Ok(PerpOutput::new(charged_gas, bytes))
        }
        // Fatal + shell errors propagate as-is (a halt-class / precompile-level error, never a
        // revert) — but rolled back first like any failure, so the guarantee holds on every host
        // and the journal depth stays balanced. On chain the handler then discards the whole
        // transaction (`discard_tx`), which also drops the sticky writes this revert re-applied.
        Err(
            e @ (PerpError::Fatal(_)
            | PerpError::OutOfGas
            | PerpError::StaticRestrictionViolation
            | PerpError::StatefulInvalidInput),
        ) => {
            context.checkpoint_revert(cp);
            // A test that continues with direct handler calls must not see this call's state.
            crate::events::reset_log_group_guard();
            Err(e)
        }
        // All other errors become a clean REVERT with an ABI-encoded reason
        // string, so ethers.js exposes `e.reason` to the caller.
        Err(error) => {
            // Non-sticky writes this call made: the ones the backstop is about to roll back. Sticky
            // writes (the signed-call replay burn and its GC) are meant to survive the reject and
            // are not a violation; nor are the writes the handler DECLARED (`modifyOrder` alone:
            // the order is taken out of the book before its placement can be refused). May
            // under-count after a batch flush (the folded working-set count drops there), never
            // over-count.
            let rolled_back = context
                .perp_write_count()
                .saturating_sub(writes_before)
                .saturating_sub(
                    context
                        .perp_sticky_write_count()
                        .saturating_sub(sticky_before),
                )
                .saturating_sub(crate::storage::declared_rollback(context));
            context.checkpoint_revert(cp);
            crate::events::reset_log_group_guard();
            if rolled_back > 0 {
                record_backstop_rollback(selector, input_bytes, rolled_back, &error);
            }
            Ok(PerpOutput::new_reverted(
                charged_gas,
                encode_revert_string(&error.to_string()),
            ))
        }
    }
}

/// Records a REVERTED call whose non-sticky perp writes the undo backstop just rolled back — a
/// validate-then-apply violation: the reject was decided after the path had started writing.
///
/// `rolled_back` leaves out what the handler declared with `storage::declare_rollback`: a
/// `modifyOrder` whose placement refuses has already taken the order out, on purpose. It declares
/// exactly those writes, and only for such a refusal (`trading::modify_order`), so a fault in the
/// same call is still counted here.
///
/// State is safe either way (the rollback is exact), so in production this is a diagnostic only:
/// the selector and a process-wide count ([`last_perp_write_then_revert`]). Not a halt and not an
/// assertion, deliberately — every node running the same code takes the same branch, and the
/// transaction's outcome (a revert with zero effects) is already correct.
///
/// Under `cfg(test)` it is STRICT: it panics, unless the thread holds [`allow_backstop`]. That
/// keeps the test-time guarantee the retired commit-only tripwire gave — every reject reachable
/// through the shell in this crate's tests is write-clean — without any production effect. Tests
/// that provoke a write-then-fail on purpose (the fault sweeps, the backstop test) hold the guard.
#[cold]
#[inline(never)]
fn record_backstop_rollback(
    selector: [u8; 4],
    input_bytes: &[u8],
    rolled_back: u64,
    error: &PerpError,
) {
    // Under `asSubAccount` the handler that wrote is the INNER one: report its selector, not the
    // envelope's, or every wrapped violation reads as `asSubAccount`.
    let reported = if selector == asSubAccountCall::SELECTOR {
        asSubAccountCall::abi_decode_validate(input_bytes)
            .ok()
            .and_then(|a| a.data.get(..4).and_then(|s| <[u8; 4]>::try_from(s).ok()))
            .unwrap_or(selector)
    } else {
        selector
    };
    let sel = u32::from_be_bytes(reported);
    LAST_WRITE_THEN_REVERT_SELECTOR.store(sel, core::sync::atomic::Ordering::Relaxed);
    PERP_WRITE_THEN_REVERT_COUNT.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    #[cfg(test)]
    if !backstop::allowed() {
        // Why an assertion here and not a test per reject path: the class is "ANY reject reachable
        // after ANY perp write", and enumerating reject paths can only ever pin the ones already
        // known. This is the fixed point every path funnels through. It is how the val0 leak at
        // block 1,098,719 (a rest-margin reject after `match_order` had flushed) would be caught.
        panic!(
            "validate-then-apply VIOLATED: selector {sel:#010x} reverted after {rolled_back} \
             non-sticky perp write(s) (error: {error}). The undo backstop rolled them back, so \
             state is safe, but the path decided to reject AFTER it had started writing. Fix the \
             PATH, not this assertion: move the DECISION above the first write. That is usually \
             cheaper than it looks — the val0 leak was fixed by hoisting the write barrier past a \
             rest decision that was already write-clean (see `trading::MatchOutcome`), not by \
             rewriting the path. Making the outcome a partial success instead is a LAST resort: \
             it has to be an outcome the order-lifecycle contract can express. A test that \
             provokes this on purpose holds `call::allow_backstop()`."
        );
    }
    #[cfg(not(test))]
    let _ = (rolled_back, error);
}

/// **The selector → handler table** — the one place a selector is routed to its handler.
///
/// Factored out of [`run_perp_dex_call`] so `asSubAccount` can run its inner call through EXACTLY
/// the handlers a direct call reaches, with `caller` replaced by the sub-account
/// (`account::sub_account::run_as_sub_account`). Everything that must happen ONCE per call — the
/// gas charge, the static check, the caller gate, the undo backstop (the call's own checkpoint
/// and its write witness) and the `AccountBalanceChanged` snapshot open/flush — stays in
/// `run_perp_dex_call` and is deliberately NOT in here, so an inner call can neither re-open nor
/// drain the snapshot set nor open a second backstop.
///
/// No `?` on the handlers: the result is returned as-is and the caller decides what an error
/// becomes. A selector with no arm is a loud `Fatal` — the table and this match drifting apart.
pub(crate) fn dispatch<H: PerpHost>(
    selector: [u8; 4],
    input_bytes: &[u8],
    caller: Address,
    context: &mut H,
) -> Result<Bytes, PerpError> {
    match selector {
        // Admin
        s if s == initAdminCall::SELECTOR => run_init_admin(input_bytes, context),
        s if s == transferAdminCall::SELECTOR => run_transfer_admin(input_bytes, caller, context),
        s if s == acceptAdminCall::SELECTOR => run_accept_admin(input_bytes, caller, context),
        s if s == getPendingAdminCall::SELECTOR => run_get_pending_admin(input_bytes, context),
        s if s == getPendingAdminTransferCall::SELECTOR => {
            run_get_pending_admin_transfer(input_bytes, context)
        }
        s if s == getAdminCall::SELECTOR => run_get_admin(input_bytes, context),
        // Account
        // Custody vault
        s if s == vaultDepositCall::SELECTOR => run_vault_deposit(input_bytes, caller, context),
        s if s == vaultWithdrawCall::SELECTOR => run_vault_withdraw(input_bytes, caller, context),
        s if s == initVaultCall::SELECTOR => run_init_vault(input_bytes, caller, context),
        s if s == getVaultAddressCall::SELECTOR => run_get_vault_address(input_bytes, context),
        s if s == proposeVaultChangeCall::SELECTOR => {
            run_propose_vault_change(input_bytes, caller, context)
        }
        s if s == cancelVaultChangeCall::SELECTOR => {
            run_cancel_vault_change(input_bytes, caller, context)
        }
        s if s == executeVaultChangeCall::SELECTOR => {
            run_execute_vault_change(input_bytes, caller, context)
        }
        s if s == getPendingVaultChangeCall::SELECTOR => {
            run_get_pending_vault_change(input_bytes, context)
        }
        s if s == transferToPerpCall::SELECTOR => {
            run_transfer_to_perp(input_bytes, caller, context)
        }
        s if s == transferFromPerpCall::SELECTOR => {
            run_transfer_from_perp(input_bytes, caller, context)
        }
        s if s == transferToPerpSignedCall::SELECTOR => {
            run_transfer_to_perp_signed(input_bytes, context)
        }
        s if s == transferFromPerpSignedCall::SELECTOR => {
            run_transfer_from_perp_signed(input_bytes, context)
        }
        s if s == getAccountCall::SELECTOR => run_get_account(input_bytes, context),
        s if s == setUserFeeRatesCall::SELECTOR => {
            run_set_user_fee_rates(input_bytes, caller, context)
        }
        s if s == getUserFeeRatesCall::SELECTOR => run_get_user_fee_rates(input_bytes, context),
        s if s == getMarketFeeTotalCall::SELECTOR => run_get_market_fee_total(input_bytes, context),
        s if s == setMaxMakerRebateCall::SELECTOR => {
            run_set_max_maker_rebate(input_bytes, caller, context)
        }
        s if s == getMaxMakerRebateCall::SELECTOR => run_get_max_maker_rebate(input_bytes, context),
        // Freeze round: market default fee rates (D1) and the fee recipient (D5)
        s if s == setMarketFeeRatesCall::SELECTOR => {
            run_set_market_fee_rates(input_bytes, caller, context)
        }
        s if s == getMarketFeeRatesCall::SELECTOR => run_get_market_fee_rates(input_bytes, context),
        // v44 V4: the market's minimum order notional
        s if s == setMarketMinNotionalCall::SELECTOR => {
            run_set_market_min_notional(input_bytes, caller, context)
        }
        s if s == getMarketMinNotionalCall::SELECTOR => {
            run_get_market_min_notional(input_bytes, context)
        }
        s if s == getEffectiveFeeRatesCall::SELECTOR => {
            run_get_effective_fee_rates(input_bytes, context)
        }
        s if s == setFeeRecipientCall::SELECTOR => {
            run_set_fee_recipient(input_bytes, caller, context)
        }
        s if s == getFeeRecipientCall::SELECTOR => run_get_fee_recipient(input_bytes, context),
        // Freeze round: the global withdrawal limit (D2) and open interest (D3)
        s if s == setWithdrawalLimitCall::SELECTOR => {
            run_set_withdrawal_limit(input_bytes, caller, context)
        }
        s if s == getWithdrawalLimitCall::SELECTOR => {
            run_get_withdrawal_limit(input_bytes, context)
        }
        s if s == getOpenInterestCall::SELECTOR => run_get_open_interest(input_bytes, context),
        // Sub-accounts
        s if s == createSubAccountCall::SELECTOR => {
            run_create_sub_account(input_bytes, caller, context)
        }
        s if s == asSubAccountCall::SELECTOR => run_as_sub_account(input_bytes, caller, context),
        s if s == internalTransferCall::SELECTOR => {
            run_internal_transfer(input_bytes, caller, context)
        }
        s if s == getSubAccountsCall::SELECTOR => run_get_sub_accounts(input_bytes, context),
        s if s == getMasterCall::SELECTOR => run_get_master(input_bytes, context),
        // Roles
        s if s == setMarketManagerAddressCall::SELECTOR => {
            run_set_market_manager(input_bytes, caller, context)
        }
        s if s == getMarketManagerAddressCall::SELECTOR => {
            run_get_market_manager(input_bytes, context)
        }
        s if s == setOracleAddressCall::SELECTOR => {
            run_set_oracle_address(input_bytes, caller, context)
        }
        s if s == getOracleAddressCall::SELECTOR => run_get_oracle_address(input_bytes, context),
        s if s == setGuardianAddressCall::SELECTOR => {
            run_set_guardian_address(input_bytes, caller, context)
        }
        s if s == getGuardianAddressCall::SELECTOR => {
            run_get_guardian_address(input_bytes, context)
        }
        // Emergency stop
        s if s == setMarketStatusCall::SELECTOR => {
            run_set_market_status(input_bytes, caller, context)
        }
        s if s == setGlobalStatusCall::SELECTOR => {
            run_set_global_status(input_bytes, caller, context)
        }
        s if s == setWithdrawalsPausedCall::SELECTOR => {
            run_set_withdrawals_paused(input_bytes, caller, context)
        }
        s if s == getTradingStatusCall::SELECTOR => run_get_trading_status(input_bytes, context),
        s if s == cancelMarketOrdersCall::SELECTOR => {
            run_cancel_market_orders(input_bytes, caller, context)
        }
        // Market management
        s if s == addMarketCall::SELECTOR => run_add_market(input_bytes, caller, context),
        s if s == updateMarketCall::SELECTOR => run_update_market(input_bytes, caller, context),
        s if s == getMarkPriceCall::SELECTOR => run_get_mark_price(input_bytes, context),
        s if s == getMarketCall::SELECTOR => run_get_market(input_bytes, context),
        s if s == getPriceBandCall::SELECTOR => run_get_price_band(input_bytes, context),
        s if s == setMarginTiersCall::SELECTOR => {
            run_set_margin_tiers(input_bytes, caller, context)
        }
        s if s == getMarginTiersCall::SELECTOR => run_get_margin_tiers(input_bytes, context),
        // Leverage
        s if s == setLeverageCall::SELECTOR => run_set_leverage(input_bytes, caller, context),
        s if s == setLeverageSignedCall::SELECTOR => run_set_leverage_signed(input_bytes, context),
        s if s == getSymbolConfigCall::SELECTOR => run_get_symbol_config(input_bytes, context),
        // Margin type
        s if s == setMarginTypeCall::SELECTOR => run_set_margin_type(input_bytes, caller, context),
        s if s == setMarginTypeSignedCall::SELECTOR => {
            run_set_margin_type_signed(input_bytes, context)
        }
        // Trading
        s if s == placeOrderCall::SELECTOR => run_place_order(input_bytes, caller, context),
        s if s == placeOrderWithTpslCall::SELECTOR => {
            run_place_order_with_tpsl(input_bytes, caller, context)
        }
        s if s == cancelOrderCall::SELECTOR => run_cancel_order(input_bytes, caller, context),
        s if s == cancelAllOrdersCall::SELECTOR => {
            run_cancel_all_orders(input_bytes, caller, context)
        }
        s if s == batchCancelOrdersCall::SELECTOR => {
            run_batch_cancel_orders(input_bytes, caller, context)
        }
        s if s == batchCancelOrdersSignedCall::SELECTOR => {
            run_batch_cancel_orders_signed(input_bytes, context)
        }
        s if s == batchPlaceOrdersCall::SELECTOR => {
            run_batch_place_orders(input_bytes, caller, context)
        }
        s if s == batchPlaceOrdersSignedCall::SELECTOR => {
            run_batch_place_orders_signed(input_bytes, context)
        }
        s if s == modifyOrderCall::SELECTOR => run_modify_order(input_bytes, caller, context),
        s if s == modifyOrderSignedCall::SELECTOR => run_modify_order_signed(input_bytes, context),
        s if s == modifyOrdersCall::SELECTOR => run_modify_orders(input_bytes, caller, context),
        s if s == modifyOrdersSignedCall::SELECTOR => {
            run_modify_orders_signed(input_bytes, context)
        }
        s if s == getOrderCall::SELECTOR => run_get_order(input_bytes, context),
        s if s == getOrderTpslCall::SELECTOR => run_get_order_tpsl(input_bytes, context),
        s if s == getOpenOrdersCall::SELECTOR => run_get_open_orders(input_bytes, context),
        s if s == getBookPricesCall::SELECTOR => run_get_book_prices(input_bytes, context),
        s if s == getBookLevelCall::SELECTOR => run_get_book_level(input_bytes, context),
        // Positions
        s if s == getPositionCall::SELECTOR => run_get_position(input_bytes, context),
        s if s == getPositionRiskCall::SELECTOR => run_get_position_risk(input_bytes, context),
        s if s == getAccountMarginCall::SELECTOR => run_get_account_margin(input_bytes, context),
        s if s == addPositionMarginCall::SELECTOR => {
            run_add_position_margin(input_bytes, caller, context)
        }
        s if s == removePositionMarginCall::SELECTOR => {
            run_remove_position_margin(input_bytes, caller, context)
        }
        s if s == addPositionMarginSignedCall::SELECTOR => {
            run_add_position_margin_signed(input_bytes, context)
        }
        s if s == removePositionMarginSignedCall::SELECTOR => {
            run_remove_position_margin_signed(input_bytes, context)
        }
        // Liquidation
        s if s == liquidateCall::SELECTOR => run_liquidate(input_bytes, caller, context),
        s if s == rearmLiquidationCall::SELECTOR => {
            run_rearm_liquidation(input_bytes, caller, context)
        }
        s if s == getLiquidationQuarantineCall::SELECTOR => {
            run_get_liquidation_quarantine(input_bytes, context)
        }
        // API key management
        s if s == registerApiKeyCall::SELECTOR => {
            run_register_api_key(input_bytes, caller, context)
        }
        s if s == revokeApiKeyCall::SELECTOR => run_revoke_api_key(input_bytes, caller, context),
        s if s == revokeApiKeySignedCall::SELECTOR => {
            run_revoke_api_key_signed(input_bytes, context)
        }
        s if s == getApiKeyCall::SELECTOR => run_get_api_key(input_bytes, context),
        s if s == getApiKeysCall::SELECTOR => run_get_api_keys(input_bytes, context),
        s if s == registerApiKeyWithPermissionsCall::SELECTOR => {
            run_register_api_key_with_permissions(input_bytes, caller, context)
        }
        s if s == getApiKeyPermissionsCall::SELECTOR => {
            run_get_api_key_permissions(input_bytes, context)
        }
        // Signed order submission (relayer path)
        s if s == placeOrderSignedCall::SELECTOR => run_place_order_signed(input_bytes, context),
        s if s == placeOrderWithTpslSignedCall::SELECTOR => {
            run_place_order_with_tpsl_signed(input_bytes, context)
        }
        s if s == cancelOrderSignedCall::SELECTOR => run_cancel_order_signed(input_bytes, context),
        s if s == cancelAllOrdersSignedCall::SELECTOR => {
            run_cancel_all_orders_signed(input_bytes, context)
        }
        // Insurance Fund
        s if s == depositInsuranceFundCall::SELECTOR => {
            run_deposit_insurance_fund(input_bytes, caller, context)
        }
        s if s == proposeInsuranceFundWithdrawalCall::SELECTOR => {
            run_propose_insurance_fund_withdrawal(input_bytes, caller, context)
        }
        s if s == cancelInsuranceFundWithdrawalCall::SELECTOR => {
            run_cancel_insurance_fund_withdrawal(input_bytes, caller, context)
        }
        s if s == executeInsuranceFundWithdrawalCall::SELECTOR => {
            run_execute_insurance_fund_withdrawal(input_bytes, caller, context)
        }
        s if s == getPendingInsuranceFundWithdrawalCall::SELECTOR => {
            run_get_pending_insurance_fund_withdrawal(input_bytes, context)
        }
        s if s == getInsuranceFundCall::SELECTOR => run_get_insurance_fund(input_bytes, context),
        // Index price
        s if s == updateIndexPriceCall::SELECTOR => {
            run_update_index_price(input_bytes, caller, context)
        }
        s if s == updateIndexPricesCall::SELECTOR => {
            run_update_index_prices(input_bytes, caller, context)
        }
        s if s == updateIndexPriceFromBookCall::SELECTOR => {
            run_update_index_price_from_book(input_bytes, caller, context)
        }
        // Conditional (algo) orders
        s if s == placeAlgoOrderCall::SELECTOR => {
            crate::trading::algo::run_place_algo_order(input_bytes, caller, context)
        }
        s if s == cancelAlgoOrderCall::SELECTOR => {
            crate::trading::algo::run_cancel_algo_order(input_bytes, caller, context)
        }
        s if s == getAlgoOrderCall::SELECTOR => crate::trading::algo::run_get_algo_order(input_bytes, context),
        s if s == getOpenAlgoOrdersCall::SELECTOR => {
            crate::trading::algo::run_get_open_algo_orders(input_bytes, context)
        }
        s if s == placeAlgoOrderSignedCall::SELECTOR => {
            crate::trading::algo::run_place_algo_order_signed(input_bytes, context)
        }
        s if s == cancelAlgoOrderSignedCall::SELECTOR => {
            crate::trading::algo::run_cancel_algo_order_signed(input_bytes, context)
        }
        s if s == drainDeferredWorkCall::SELECTOR => run_drain_deferred_work(input_bytes, context),
        #[cfg(feature = "test-fork")]
        s if s == crate::fork::test_rules::testForkNoteCall::SELECTOR => {
            crate::fork::test_rules::run_test_fork_note(input_bytes, context)
        }
        s if s == getIndexPriceCall::SELECTOR => run_get_index_price(input_bytes, context),
        s if s == getPriceStalenessCall::SELECTOR => run_get_price_staleness(input_bytes, context),
        s if s == getIndexModeCall::SELECTOR => run_get_index_mode(input_bytes, context),
        s if s == setBasisModeCall::SELECTOR => run_set_basis_mode(input_bytes, caller, context),
        s if s == getFundingStateCall::SELECTOR => run_get_funding_state(input_bytes, context),
        s if s == getAveragePremiumIndexCall::SELECTOR => {
            run_get_average_premium_index(input_bytes, context)
        }
        // Unreachable: the selector-table gate in `run_perp_dex_call` rejects unknown selectors
        // before dispatch, and `asSubAccount` only forwards whitelisted (tabled) ones. Loud fatal
        // (not a panic) if map and match ever drift apart.
        _ => Err(PerpError::Fatal("perpdex: selector dispatch mismatch".into())),
    }
}

/// The undo backstop's diagnostic: the selector of the last failed call whose non-sticky perp
/// writes the backstop rolled back (a validate-then-apply violation; see
/// `record_backstop_rollback`). Under `asSubAccount`, the inner selector.
pub static LAST_WRITE_THEN_REVERT_SELECTOR: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);
/// Process-wide count of failed calls whose non-sticky perp writes the undo backstop rolled back
/// (validate-then-apply violations).
pub static PERP_WRITE_THEN_REVERT_COUNT: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);

/// Returns `(count, last_selector)` of failed calls whose non-sticky perp writes the undo backstop
/// rolled back (validate-then-apply violations) so far.
pub fn last_perp_write_then_revert() -> (u64, u32) {
    (
        PERP_WRITE_THEN_REVERT_COUNT.load(core::sync::atomic::Ordering::Relaxed),
        LAST_WRITE_THEN_REVERT_SELECTOR.load(core::sync::atomic::Ordering::Relaxed),
    )
}

/// Test-only opt-out of the strict backstop check ([`record_backstop_rollback`]): while the
/// returned guard lives, a reverted call that rolled back non-sticky writes on THIS thread only
/// ticks the counter instead of panicking. For tests that provoke a write-then-fail on purpose.
#[cfg(test)]
pub(crate) fn allow_backstop() -> backstop::Allowed {
    backstop::allow()
}

#[cfg(test)]
pub(crate) mod backstop {
    use core::cell::Cell;

    std::thread_local! {
        /// Live [`Allowed`] guards on this thread (nesting allowed).
        static ALLOWED: Cell<u32> = const { Cell::new(0) };
    }

    /// RAII guard of [`super::allow_backstop`]; dropping it (unwinding included) re-arms the check.
    #[must_use = "the opt-out lasts only while the guard lives"]
    pub(crate) struct Allowed(());

    impl Drop for Allowed {
        fn drop(&mut self) {
            ALLOWED.with(|a| a.set(a.get() - 1));
        }
    }

    pub(super) fn allow() -> Allowed {
        ALLOWED.with(|a| a.set(a.get() + 1));
        Allowed(())
    }

    pub(super) fn allowed() -> bool {
        ALLOWED.with(|a| a.get() > 0)
    }
}
