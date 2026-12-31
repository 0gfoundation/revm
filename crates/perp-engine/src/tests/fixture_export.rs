//! **Real-engine event fixtures for the perpdex-perf correctness harness** (test-only exporter).
//!
//! There is no chain to validate the harness against, so this module produces what a chain would
//! have handed it. Every scenario runs ONLY through the call entry point ([`run_perp_dex_call`]) on
//! an [`InMemoryHost`] whose blocks are ended explicitly, and every call is recorded the way its
//! receipt reports it: block number and timestamp, transaction index, sender, the precompile
//! address, selector and calldata, success, gas, the revert string, the return data, and the logs
//! exactly as emitted (a reverted call keeps none, as the EVM frame of a reverted call does not).
//! At chosen block ends the fixture also carries the raw return data of every getter the harness
//! reads (`eth_call` at that block), for every actor and market, plus the ERC-20 `balanceOf`s.
//!
//! # Scenarios
//!
//! * `isolated_golden` — the actions of `trading::tests::golden` (`commitment_golden_scenario`).
//!   That scenario moves its clock (60, then 3_600) inside ONE block; here the move starts a new
//!   block. The same actions run in one block first and must reproduce the pinned
//!   `GOLDEN_COMMITMENT`, which proves the replay is that scenario write for write; the split run
//!   must then end with every getter returning the same bytes.
//! * `cross_golden` — the actions of `tests::cross_golden`. That scenario moves the block clock
//!   inside ONE block; here every clock move starts a new block (the chain's shape). The same
//!   actions run in one block first and must reproduce `CROSS_GOLDEN_COMMITMENT`; the split run
//!   must then end with every getter returning the same bytes (block boundaries are
//!   business-neutral).
//! * `mixed_random` — a seeded random trace: three markets shaped like the devnet's BTC / ETH / SOL
//!   (ids 2 / 4 / 6, all on the harness's 3 / 2 decimals), CROSSED and ISOLATED traders, liquidity
//!   providers, sub-accounts, and every route the harness replays, plus scenes that guarantee the
//!   cross episode, an isolated liquidation, ADL, funding epochs and the negative-wallet clearance;
//!   coverage is asserted.
//! * `isolated_random` — the same generator with every trading actor `setMarginType(ISOLATED)` on
//!   every market before it trades: the margin shape the harness's existing scenarios have.
//! * `isolated_random_m2` — `isolated_random` on market 2 alone, the shape the harness's
//!   single-market runs (`MARKET_ID` = 2) model end to end.
//! * `cross_scenes` — deterministic scenes a random trace reaches rarely or never: a cancelled
//!   order's id gone from its level under a checkpoint; a CROSSED loser ADL-ed against an under-water
//!   CROSSED winner (the fund covering it), with the loser's capped fee and the winner's
//!   negative-wallet clearance in one call — in both address orders; a CROSSED maker refused on a
//!   cleared wallet; a maker refused at its leverage tier.
//! * `cross_episodes` — the episode's own decisions: a stale leg left open (Q10) and the flag that
//!   stays, -2023, a flagged maker's reduce-only fill (R1) ending the flag, an isolated liquidation
//!   next to a cross wallet, and three legs closed in one call in the documented order.
//! * `cross_adl_window` — the window between an `updateMarket` that lowers `maxPrice` under the
//!   stored mark and the next oracle update, where every CROSSED ADL fill is held at `maxPrice`
//!   (2026-11-19): long and short losers, the fund clearing (Q8) and running out, a capped long's
//!   gap priced into its next leg, CROSSED winners (a long held to `min(E, 0)`, a short served
//!   last), a stale leg, a clearance fee. (A drain continuation needs 128 makers, too many actors
//!   for one file; `risk::tests::cross_liquidation::adl_max_price` covers it.)
//! * `engine_faults` — T4's engine-fault receipts: a batch whose item fails after writing (the
//!   whole transaction reverts) and an oracle tick that skips one item of each system-loop kind
//!   (`SweepItemSkipped`: an expiry, a trigger fire with `AlgoOrderCancelled(12)`, a liquidation
//!   candidate before its checkpoint, and one after it, quarantined). No call can produce an
//!   engine fault, so its VEHICLES are committed records corrupted between blocks — the one
//!   scenario here that touches the host outside a call (see `engine_faults`).
//! * `same_second` — several blocks per `block.timestamp` second, as 0G seals them: the one
//!   scenario that opts into same-second blocks (`Recorder::allow_same_second`; the others keep
//!   strictly increasing timestamps). The signed-call replay guard across them — duplicates, the
//!   recv window, every signed selector, a signature spent on a halted market (TS-3b), a burst over
//!   several seen-log pages, the GC in every later bucket and the burst's collection — the mid
//!   sampler's first change of a second, a funding boundary and an early rollover inside one
//!   second, trigger fires and a trailing peak across same-second windows, two liquidations in
//!   two blocks of one second, and an interval change between two pushes of one raw stamp.
//! * `cancel_all` — v44 V5a (`fixture_export/v44_scenes.rs`): `cancelAllOrders` of an account's
//!   book orders and every kind of conditional (reason 0), an empty and an unknown-market call,
//!   the signed twin relayed by another EOA (its duplicate, a refusal after the burn, a signed
//!   no-op), `asSubAccount(cancelAllOrders)`, and a cancel-all on a halted market.
//! * `market_cancel` — v44 V5b: `cancelMarketOrders` refused (not halted, reduce-only, a stranger,
//!   an unknown market), then 311 book orders and 4 conditionals of a HALTED market drained by the
//!   admin (256, `done = false`) and the guardian (the rest, `done = true`), a third call a silent
//!   no-op, every order reason 13; price2 at index + 3% before the halt and = index on the first
//!   push after the resume; a market drained under the global halt.
//! * `trigger_budget` — v44 V3: a crash tick with 35 placing stops and 22 underwater longs (30
//!   fires, 20 liquidations, the rest to the drain), and one with 65 no-op stops ahead of 5 real
//!   ones (64 no-ops on their own cap, the liquidation on the full 50, the rest to the drain).
//! * `flip_fee` — v45 (`fixture_export/v45_scenes.rs`), the devnet's market-8 flip on markets of
//!   its shape (0 / 4 decimals, $0.0803, 500 ppm, 2x). v45, as narrowed after its fourth review,
//!   splits only an ISOLATED-only TAKER's flip fee pro rata — the new leg's margin pays its share
//!   (160 of 149_598), the wallet the rest out of its headroom beyond the new silo and the reserve
//!   of its resting orders — and leaves every MAKER on v44's split. The scenes: the m8 flip as a
//!   taker (fills) and as a maker (cancelled `MakerInsolvent`, as in v44) in one call; the same
//!   flip CROSSED for contrast (no silo, the whole fee from the wallet); ISOLATED maker flips at
//!   v44's split (an empty wallet, a small one, next to an order on another market — whose later
//!   fill is funded — next to a cross position, next to a second order, and the m8 flip by a
//!   market maker with a far bid, cancelled); taker flips with zero and partial headroom, one
//!   bounded by the reserve of its bid on another market (whose later fill is funded), one with
//!   cross exposure (v44's split), one with a stop armed on another market (v44's split), and a
//!   crossing GTC flip whose remainder rests (v44's split).
//! * `v46_round` — v46 (`fixture_export/v46_scenes.rs`) on two markets (ids 90 / 91):
//!   `modifyOrders` in both modes (STOP_ON_FAILURE over a filled target refused whole,
//!   ALLOW_FAILURE recording it gone, a STOP_ON_FAILURE replace); a legacy key's
//!   `modifyOrdersSigned`, `addPositionMarginSigned` and `revokeApiKeySigned` (a signature it made
//!   before then refused at the key check), all relayed; a SCOPED key
//!   (`registerApiKeyWithPermissions`) refused outside its market after the burn and without
//!   TRANSFER, accepted inside; the stale-price guard (38 on the stale market, its closes passing;
//!   40 and the money-out refusal for a CROSSED holder of it); and a crash push whose cross
//!   episode skips the stale leg — a `SweepBacklog` row with bit 5.
//! * `rearm` — v46: a liquidation quarantined by `engine_faults`' vehicle, listed by
//!   `getLiquidationQuarantine`, re-armed by the admin (`rearmLiquidation`, after its refusals),
//!   and liquidated by the next tick.
//! * `modify_order` — v47 (`fixture_export/v47_scenes/modify_order.rs`): `modifyOrder(+Signed)`,
//!   moving an order, changing its total and its TP/SL, ending it, refused with the order in its
//!   place, for a sub-account, and on the child of a fired limit stop.
//! * `position_end` — v47 (`fixture_export/v47_scenes/position_end.rs`): the `closePosition` orders
//!   and trailing stops that end with their position (reason 11) when its owner closes or flips it,
//!   when a stranger's call fills its owner's resting order and when another conditional closes it;
//!   what a liquidation does instead; and what stays.
//! * `position_end_budget` — v47 (`fixture_export/v47_scenes/position_end_budget.rs`): one match
//!   that ends six positions with 130 conditionals and may look at 128 of them, and one that ends
//!   four with 128.
//! * `attached_tpsl` — v47 (`fixture_export/v47_scenes/attached_tpsl.rs`):
//!   `placeOrderWithTpsl(+Signed)`, its refusals, and every outcome of `OrderTpslResolved`: legs
//!   for what the entry opened, or none.
//! * `attached_quantity` — v47 (`fixture_export/v47_scenes/attached_quantity.rs`): how much those
//!   legs are for, where the entry's fills, what it opened and what is open are not the same.
//! * `attached_legs` — v47 (`fixture_export/v47_scenes/attached_legs.rs`): what one leg's fire does
//!   to the other: cancelled (14, or 11 with the position), cut (`AlgoOrderReduced`) or left alone.
//! * `batch_push` — v47 (`fixture_export/v47_scenes/batch_push.rs`): `updateIndexPrices` over six
//!   markets, all prices before any stop and all stops before any liquidation; a hedged account, a
//!   market left out, rounds with bad items, resends, refusals.
//! * `batch_faults` — v47 (`fixture_export/v47_scenes/batch_faults.rs`): the same call with an
//!   engine fault in each of its stages, from `engine_faults`' vehicles, and an account it
//!   quarantines.
//!
//! Every checkpoint also reads `getAccountMargin` over no market (the STORED wallet, which
//! `AccountBalanceChanged` carries) and over each market an actor holds a position in (that leg's
//! unsettled cross funding on top) — what a harness seeding mid-trace starts from. Per market it
//! also reads v44's `getPriceBand` (the stored and effective band, which `getMarket` does not
//! carry) and `getMarketMinNotional`.
//!
//! New with the v47 scenes, in their files only (the schema string and every older file stay as
//! they were): their checkpoints end with further reads (`Recorder::record_v47_reads`),
//! `getOrderTpsl` of every order placed on the book so far, live or ended, and of every live
//! conditional, and `getBookLevel` at the old and the new price of each `modifyOrder` since the
//! checkpoint before, empty levels included. `summary.eventDetail` splits `OrderTpslResolved` by
//! `outcome` and `IndexPriceStepSkipped` by `stage`. (Some of them send a getter as a call of its
//! own, as `v46_round` and `rearm` do: its return data stands in the stream between two calls.)
//!
//! # Regenerate
//!
//! ```text
//! cd /home/harry/umi && PERP_FIXTURE_OUT=/home/harry/perpdex-perf/test/fixtures/engine \
//!   PERP_FIXTURE_UMI_COMMIT=$(git rev-parse HEAD) \
//!   cargo test -p perp-engine --lib fixture_export -- --ignored --test-threads=1
//! ```
//!
//! The tests are `#[ignore]`d — they are a tool, not a gate on the engine. Without
//! `PERP_FIXTURE_OUT` they still build every fixture and run its checks, and write nothing.
//!
//! A re-cut is checked by: a second export into another directory, byte-identical to the first;
//! a masked diff of every old file against its new one, each changed JSON path explained (the
//! generator's `umiCommit` aside); and the fault sweeps over the exporters — `cargo test -p
//! perp-engine --lib --features fault-inject fault_sweep` (strided, plus each scenario's key
//! calls), then every call under both failpoints, as release CI runs it:
//!
//! ```text
//! PERP_FAULT_SWEEP_FULL=1 cargo test --release -p perp-engine --lib --features fault-inject \
//!   -- --ignored fault_sweep::full fault_sweep::reads::full
//! ```
//!
//! (libtest filters are substrings: `fault_sweep::full` alone never selects the read sweeps,
//! `fault_sweep::reads::full::*`.)
//!
//! # What stands in for the chain
//!
//! * The custody vault is a fixed test address, `chain.vault` (spec Q21): the scenarios set it with
//!   the admin's `initVault` and every deposit / withdrawal is a call FROM it — `vaultDeposit` /
//!   `vaultWithdraw`, as the PerpDexVault contract makes them after moving the tokens. The engine
//!   holds no token, so the fixture carries no ERC-20 state: `genesis` is empty and no `balanceOf`
//!   is read. The external USDC (the vault's token transfers, the users' wallets) is the harness's
//!   to model; the scenarios keep a private per-actor wallet (`Recorder::mint`) only to size their
//!   deposits, and it is not exported.
//! * `gas` is the precompile's charge (`PerpOutput.gas_used`). A receipt's `gasUsed` adds the
//!   intrinsic 21_000 and the calldata cost on top. Every call runs with a 30M gas limit.
//! * There are no transaction hashes, nonces or native balances. `perpCommitment` per block is the
//!   chained block commitment (`compute_block_commitment`, genesis 0), as the block executor folds
//!   it onto 0x1003.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use alloy_sol_types::{SolCall, SolError, SolEvent};
use ed25519_dalek::{Signer, SigningKey};
use primitives::{address, Address, Bytes, FixedBytes, Log, B256, U256};

use crate::host::{InMemoryHost, PerpHost};
use crate::interface::IPerpDex as I;
use crate::interface::IPerpDex::{
    addMarketCall, addPositionMarginCall, asSubAccountCall, batchCancelOrdersCall,
    batchPlaceOrdersCall, cancelOrderCall, cancelOrderSignedCall, createSubAccountCall,
    depositInsuranceFundCall, drainDeferredWorkCall, getAccountCall,
    getAccountMarginCall, getAdminCall, getAlgoOrderCall, getApiKeysCall, getBookLevelCall,
    getBookPricesCall, getFundingStateCall, getIndexPriceCall, getInsuranceFundCall,
    getMarginTiersCall, getMarkPriceCall, getMarketCall, getMarketFeeTotalCall, getMasterCall,
    getMaxMakerRebateCall, getOpenAlgoOrdersCall, getOpenOrdersCall, getOrderCall,
    getPositionCall, getPositionRiskCall, getSubAccountsCall, getSymbolConfigCall,
    getUserFeeRatesCall, initAdminCall, internalTransferCall, liquidateCall, placeAlgoOrderCall,
    placeOrderCall, placeOrderSignedCall, registerApiKeyCall, removePositionMarginCall,
    revokeApiKeyCall, setLeverageCall, setLeverageSignedCall, setMarginTiersCall,
    setMarginTypeCall, setMarketManagerAddressCall, setMaxMakerRebateCall, setOracleAddressCall,
    setUserFeeRatesCall, transferAdminCall, transferFromPerpCall, transferToPerpCall,
    updateIndexPriceCall, updateMarketCall, PlaceItem, getVaultAddressCall, initVaultCall,
    acceptAdminCall, cancelInsuranceFundWithdrawalCall, executeInsuranceFundWithdrawalCall,
    getPendingInsuranceFundWithdrawalCall, proposeInsuranceFundWithdrawalCall,
    getFeeRecipientCall, getMarketFeeRatesCall, getOpenInterestCall, getWithdrawalLimitCall,
    setFeeRecipientCall, setMarketFeeRatesCall, setMarketMinNotionalCall, setWithdrawalLimitCall,
};
use crate::tests::test_vault::{
    set_test_vault_code, vault_deposit_input, vault_withdraw_input, TEST_VAULT,
};
use crate::{run_perp_dex_call, PERP_DEX_ADDRESS};

/// Gas limit of every recorded call and read.
const GAS: u64 = 30_000_000;
/// Hard ceiling on one fixture file (the harness keeps them in git).
const MAX_FIXTURE_BYTES: usize = 5_000_000;
const SCHEMA: &str = "perpdex-engine-fixture/1";

type Id = [u8; 32];

// ── Name tables (selector → function, topic0 → event) ──────────────────────────────────────────

/// `"name(types…)"` → `"name"`.
fn sig_name(sig: &'static str) -> &'static str {
    &sig[..sig.find('(').unwrap_or(sig.len())]
}

macro_rules! call_table {
    ($($c:ident),* $(,)?) => {
        /// Every function of `IPerpDex`, by selector.
        fn call_table() -> Vec<([u8; 4], &'static str)> {
            vec![$((I::$c::SELECTOR, sig_name(<I::$c as SolCall>::SIGNATURE))),*]
        }
    };
}

call_table!(
    initAdminCall, transferAdminCall, acceptAdminCall, getPendingAdminCall,
    getPendingAdminTransferCall, getAdminCall,
    vaultDepositCall, vaultWithdrawCall, initVaultCall, getVaultAddressCall,
    proposeVaultChangeCall, cancelVaultChangeCall, executeVaultChangeCall,
    getPendingVaultChangeCall, transferToPerpCall,
    transferFromPerpCall, transferToPerpSignedCall, transferFromPerpSignedCall, getAccountCall,
    setUserFeeRatesCall, getUserFeeRatesCall, getMarketFeeTotalCall, setMaxMakerRebateCall,
    getMaxMakerRebateCall, setMarketFeeRatesCall, getMarketFeeRatesCall,
    setMarketMinNotionalCall, getMarketMinNotionalCall,
    getEffectiveFeeRatesCall, setFeeRecipientCall, getFeeRecipientCall, setWithdrawalLimitCall,
    getWithdrawalLimitCall, getOpenInterestCall, createSubAccountCall,
    asSubAccountCall, internalTransferCall, getSubAccountsCall, getMasterCall, addMarketCall,
    updateMarketCall, getMarkPriceCall,
    getMarketCall, getPriceBandCall, drainDeferredWorkCall, placeAlgoOrderCall, cancelAlgoOrderCall,
    getAlgoOrderCall, getOpenAlgoOrdersCall, placeAlgoOrderSignedCall, cancelAlgoOrderSignedCall,
    getAveragePremiumIndexCall, setMarginTiersCall, setBasisModeCall, getMarginTiersCall,
    setLeverageCall, setLeverageSignedCall, getSymbolConfigCall, setMarginTypeCall,
    setMarginTypeSignedCall, placeOrderCall, cancelOrderCall, batchCancelOrdersCall,
    batchPlaceOrdersCall, getOrderCall, getOpenOrdersCall, getBookPricesCall, getBookLevelCall,
    getPositionCall, getPositionRiskCall, getAccountMarginCall, addPositionMarginCall,
    removePositionMarginCall, liquidateCall, depositInsuranceFundCall,
    proposeInsuranceFundWithdrawalCall, cancelInsuranceFundWithdrawalCall,
    executeInsuranceFundWithdrawalCall, getPendingInsuranceFundWithdrawalCall,
    getInsuranceFundCall, setMarketManagerAddressCall, getMarketManagerAddressCall,
    setOracleAddressCall, getOracleAddressCall, setGuardianAddressCall, getGuardianAddressCall,
    setMarketStatusCall, setGlobalStatusCall, setWithdrawalsPausedCall, getTradingStatusCall,
    updateIndexPriceCall,
    updateIndexPriceFromBookCall, getIndexPriceCall, getIndexModeCall, getFundingStateCall,
    registerApiKeyCall, revokeApiKeyCall, getApiKeyCall, getApiKeysCall, placeOrderSignedCall,
    cancelOrderSignedCall, batchCancelOrdersSignedCall, batchPlaceOrdersSignedCall,
    cancelAllOrdersCall, cancelAllOrdersSignedCall, cancelMarketOrdersCall,
    addPositionMarginSignedCall, removePositionMarginSignedCall, revokeApiKeySignedCall,
    modifyOrdersCall, modifyOrdersSignedCall, registerApiKeyWithPermissionsCall,
    getApiKeyPermissionsCall, rearmLiquidationCall, getLiquidationQuarantineCall,
    getPriceStalenessCall, placeOrderWithTpslCall, placeOrderWithTpslSignedCall, getOrderTpslCall,
    updateIndexPricesCall, modifyOrderCall, modifyOrderSignedCall,
);

macro_rules! event_table {
    ($($e:ident),* $(,)?) => {
        /// Every event of `IPerpDex`, by topic0.
        fn event_table() -> Vec<(B256, &'static str)> {
            vec![$((I::$e::SIGNATURE_HASH, sig_name(<I::$e as SolEvent>::SIGNATURE))),*]
        }
    };
}

event_table!(
    AdminInitialized, AdminTransferStarted, AdminTransferred, ApiKeyRegistered, ApiKeyRevoked,
    ApiKeyPermissionsSet,
    Deposit, Withdraw, VaultChanged, VaultChangeProposed, VaultChangeCancelled,
    TransferToPerp, TransferFromPerp, SubAccountCreated, InternalTransfer, AccountBalanceChanged,
    UserFeeRatesUpdated, MaxMakerRebateUpdated, MarketFeeRatesUpdated, MarketMinNotionalUpdated,
    FeeRecipientUpdated,
    WithdrawalLimitUpdated, OrderPlaced, AlgoOrderPlaced, AlgoOrderTriggered,
    AlgoOrderActivated, AlgoOrderCancelled, OrderRested, OrderCancelled, OrderExpired, Trade,
    PositionChanged, PositionMarginAdjusted, LeverageChanged, MarginTypeChanged, Liquidation,
    CrossLiquidationStarted, CrossLiquidationEnded, SweepItemSkipped, LiquidationRearmed, Adl,
    MarketAdded,
    MarginTiersUpdated, MarketUpdated, MarkPriceUpdated, FundingSettled, InsuranceFundChanged,
    InsuranceFundDepleted, InsuranceFundWithdrawalProposed, InsuranceFundWithdrawalCancelled,
    InsuranceFundWithdrawalExecuted, MarketManagerUpdated, OracleAddressUpdated, GuardianUpdated,
    MarketStatusChanged, GlobalStatusChanged, WithdrawalsPausedChanged, FundingRateComputed,
    MarketOrdersCancelled, SweepBacklog, OrderTpslAttached, OrderTpslResolved, AlgoOrderReduced,
    IndexPriceStepSkipped, OrderModified,
);

fn call_name(sel: [u8; 4]) -> &'static str {
    call_table()
        .into_iter()
        .find(|(s, _)| *s == sel)
        .map(|(_, n)| n)
        .unwrap_or_else(|| panic!("selector 0x{} is not in IPerpDex", primitives::hex::encode(sel)))
}

fn event_name(topic0: &B256) -> &'static str {
    event_table()
        .into_iter()
        .find(|(t, _)| t == topic0)
        .map(|(_, n)| n)
        .unwrap_or_else(|| panic!("log topic0 {topic0} is not an IPerpDex event"))
}

/// The tables must list the whole interface — a new function or event fails here, not silently.
#[test]
fn fixture_export_name_tables_cover_the_interface() {
    let calls = call_table();
    assert_eq!(calls.len(), I::IPerpDexCalls::SELECTORS.len(), "call_table! is incomplete");
    for sel in I::IPerpDexCalls::SELECTORS {
        assert!(calls.iter().any(|(s, _)| s == sel), "call_table! misses a selector");
    }
    let events = event_table();
    assert_eq!(events.len(), I::IPerpDexEvents::SELECTORS.len(), "event_table! is incomplete");
    for t in I::IPerpDexEvents::SELECTORS {
        assert!(events.iter().any(|(e, _)| e.0 == *t), "event_table! misses an event");
    }
}

/// `call::SIGNED_SELECTORS` is exactly the functions whose name ends in `Signed`: a signed one that
/// is left out would be admitted from a contract, where anybody can burn a signature for nothing.
#[test]
fn the_signed_selectors_are_the_functions_named_signed() {
    for (sel, name) in call_table() {
        assert_eq!(crate::call::is_signed_selector(sel), name.ends_with("Signed"), "{name}");
    }
}

// ── JSON (hand-rolled: the engine has no serde_json) ───────────────────────────────────────────

fn hex(b: &[u8]) -> String {
    format!("0x{}", primitives::hex::encode(b))
}

fn haddr(a: Address) -> String {
    hex(a.as_slice())
}

/// A JSON string literal.
fn js(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            c if (c as u32) < 0x20 => {
                let _ = write!(o, "\\u{:04x}", c as u32);
            }
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

/// A JSON array of string literals.
fn jarr(items: &[String]) -> String {
    format!("[{}]", items.iter().map(|s| js(s)).collect::<Vec<_>>().join(","))
}

fn revert_reason(bytes: &[u8]) -> String {
    alloy_sol_types::Revert::abi_decode(bytes)
        .map(|r| r.reason)
        .unwrap_or_else(|_| format!("<undecodable revert {}>", hex(bytes)))
}

// ── The recorder ───────────────────────────────────────────────────────────────────────────────

struct CallRec {
    block: u64,
    timestamp: u64,
    tx_index: u32,
    from: Address,
    input: Vec<u8>,
    success: bool,
    gas: u64,
    ret: Vec<u8>,
    revert: Option<String>,
    /// `(block-scoped logIndex, log)`.
    logs: Vec<(u32, Log)>,
}

struct BlockRec {
    number: u64,
    timestamp: u64,
    first_call: usize,
    calls: usize,
    logs: u32,
    commitment: U256,
}

struct ReadRec {
    to: Address,
    name: &'static str,
    /// A JSON array literal.
    args: String,
    input: Vec<u8>,
    ret: Vec<u8>,
    reverted: bool,
}

struct Checkpoint {
    label: String,
    after_block: u64,
    after_call: usize,
    reads: Vec<ReadRec>,
}

/// One chain, recorded: the host plus every call, block and checkpoint read so far.
struct Recorder {
    h: InMemoryHost,
    /// The number of the OPEN block (the one the next call lands in).
    block: u64,
    open_calls: usize,
    log_index: u32,
    commitment: U256,
    calls: Vec<CallRec>,
    blocks: Vec<BlockRec>,
    checkpoints: Vec<Checkpoint>,
    actors: Vec<(Address, String)>,
    markets: Vec<u64>,
    /// Each actor's EXTERNAL USDC wallet, off-engine and not exported (the harness models the
    /// token): only what sizes the scenarios' deposits. See [`Recorder::mint`].
    wallets: BTreeMap<Address, u64>,
    /// Return data of the last recorded call.
    last_ret: Vec<u8>,
    /// While set, a call may skip a system-loop item or need the shell's rollback (an engine fault
    /// a scenario provokes on purpose, `engine_faults`): the strict checks are opted out of and the
    /// process-wide counters put back after the call, instead of pinned.
    faults: bool,
    /// The scenario opted into SAME-SECOND blocks ([`Recorder::allow_same_second`]): consecutive
    /// blocks may share a timestamp, as 0G seals several a second. Every other scenario keeps the
    /// strict guard, so a clock that stalls by accident in one of them still fails loudly.
    same_second: bool,
    /// What a v47 scene's checkpoints read on top ([`Recorder::record_v47_reads`]). `None` for
    /// every scenario before v47: their files keep their bytes.
    v47: Option<V47Reads>,
}

/// The book orders of a scenario and the levels `modifyOrder` changed, followed from the logs of
/// its calls: what the checkpoints of the v47 scenes read besides [`snapshot_reads`]'s common
/// list.
#[derive(Default)]
struct V47Reads {
    /// Every order placed on the book so far, live or ended, in the order of its first
    /// `OrderPlaced` (a fired conditional's child included: one that is re-armed places another
    /// under the same id), with the `(market, side, price)` it was last placed or moved at.
    orders: Vec<(Id, (u64, u8, u64))>,
    /// The levels an `OrderModified` took an order from or put it at since the last checkpoint: old
    /// price, then new price.
    moved: Vec<(u64, u8, u64)>,
}

impl V47Reads {
    fn follow(&mut self, log: &Log) {
        let (topics, data) = (log.data.topics(), &log.data.data);
        if topics[0] == I::OrderPlaced::SIGNATURE_HASH {
            let e = I::OrderPlaced::decode_raw_log(topics, data).unwrap();
            let level = (e.marketId, e.side, e.price);
            match self.orders.iter_mut().find(|(id, _)| *id == e.orderId.0) {
                Some((_, known)) => *known = level,
                None => self.orders.push((e.orderId.0, level)),
            }
        } else if topics[0] == I::OrderModified::SIGNATURE_HASH {
            let e = I::OrderModified::decode_raw_log(topics, data).unwrap();
            let known = self.orders.iter_mut().find(|(id, _)| *id == e.orderId.0);
            let (_, level) = known.expect("a modified order was placed before");
            let old = std::mem::replace(level, (e.marketId, level.1, e.price));
            self.moved.extend([old, (e.marketId, old.1, e.price)]);
        }
    }
}

impl Recorder {
    fn new(now: u64, chain_id: u64) -> Recorder {
        let mut h = InMemoryHost::new(now).with_chain_id(chain_id);
        // The vault is a contract on chain: `initVault` checks its code.
        set_test_vault_code(&mut h);
        Recorder {
            h,
            block: 1,
            open_calls: 0,
            log_index: 0,
            commitment: U256::ZERO,
            calls: Vec::new(),
            blocks: Vec::new(),
            checkpoints: Vec::new(),
            actors: Vec::new(),
            markets: Vec::new(),
            wallets: BTreeMap::new(),
            last_ret: Vec::new(),
            faults: false,
            same_second: false,
            v47: None,
        }
    }

    /// Adds the v47 reads to this scenario's checkpoints: `getOrderTpsl` of every order it has
    /// placed on the book and of every live conditional, and `getBookLevel` at both prices of each
    /// `modifyOrder` since the checkpoint before (an emptied level too, which the common reads
    /// leave out). Before the first call.
    fn record_v47_reads(&mut self) {
        assert!(self.calls.is_empty(), "the orders are followed from block 1 on");
        self.v47 = Some(V47Reads::default());
    }

    /// Opts this scenario into same-second blocks: [`Recorder::next_block`] and [`check_shape`]
    /// then accept a block at its predecessor's timestamp (time still never goes back).
    fn allow_same_second(&mut self) {
        self.same_second = true;
    }

    fn actor(&mut self, a: Address, label: &str) {
        if !self.actors.iter().any(|(x, _)| *x == a) {
            self.actors.push((a, label.to_string()));
        }
    }

    /// Funds `a`'s EXTERNAL USDC wallet before block 1 — off-engine and not exported: the engine
    /// holds no token any more (the custody vault does), so this only sizes the scenario's
    /// deposits, which draw on it ([`Self::deposit`]) as the vault's `transferFrom` would.
    fn mint(&mut self, a: Address, amount: u64) {
        assert!(self.calls.is_empty(), "wallets are funded before block 1 only");
        *self.wallets.entry(a).or_insert(0) += amount;
    }

    /// `a`'s external USDC wallet ([`Self::mint`]).
    fn wallet(&self, a: Address) -> u64 {
        self.wallets.get(&a).copied().unwrap_or(0)
    }

    /// The vault takes `amount` from `a`'s wallet and credits `a` (`vaultDeposit` from the test
    /// vault), recorded whichever way the engine call goes; the wallet moves only on success.
    fn try_deposit(&mut self, a: Address, amount: u64) -> Result<Vec<Log>, String> {
        let held = self.wallet(a);
        assert!(held >= amount, "{a}: the vault's transferFrom would fail ({held} < {amount})");
        let logs = self.send(TEST_VAULT, &vault_deposit_input(a, amount))?;
        self.wallets.insert(a, held - amount);
        Ok(logs)
    }

    /// [`Self::try_deposit`] that must succeed.
    #[track_caller]
    fn deposit(&mut self, a: Address, amount: u64) -> Vec<Log> {
        self.try_deposit(a, amount).unwrap_or_else(|e| panic!("unexpected revert: {e}"))
    }

    /// The vault debits `a` and pays `amount` to `a`'s wallet (`vaultWithdraw` from the test vault).
    fn try_withdraw(&mut self, a: Address, amount: u64) -> Result<Vec<Log>, String> {
        let logs = self.send(TEST_VAULT, &vault_withdraw_input(a, amount))?;
        *self.wallets.entry(a).or_insert(0) += amount;
        Ok(logs)
    }

    /// [`Self::try_withdraw`] that must succeed.
    #[track_caller]
    fn withdraw(&mut self, a: Address, amount: u64) -> Vec<Log> {
        self.try_withdraw(a, amount).unwrap_or_else(|e| panic!("unexpected revert: {e}"))
    }

    /// The admin sets the test custody vault (`initVault`), right after `initAdmin`.
    fn init_vault(&mut self, admin: Address) {
        self.ok(admin, &initVaultCall { vault: TEST_VAULT }.abi_encode());
    }

    /// One transaction to 0x…1003, recorded whichever way it goes.
    fn send(&mut self, from: Address, input: &[u8]) -> Result<Vec<Log>, String> {
        let _ = call_name(input[..4].try_into().unwrap());
        let n = self.h.logs.len();
        let out = {
            // validate-then-apply, pinned per call: a reverted call must not have needed the undo
            // backstop (the strict check in the shell panics on it too; the counter is what a
            // sweep holding `call::allow_backstop()` still sees).
            let _tripwire = crate::trading::tests::lock_tripwire_counter();
            #[cfg(feature = "fault-inject")]
            crate::tests::fault_sweep::maybe_sweep(&self.h, from, input, GAS);
            let (trips_before, _) = crate::call::last_perp_write_then_revert();
            let (skips_before, _, _) = crate::sweep_skip::last_perp_sweep_skip();
            if self.faults {
                // A provoked engine fault (`engine_faults`): no strict check, no pin.
                let backstop = crate::call::last_perp_write_then_revert();
                let skips = crate::sweep_skip::snapshot();
                let out = {
                    let _allow = crate::call::allow_backstop();
                    let _allow_skip = crate::sweep_skip::allow_sweep_skip();
                    run_perp_dex_call(input, GAS, from, U256::ZERO, false, &mut self.h)
                        .unwrap_or_else(|e| panic!("hard failure (not a revert) from {from}: {e:?}"))
                };
                use core::sync::atomic::Ordering::Relaxed;
                crate::call::PERP_WRITE_THEN_REVERT_COUNT.store(backstop.0, Relaxed);
                crate::call::LAST_WRITE_THEN_REVERT_SELECTOR.store(backstop.1, Relaxed);
                crate::sweep_skip::restore(&skips);
                return self.record(from, input, n, out);
            }
            let out = run_perp_dex_call(input, GAS, from, U256::ZERO, false, &mut self.h)
                .unwrap_or_else(|e| panic!("hard failure (not a revert) from {from}: {e:?}"));
            let (trips_after, sel) = crate::call::last_perp_write_then_revert();
            assert_eq!(
                trips_after, trips_before,
                "a reverted call from {from} wrote perp state before deciding (selector {sel:#010x})"
            );
            // Nor may a system call have skipped one of its items (T4; the strict check in
            // `sweep_skip::record_sweep_skip` panics on it too).
            let (skips_after, kind, market) = crate::sweep_skip::last_perp_sweep_skip();
            assert_eq!(
                skips_after, skips_before,
                "a call from {from} skipped a system-loop item (last kind {kind}, market {market})"
            );
            out
        };
        self.record(from, input, n, out)
    }

    /// Records the call that just ran (its logs start at `n`) as a receipt, and closes its
    /// transaction.
    fn record(
        &mut self,
        from: Address,
        input: &[u8],
        n: usize,
        out: crate::PerpOutput,
    ) -> Result<Vec<Log>, String> {
        // The receipt's logs, then the transaction boundary (one call is one transaction).
        let logs = self.h.logs.split_off(n);
        self.h.commit_tx();
        let (revert, logs) = if out.reverted {
            // A reverted frame keeps no logs on chain (the shell's backstop truncated them).
            assert!(logs.is_empty(), "a reverted call emitted logs");
            (Some(revert_reason(&out.bytes)), Vec::new())
        } else {
            (None, logs)
        };
        for l in &logs {
            assert_eq!(l.address, PERP_DEX_ADDRESS, "a log from another address");
            let _ = event_name(l.data.topics().first().expect("an anonymous log"));
            if let Some(v47) = &mut self.v47 {
                v47.follow(l);
            }
        }
        let indexed: Vec<(u32, Log)> = logs
            .iter()
            .cloned()
            .map(|l| {
                let i = self.log_index;
                self.log_index += 1;
                (i, l)
            })
            .collect();
        self.calls.push(CallRec {
            block: self.block,
            timestamp: self.h.now,
            tx_index: self.open_calls as u32,
            from,
            input: input.to_vec(),
            success: !out.reverted,
            gas: out.gas_used,
            ret: out.bytes.to_vec(),
            revert: revert.clone(),
            logs: indexed,
        });
        self.open_calls += 1;
        self.last_ret = out.bytes.to_vec();
        match revert {
            Some(r) => Err(r),
            None => Ok(logs),
        }
    }

    #[track_caller]
    fn ok(&mut self, from: Address, input: &[u8]) -> Vec<Log> {
        // A `match`, not `unwrap_or_else`: a closure would hide the caller's line.
        match self.send(from, input) {
            Ok(logs) => logs,
            Err(e) => panic!("unexpected revert: {e}"),
        }
    }

    #[track_caller]
    fn refused(&mut self, from: Address, input: &[u8], expect: &str) {
        match self.send(from, input) {
            Ok(_) => panic!("expected a revert containing {expect:?}, the call succeeded"),
            Err(e) => assert!(e.contains(expect), "{e:?} does not contain {expect:?}"),
        }
    }

    /// Ends the open block (if anything landed in it) and folds its delta into the commitment.
    fn end_block(&mut self) {
        if self.open_calls == 0 {
            return;
        }
        let delta = self.h.end_block();
        if !delta.is_empty() {
            let fork = crate::PerpHost::fork(&self.h);
            self.commitment = perp_core::compute_block_commitment(self.commitment, fork, &delta);
        }
        self.blocks.push(BlockRec {
            number: self.block,
            timestamp: self.h.now,
            first_call: self.calls.len() - self.open_calls,
            calls: self.open_calls,
            logs: self.log_index,
            commitment: self.commitment,
        });
        self.block += 1;
        self.open_calls = 0;
        self.log_index = 0;
    }

    /// Ends the open block and starts the next one at `t`: strictly later — or, for a scenario
    /// that opted into same-second blocks ([`Recorder::allow_same_second`]), not earlier, so that
    /// `t == now` starts another block in the same second (0G seals several a second). A block is
    /// recorded only once a call lands in it, so with the open block empty this only sets the
    /// clock.
    fn next_block(&mut self, t: u64) {
        self.end_block();
        if self.same_second {
            assert!(t >= self.h.now || self.blocks.is_empty(), "block timestamps must not decrease");
        } else {
            assert!(t > self.h.now || self.blocks.is_empty(), "block timestamps must increase");
        }
        self.h.now = t;
    }

    /// Runs `f` on a throwaway copy of the host (live store and overlay cloned, the committed store
    /// lent), so that no read warms or touches the host the calls run on.
    fn probe<R>(&mut self, f: impl FnOnce(&mut InMemoryHost) -> R) -> R {
        let mut copy = InMemoryHost::new(self.h.now).with_chain_id(self.h.chain_id);
        copy.live = self.h.live.clone();
        copy.overlay = self.h.overlay.clone();
        copy.committed = std::mem::take(&mut self.h.committed);
        let r = f(&mut copy);
        self.h.committed = std::mem::take(&mut copy.committed);
        r
    }

    /// A view through the shell (static), decoded. For the scenarios' own decisions.
    #[track_caller]
    fn view<C: SolCall>(&mut self, c: &C) -> C::Return {
        let input = c.abi_encode();
        let (reverted, ret) = self.probe(|h| static_call(h, &input));
        assert!(!reverted, "view {} reverted: {}", sig_name(C::SIGNATURE), revert_reason(&ret));
        C::abi_decode_returns(&ret).unwrap()
    }

    /// Ends the open block and records every getter the harness reads, at that block.
    fn checkpoint(&mut self, label: &str) {
        self.end_block();
        let actors: Vec<Address> = self.actors.iter().map(|(a, _)| *a).collect();
        let markets = self.markets.clone();
        let writes = self.h.perp_write_count();
        let mut v47 = self.v47.take();
        let reads = self.probe(|h| snapshot_reads(h, &actors, &markets, v47.as_ref()));
        if let Some(v47) = &mut v47 {
            v47.moved.clear();
        }
        self.v47 = v47;
        assert_eq!(self.h.perp_write_count(), writes, "a checkpoint read wrote");
        let after_block = self.blocks.last().map(|b| b.number).unwrap_or(0);
        self.checkpoints.push(Checkpoint {
            label: label.to_string(),
            after_block,
            after_call: self.calls.len(),
            reads,
        });
    }
}

fn static_call(h: &mut InMemoryHost, input: &[u8]) -> (bool, Vec<u8>) {
    let out = run_perp_dex_call(input, GAS, Address::ZERO, U256::ZERO, true, h)
        .unwrap_or_else(|e| panic!("a view hard-failed: {e:?}"));
    (out.reverted, out.bytes.to_vec())
}

/// The reads of one checkpoint, in a fixed order: globals, per market (with the whole book and
/// every order on it), per actor, per actor and market (with every open conditional), and, for a
/// v47 scene, what [`Recorder::record_v47_reads`] adds.
fn snapshot_reads(
    h: &mut InMemoryHost,
    actors: &[Address],
    markets: &[u64],
    v47: Option<&V47Reads>,
) -> Vec<ReadRec> {
    let mut out = Vec::new();
    let mut conditionals = Vec::new();
    fn perp<C: SolCall>(
        h: &mut InMemoryHost,
        out: &mut Vec<ReadRec>,
        c: C,
        args: &[String],
    ) -> Option<C::Return> {
        let input = c.abi_encode();
        let (reverted, ret) = static_call(h, &input);
        let decoded = if reverted { None } else { Some(C::abi_decode_returns(&ret).unwrap()) };
        out.push(ReadRec {
            to: PERP_DEX_ADDRESS,
            name: sig_name(C::SIGNATURE),
            args: jarr(args),
            input,
            ret,
            reverted,
        });
        decoded
    }
    let num = |v: u64| v.to_string();

    perp(h, &mut out, getAdminCall {}, &[]);
    perp(h, &mut out, getInsuranceFundCall {}, &[]);
    perp(h, &mut out, getMaxMakerRebateCall {}, &[]);
    perp(h, &mut out, getVaultAddressCall {}, &[]);
    // The freeze round (v43): the fee recipient's `(stored, effective)` and the withdrawal limit's
    // `(limit, usedInWindow, remaining)`; per market, the default fee rates and the open interest.
    // An account's effective rates are not read: they are `getUserFeeRates` (per actor, below)
    // merged field by field with `getMarketFeeRates` (0 = the market's).
    // v44: per market, the price band `(storedBps, effectiveBps)` (V2a; `getMarket` does not carry
    // it) and the minimum order notional (V4) — what a mid-trace seed needs of either.
    perp(h, &mut out, getFeeRecipientCall {}, &[]);
    perp(h, &mut out, getWithdrawalLimitCall {}, &[]);
    for &m in markets {
        let a = [num(m)];
        perp(h, &mut out, getMarketCall { marketId: m }, &a);
        perp(h, &mut out, getMarkPriceCall { marketId: m }, &a);
        perp(h, &mut out, getIndexPriceCall { marketId: m }, &a);
        perp(h, &mut out, getFundingStateCall { marketId: m }, &a);
        perp(h, &mut out, getMarketFeeTotalCall { marketId: m }, &a);
        perp(h, &mut out, getMarketFeeRatesCall { marketId: m }, &a);
        perp(h, &mut out, getOpenInterestCall { marketId: m }, &a);
        perp(h, &mut out, I::getPriceBandCall { marketId: m }, &a);
        perp(h, &mut out, I::getMarketMinNotionalCall { marketId: m }, &a);
        perp(h, &mut out, getMarginTiersCall { marketId: m }, &a);
        for side in [0u8, 1] {
            let sa = [num(m), side.to_string()];
            let prices =
                perp(h, &mut out, getBookPricesCall { marketId: m, side }, &sa).unwrap_or_default();
            for price in prices {
                let la = [num(m), side.to_string(), num(price)];
                let level = getBookLevelCall { marketId: m, side, price };
                let ids = perp(h, &mut out, level, &la).unwrap_or_default();
                for id in ids {
                    let oa = [hex(id.as_slice()), num(m)];
                    perp(h, &mut out, getOrderCall { orderId: id, marketId: m }, &oa);
                }
            }
        }
    }
    for &u in actors {
        let a = [haddr(u)];
        perp(h, &mut out, getAccountCall { user: u }, &a);
        let ids: Vec<String> = markets.iter().map(|m| m.to_string()).collect();
        let am = [haddr(u), format!("[{}]", ids.join(","))];
        perp(h, &mut out, getAccountMarginCall { user: u, marketIds: markets.to_vec() }, &am);
        // Over NO market: `totalCrossWalletBalance` is then the STORED wallet `W`, with none of
        // the unsettled cross funding `getAccount` adds to it — what a mid-trace seed starts from.
        let none = [haddr(u), "[]".to_string()];
        perp(h, &mut out, getAccountMarginCall { user: u, marketIds: Vec::new() }, &none);
        perp(h, &mut out, getUserFeeRatesCall { user: u }, &a);
        perp(h, &mut out, getMasterCall { account: u }, &a);
        perp(h, &mut out, getSubAccountsCall { master: u }, &a);
        perp(h, &mut out, getApiKeysCall { user: u }, &a);
    }
    for &u in actors {
        for &m in markets {
            let a = [haddr(u), num(m)];
            let pos = perp(h, &mut out, getPositionCall { user: u, marketId: m }, &a);
            if pos.is_some_and(|p| p.amount != 0) {
                // `W` plus THIS market's unsettled cross funding (0 for an ISOLATED position):
                // the seed's per-leg pending funding.
                let one = [haddr(u), format!("[{m}]")];
                let c = getAccountMarginCall { user: u, marketIds: vec![m] };
                perp(h, &mut out, c, &one);
            }
            perp(h, &mut out, getPositionRiskCall { user: u, marketId: m }, &a);
            perp(h, &mut out, getSymbolConfigCall { user: u, marketId: m }, &a);
            perp(h, &mut out, getOpenOrdersCall { user: u, marketId: m }, &a);
            let algos = perp(h, &mut out, getOpenAlgoOrdersCall { user: u, marketId: m }, &a)
                .unwrap_or_default();
            for id in algos {
                perp(h, &mut out, getAlgoOrderCall { algoId: id }, &[hex(id.as_slice())]);
                conditionals.push(id.0);
            }
        }
    }
    if let Some(v47) = v47 {
        for &(m, side, price) in &v47.moved {
            let level = getBookLevelCall { marketId: m, side, price };
            let input = level.abi_encode();
            // A level that still holds an order was read with the book.
            if out.iter().all(|r| r.input != input) {
                perp(h, &mut out, level, &[num(m), side.to_string(), num(price)]);
            }
        }
        // A re-armed conditional is live and has had a child on the book: read once.
        let mut ids: Vec<Id> = v47.orders.iter().map(|(id, _)| *id).collect();
        conditionals.retain(|id| !ids.contains(id));
        ids.append(&mut conditionals);
        for id in ids {
            perp(h, &mut out, I::getOrderTpslCall { orderId: id.into() }, &[hex(&id)]);
        }
    }
    out
}

// ── Summary + JSON emission ────────────────────────────────────────────────────────────────────

/// Event counts by name, plus the reason / margin-type splits the harness cares about.
fn event_counts(calls: &[CallRec]) -> (BTreeMap<String, u64>, BTreeMap<String, u64>) {
    let mut by_name = BTreeMap::new();
    let mut detail = BTreeMap::new();
    for c in calls {
        for (_, l) in &c.logs {
            let t = l.data.topics();
            let name = event_name(&t[0]);
            *by_name.entry(name.to_string()).or_insert(0) += 1;
            let d = &l.data.data;
            let key = match name {
                "OrderCancelled" => {
                    let e = I::OrderCancelled::decode_raw_log(t, d).unwrap();
                    Some(format!("reason={}", e.reason))
                }
                "OrderExpired" => {
                    let e = I::OrderExpired::decode_raw_log(t, d).unwrap();
                    Some(format!("reason={}", e.reason))
                }
                "AlgoOrderCancelled" => {
                    let e = I::AlgoOrderCancelled::decode_raw_log(t, d).unwrap();
                    Some(format!("reason={}", e.reason))
                }
                "AccountBalanceChanged" => {
                    let e = I::AccountBalanceChanged::decode_raw_log(t, d).unwrap();
                    Some(format!("reason={}", e.reason))
                }
                "Liquidation" => {
                    let e = I::Liquidation::decode_raw_log(t, d).unwrap();
                    Some(format!("marginType={}", e.marginType))
                }
                "PositionChanged" => {
                    let e = I::PositionChanged::decode_raw_log(t, d).unwrap();
                    Some(format!("marginType={}", e.marginType))
                }
                "MarginTypeChanged" => {
                    let e = I::MarginTypeChanged::decode_raw_log(t, d).unwrap();
                    Some(format!("marginType={}", e.marginType))
                }
                "FundingSettled" => {
                    let e = I::FundingSettled::decode_raw_log(t, d).unwrap();
                    Some(if e.amount == 0 { "amount=0".into() } else { "amount!=0".into() })
                }
                "SweepItemSkipped" => {
                    let e = I::SweepItemSkipped::decode_raw_log(t, d).unwrap();
                    Some(format!("kind={}.quarantined={}", e.kind, e.quarantined))
                }
                "OrderTpslResolved" => {
                    let e = I::OrderTpslResolved::decode_raw_log(t, d).unwrap();
                    Some(format!("outcome={}", e.outcome))
                }
                "IndexPriceStepSkipped" => {
                    let e = I::IndexPriceStepSkipped::decode_raw_log(t, d).unwrap();
                    Some(format!("stage={}", e.stage))
                }
                _ => None,
            };
            if let Some(k) = key {
                *detail.entry(format!("{name}.{k}")).or_insert(0) += 1;
            }
        }
    }
    (by_name, detail)
}

fn count(r: &Recorder, key: &str) -> u64 {
    let (by_name, detail) = event_counts(&r.calls);
    by_name.get(key).or_else(|| detail.get(key)).copied().unwrap_or(0)
}

fn to_json(r: &Recorder, scenario: &str, description: &str, seed: Option<u64>) -> String {
    let mut o = String::new();
    let commit = std::env::var("PERP_FIXTURE_UMI_COMMIT").unwrap_or_else(|_| "unknown".into());
    let _ = writeln!(o, "{{\"schema\":{},", js(SCHEMA));
    let _ = writeln!(o, "\"scenario\":{},", js(scenario));
    let _ = writeln!(o, "\"description\":{},", js(description));
    let seed = seed.map(|s| js(&format!("{s:#018x}"))).unwrap_or_else(|| "null".into());
    let _ = writeln!(
        o,
        "\"generator\":{{\"umiCommit\":{},\"exporter\":{},\"test\":{},\
         \"blockCommitmentVersion\":{},\"seed\":{seed},\"callGasLimit\":{GAS}}},",
        js(&commit),
        js(file!()),
        js(&format!("fixture_export_{scenario}")),
        crate::PerpHost::fork(&r.h).commitment_version(),
    );
    let _ = writeln!(
        o,
        "\"chain\":{{\"chainId\":{},\"perpDex\":{},\"vault\":{}}},",
        r.h.chain_id,
        js(&haddr(PERP_DEX_ADDRESS)),
        js(&haddr(TEST_VAULT)),
    );
    // No engine-side genesis any more: the ERC-20 balances (`erc20Balances`) left with the token.
    let _ = writeln!(o, "\"genesis\":{{}},");
    let actors: Vec<String> = r
        .actors
        .iter()
        .map(|(a, l)| format!("{{\"address\":{},\"label\":{}}}", js(&haddr(*a)), js(l)))
        .collect();
    let _ = writeln!(o, "\"actors\":[{}],", actors.join(","));
    let markets: Vec<String> = r.markets.iter().map(|m| m.to_string()).collect();
    let _ = writeln!(o, "\"markets\":[{}],", markets.join(","));

    let _ = writeln!(o, "\"blocks\":[");
    for (i, b) in r.blocks.iter().enumerate() {
        let sep = if i + 1 < r.blocks.len() { "," } else { "" };
        let _ = writeln!(
            o,
            "{{\"number\":{},\"timestamp\":{},\"firstCall\":{},\"callCount\":{},\"logCount\":{},\
             \"perpCommitment\":{}}}{sep}",
            b.number,
            b.timestamp,
            b.first_call,
            b.calls,
            b.logs,
            js(&hex(&b.commitment.to_be_bytes::<32>())),
        );
    }
    let _ = writeln!(o, "],");

    let _ = writeln!(o, "\"calls\":[");
    for (i, c) in r.calls.iter().enumerate() {
        let sep = if i + 1 < r.calls.len() { "," } else { "" };
        let sel: [u8; 4] = c.input[..4].try_into().unwrap();
        let logs: Vec<String> = c
            .logs
            .iter()
            .map(|(li, l)| {
                let topics: Vec<String> =
                    l.data.topics().iter().map(|t| hex(t.as_slice())).collect();
                format!(
                    "{{\"logIndex\":{li},\"address\":{},\"topics\":{},\"data\":{}}}",
                    js(&haddr(l.address)),
                    jarr(&topics),
                    js(&hex(&l.data.data)),
                )
            })
            .collect();
        let revert = c.revert.as_deref().map(js).unwrap_or_else(|| "null".into());
        let _ = writeln!(
            o,
            "{{\"i\":{i},\"block\":{},\"timestamp\":{},\"txIndex\":{},\"from\":{},\"to\":{},\
             \"selector\":{},\"fn\":{},\"calldata\":{},\"success\":{},\"gas\":{},\
             \"returnData\":{},\"revert\":{revert},\"logs\":[{}]}}{sep}",
            c.block,
            c.timestamp,
            c.tx_index,
            js(&haddr(c.from)),
            js(&haddr(PERP_DEX_ADDRESS)),
            js(&hex(&sel)),
            js(call_name(sel)),
            js(&hex(&c.input)),
            c.success,
            c.gas,
            js(&hex(&c.ret)),
            logs.join(","),
        );
    }
    let _ = writeln!(o, "],");

    let _ = writeln!(o, "\"checkpoints\":[");
    for (i, cp) in r.checkpoints.iter().enumerate() {
        let _ = writeln!(
            o,
            "{{\"label\":{},\"afterBlock\":{},\"afterCall\":{},\"reads\":[",
            js(&cp.label),
            cp.after_block,
            cp.after_call,
        );
        for (j, rd) in cp.reads.iter().enumerate() {
            let sep = if j + 1 < cp.reads.len() { "," } else { "" };
            let _ = writeln!(
                o,
                "{{\"to\":{},\"fn\":{},\"args\":{},\"calldata\":{},\"reverted\":{},\
                 \"returnData\":{}}}{sep}",
                js(&haddr(rd.to)),
                js(rd.name),
                rd.args,
                js(&hex(&rd.input)),
                rd.reverted,
                js(&hex(&rd.ret)),
            );
        }
        let sep = if i + 1 < r.checkpoints.len() { "," } else { "" };
        let _ = writeln!(o, "]}}{sep}");
    }
    let _ = writeln!(o, "],");

    // Summary.
    let (by_name, detail) = event_counts(&r.calls);
    let mut by_fn: BTreeMap<&'static str, (u64, u64)> = BTreeMap::new();
    let mut reasons: BTreeMap<String, u64> = BTreeMap::new();
    for c in &r.calls {
        let e = by_fn.entry(call_name(c.input[..4].try_into().unwrap())).or_default();
        if c.success {
            e.0 += 1;
        } else {
            e.1 += 1;
            *reasons.entry(c.revert.clone().unwrap()).or_insert(0) += 1;
        }
    }
    let map = |m: &BTreeMap<String, u64>| {
        m.iter().map(|(k, v)| format!("{}:{v}", js(k))).collect::<Vec<_>>().join(",")
    };
    let fns = by_fn
        .iter()
        .map(|(k, (ok, rv))| format!("{}:{{\"ok\":{ok},\"reverted\":{rv}}}", js(k)))
        .collect::<Vec<_>>()
        .join(",");
    let succeeded = r.calls.iter().filter(|c| c.success).count();
    let logs: usize = r.calls.iter().map(|c| c.logs.len()).sum();
    let _ = writeln!(
        o,
        "\"summary\":{{\"calls\":{},\"succeeded\":{succeeded},\"reverted\":{},\"blocks\":{},\
         \"logs\":{logs},\"checkpoints\":{},\"finalPerpCommitment\":{},\n\"callsByFn\":{{{fns}}},\n\
         \"eventCounts\":{{{}}},\n\"eventDetail\":{{{}}},\n\"revertReasons\":{{{}}}}}",
        r.calls.len(),
        r.calls.len() - succeeded,
        r.blocks.len(),
        r.checkpoints.len(),
        js(&hex(&r.commitment.to_be_bytes::<32>())),
        map(&by_name),
        map(&detail),
        map(&reasons),
    );
    o.push_str("}\n");
    o
}

#[cfg(feature = "fault-inject")]
std::thread_local! {
    /// The last fixture [`emit`] built on this thread — what a fault sweep compares its swept run
    /// against the un-swept one with.
    static LAST_JSON: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// Takes the last fixture [`emit`] built on this thread.
#[cfg(feature = "fault-inject")]
pub(super) fn take_last_json() -> Option<String> {
    LAST_JSON.with(|j| j.borrow_mut().take())
}

/// The recorded chain's block shape: block numbers and tx indexes dense, every call stamped with its
/// block's number and timestamp, the blocks covering every call, and timestamps strictly increasing
/// block to block — or never decreasing, for a scenario that opted into same-second blocks.
fn check_shape(r: &Recorder) {
    let mut expect = 0usize;
    for (k, b) in r.blocks.iter().enumerate() {
        assert_eq!(b.number, k as u64 + 1);
        assert_eq!(b.first_call, expect);
        for (t, c) in r.calls[b.first_call..b.first_call + b.calls].iter().enumerate() {
            assert_eq!((c.block, c.tx_index as usize, c.timestamp), (b.number, t, b.timestamp));
        }
        if k > 0 {
            let prev = r.blocks[k - 1].timestamp;
            if r.same_second {
                assert!(b.timestamp >= prev, "block timestamps must not decrease");
            } else {
                assert!(b.timestamp > prev, "block timestamps must increase");
            }
        }
        expect += b.calls;
    }
    assert_eq!(expect, r.calls.len());
}

/// Checks the fixture's own shape, prints its summary, and writes it when `PERP_FIXTURE_OUT` is
/// set.
fn emit(r: &Recorder, scenario: &str, description: &str, seed: Option<u64>) {
    assert_eq!(r.open_calls, 0, "the last block was not ended");
    assert!(!r.checkpoints.is_empty(), "a fixture needs at least its end checkpoint");
    assert_eq!(r.checkpoints.last().unwrap().after_call, r.calls.len(), "end checkpoint is last");
    check_shape(r);
    let json = to_json(r, scenario, description, seed);
    assert!(json.len() < MAX_FIXTURE_BYTES, "{scenario}: {} bytes", json.len());
    #[cfg(feature = "fault-inject")]
    LAST_JSON.with(|j| *j.borrow_mut() = Some(json.clone()));
    let (by_name, detail) = event_counts(&r.calls);
    let ok = r.calls.iter().filter(|c| c.success).count();
    eprintln!(
        "fixture {scenario}: {} calls ({ok} ok), {} blocks, {} checkpoints, {} bytes\n  events \
         {by_name:?}\n  detail {detail:?}",
        r.calls.len(),
        r.blocks.len(),
        r.checkpoints.len(),
        json.len(),
    );
    if let Ok(dir) = std::env::var("PERP_FIXTURE_OUT") {
        std::fs::create_dir_all(&dir).unwrap();
        let path = std::path::Path::new(&dir).join(format!("{scenario}.json"));
        std::fs::write(&path, json).unwrap();
        eprintln!("  wrote {}", path.display());
    }
}

// ── The block shape (never `emit`, so an export run writes nothing for them) ───────────────────

/// A scenario that opted into same-second blocks records several blocks at one `block.timestamp`,
/// as 0G seals them, and its shape check accepts them.
#[test]
fn fixture_export_blocks_may_share_a_second() {
    const ADMIN: Address = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    let mut r = Recorder::new(100, 1);
    r.allow_same_second();
    r.ok(ADMIN, &initAdminCall { admin: ADMIN }.abi_encode());
    r.next_block(100);
    r.ok(ADMIN, &setOracleAddressCall { oracle: ADMIN }.abi_encode());
    r.next_block(100);
    r.ok(ADMIN, &setMarketManagerAddressCall { manager: ADMIN }.abi_encode());
    r.end_block();
    let shape: Vec<(u64, u64)> = r.blocks.iter().map(|b| (b.number, b.timestamp)).collect();
    assert_eq!(shape, [(1, 100), (2, 100), (3, 100)]);
    check_shape(&r);
}

/// Even there, time never goes back.
#[test]
#[should_panic(expected = "block timestamps must not decrease")]
fn fixture_export_blocks_never_go_back() {
    const ADMIN: Address = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    let mut r = Recorder::new(100, 1);
    r.allow_same_second();
    r.ok(ADMIN, &initAdminCall { admin: ADMIN }.abi_encode());
    r.next_block(99);
}

/// A scenario that did NOT opt in keeps the strict guard, in `next_block`…
#[test]
#[should_panic(expected = "block timestamps must increase")]
fn fixture_export_other_scenarios_keep_strictly_later_blocks() {
    const ADMIN: Address = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    let mut r = Recorder::new(100, 1);
    r.ok(ADMIN, &initAdminCall { admin: ADMIN }.abi_encode());
    r.next_block(100);
}

/// … and in the shape check `emit` runs.
#[test]
#[should_panic(expected = "block timestamps must increase")]
fn fixture_export_the_shape_check_is_strict_unless_opted_in() {
    const ADMIN: Address = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    let mut r = Recorder::new(100, 1);
    r.allow_same_second();
    r.ok(ADMIN, &initAdminCall { admin: ADMIN }.abi_encode());
    r.next_block(100);
    r.ok(ADMIN, &setOracleAddressCall { oracle: ADMIN }.abi_encode());
    r.end_block();
    r.same_second = false;
    check_shape(&r);
}

/// … and, for a scenario that opted in, the shape check refuses a block EARLIER than the one before
/// it on its own. `next_block` cannot be the only guard: a scenario may write the clock directly
/// inside a block (as `cross_golden`'s `at` does), and a block ended after a write backwards
/// records the earlier time.
#[test]
#[should_panic(expected = "block timestamps must not decrease")]
fn fixture_export_the_same_second_shape_check_refuses_a_decrease() {
    const ADMIN: Address = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    let mut r = Recorder::new(100, 1);
    r.allow_same_second();
    r.ok(ADMIN, &initAdminCall { admin: ADMIN }.abi_encode());
    r.next_block(100);
    r.ok(ADMIN, &setOracleAddressCall { oracle: ADMIN }.abi_encode());
    r.next_block(100);
    r.h.now = 99;
    r.ok(ADMIN, &setMarketManagerAddressCall { manager: ADMIN }.abi_encode());
    r.end_block();
    let shape: Vec<(u64, u64)> = r.blocks.iter().map(|b| (b.number, b.timestamp)).collect();
    assert_eq!(shape, [(1, 100), (2, 100), (3, 99)], "the decrease is recorded, for check_shape");
    check_shape(&r);
}

// ── (a) the isolated golden scenario ───────────────────────────────────────────────────────────

mod isolated_golden {
    use super::*;

    pub(super) const CHAIN_ID: u64 = 1;
    pub(super) const ALICE: Address = address!("1111111111111111111111111111111111111111");
    pub(super) const BOB: Address = address!("2222222222222222222222222222222222222222");
    pub(super) const CAROL: Address = address!("3333333333333333333333333333333333333333");
    pub(super) const ADMIN: Address = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    const ORACLE: Address = address!("4444444444444444444444444444444444444444");
    const MANAGER: Address = address!("5555555555555555555555555555555555555555");
    const NEW_ADMIN: Address = address!("6666666666666666666666666666666666666666");
    const FEE_SINK: Address = address!("fee0000000000000000000000000000000000005");
    const MARKET_ID: u64 = 1;
    const TICK: u64 = 1_000_000_000;
    const PRICE: u64 = 100 * TICK;
    const QTY: u64 = 1_000_000;
    /// The golden's early block clock (v46 C, spec §4): every signed call runs in it.
    const SIGNED_TS: u64 = 60;
    const SIGNED_RECV: u64 = 60;

    fn place(side: u8, price: u64, qty: u64, order_type: u8, tif: u8) -> Vec<u8> {
        placeOrderCall {
            marketId: MARKET_ID,
            side,
            price,
            quantity: qty,
            orderType: order_type,
            tif,
            clientOrderId: FixedBytes::default(),
            flags: 0,
        }
        .abi_encode()
    }

    fn signed_place(sk: &SigningKey, side: u8, price: u64, qty: u64, client: [u8; 16]) -> Vec<u8> {
        use crate::account::signing::{put, write_signed_header};
        let mut msg = [0u8; 105];
        let mut c = write_signed_header(&mut msg, b"perpdex_v1_order", CHAIN_ID);
        c = put(&mut msg, c, ALICE.as_slice());
        c = put(&mut msg, c, &MARKET_ID.to_be_bytes());
        c = put(&mut msg, c, &[side]);
        c = put(&mut msg, c, &price.to_be_bytes());
        c = put(&mut msg, c, &qty.to_be_bytes());
        c = put(&mut msg, c, &[0, 0]);
        c = put(&mut msg, c, &client);
        c = put(&mut msg, c, &SIGNED_TS.to_be_bytes());
        c = put(&mut msg, c, &SIGNED_RECV.to_be_bytes());
        c = put(&mut msg, c, &[0, 0]);
        assert_eq!(c, msg.len());
        placeOrderSignedCall {
            account: ALICE,
            marketId: MARKET_ID,
            side,
            price,
            quantity: qty,
            orderType: 0,
            tif: 0,
            clientOrderId: FixedBytes(client),
            timestamp: SIGNED_TS,
            recvWindow: SIGNED_RECV,
            keyId: 0,
            signature: sk.sign(&msg).to_bytes().to_vec().into(),
            flags: 0,
        }
        .abi_encode()
    }

    fn signed_cancel(sk: &SigningKey, order_id: Id) -> Vec<u8> {
        use crate::account::signing::{put, write_signed_header};
        let mut msg = [0u8; 102];
        let mut c = write_signed_header(&mut msg, b"perpdex_v1_cancel", CHAIN_ID);
        c = put(&mut msg, c, ALICE.as_slice());
        c = put(&mut msg, c, &order_id);
        c = put(&mut msg, c, &MARKET_ID.to_be_bytes());
        c = put(&mut msg, c, &SIGNED_TS.to_be_bytes());
        c = put(&mut msg, c, &SIGNED_RECV.to_be_bytes());
        c = put(&mut msg, c, &[0]);
        assert_eq!(c, msg.len());
        cancelOrderSignedCall {
            account: ALICE,
            orderId: order_id.into(),
            marketId: MARKET_ID,
            timestamp: SIGNED_TS,
            recvWindow: SIGNED_RECV,
            keyId: 0,
            signature: sk.sign(&msg).to_bytes().to_vec().into(),
        }
        .abi_encode()
    }

    fn signed_leverage(sk: &SigningKey, leverage: u64) -> Vec<u8> {
        use crate::account::signing::{put, write_signed_header};
        let mut msg = [0u8; 80];
        let mut c = write_signed_header(&mut msg, b"perpdex_v1_leverage", CHAIN_ID);
        c = put(&mut msg, c, ALICE.as_slice());
        c = put(&mut msg, c, &MARKET_ID.to_be_bytes());
        c = put(&mut msg, c, &leverage.to_be_bytes());
        c = put(&mut msg, c, &SIGNED_TS.to_be_bytes());
        c = put(&mut msg, c, &SIGNED_RECV.to_be_bytes());
        c = put(&mut msg, c, &[0]);
        assert_eq!(c, msg.len());
        setLeverageSignedCall {
            account: ALICE,
            marketId: MARKET_ID,
            leverage,
            timestamp: SIGNED_TS,
            recvWindow: SIGNED_RECV,
            keyId: 0,
            signature: sk.sign(&msg).to_bytes().to_vec().into(),
        }
        .abi_encode()
    }

    fn tick(r: &mut Recorder, index: u64, ts: u64) {
        let u = updateIndexPriceCall { marketId: MARKET_ID, indexPrice: index, timestamp: ts };
        r.ok(ORACLE, &u.abi_encode());
    }

    fn id(r: &Recorder) -> Id {
        r.last_ret[..32].try_into().unwrap()
    }

    /// `trading::tests::golden::run_golden_scenario`, call for call, minus its views (an
    /// `eth_call` is not a transaction), with the golden's two clocks (v46 C, spec §4): 60 until
    /// Phase 8's first push, then 3_600 from the 3_615 push on. `split`: the clock move starts a
    /// new block (the chain's shape), the first one checkpointed; otherwise it moves INSIDE the
    /// one block, exactly as the golden's does, so the block commitment is the golden's.
    pub(super) fn scenario(split: bool) -> Recorder {
        let mut r = Recorder::new(60, CHAIN_ID);
        for (u, label) in [
            (ALICE, "alice"),
            (BOB, "bob"),
            (CAROL, "carol"),
            (ADMIN, "admin"),
            (ORACLE, "oracle"),
            (MANAGER, "market_manager"),
            (NEW_ADMIN, "new_admin"),
            (FEE_SINK, "fee_sink"),
        ] {
            r.actor(u, label);
        }
        r.markets = vec![MARKET_ID];
        r.mint(ALICE, 2_000_000_000);
        r.mint(BOB, 2_000_000_000);
        r.mint(CAROL, 10_000_000);
        r.mint(ADMIN, 500_000_000);
        let sk = SigningKey::from_bytes(&[7u8; 32]);

        // Phase 0 — roles.
        r.ok(ADMIN, &initAdminCall { admin: ADMIN }.abi_encode());
        r.init_vault(ADMIN);
        r.refused(ALICE, &initAdminCall { admin: ALICE }.abi_encode(), "already initialised");
        r.ok(ADMIN, &setOracleAddressCall { oracle: ORACLE }.abi_encode());
        r.ok(ADMIN, &setMarketManagerAddressCall { manager: MANAGER }.abi_encode());

        // Phase 1 — the market, then an admin updateMarket.
        let add = addMarketCall {
            marketId: MARKET_ID,
            baseDecimals: 8,
            priceDecimals: 9,
            tickSize: TICK,
            stepSize: QTY,
            minQuantity: QTY,
            maxQuantity: QTY * 1_000,
            maxPrice: PRICE * 10,
            priceUpdateInterval: 15,
            fundingInterval: 3_600,
            interestRate: 100,
            liquidationFeeRateBps: 5_000,
            initialMarkPrice: PRICE,
            priceBandBps: crate::math::MAX_PRICE_BAND_BPS,
        };
        r.ok(MANAGER, &add.abi_encode());
        // v44 V4: the golden's $0.70 minimum order notional (its smallest order; see the golden).
        let min = setMarketMinNotionalCall { marketId: MARKET_ID, minNotional: 700_000 };
        r.ok(MANAGER, &min.abi_encode());
        let update = updateMarketCall {
            marketId: MARKET_ID,
            tickSize: TICK,
            stepSize: QTY,
            minQuantity: QTY,
            maxQuantity: QTY * 2_000,
            maxPrice: PRICE * 10,
            priceUpdateInterval: 15,
            fundingInterval: 3_600,
            interestRate: 100,
            liquidationFeeRateBps: 5_000,
            priceBandBps: crate::math::MAX_PRICE_BAND_BPS,
        };
        r.ok(ADMIN, &update.abi_encode());
        for user in [ALICE, BOB] {
            let rates = setUserFeeRatesCall { user, makerFeePpm: 200, takerFeePpm: 500 };
            r.ok(ADMIN, &rates.abi_encode());
        }
        let rates = setUserFeeRatesCall { user: BOB, makerFeePpm: 0, takerFeePpm: 0 };
        r.refused(BOB, &rates.abi_encode(), "not admin");

        // Phase 2 — oracle bootstrap.
        tick(&mut r, PRICE, 15);

        // Phase 3 — money in.
        for user in [ALICE, BOB] {
            r.deposit(user, 1_500_000_000u64);
            r.ok(user, &transferToPerpCall { amount: 1_000_000_000 }.abi_encode());
        }
        r.deposit(ADMIN, 200_000_000u64);
        r.ok(ADMIN, &transferToPerpCall { amount: 100_000_000 }.abi_encode());

        // Phase 3b — every trader ISOLATED on the flat market.
        for user in [ALICE, BOB, CAROL] {
            let iso = setMarginTypeCall { marketId: MARKET_ID, marginType: 1 };
            r.ok(user, &iso.abi_encode());
        }

        // Phase 4 — leverage.
        r.ok(ALICE, &setLeverageCall { marketId: MARKET_ID, leverage: 3 }.abi_encode());
        r.ok(BOB, &setLeverageCall { marketId: MARKET_ID, leverage: 2 }.abi_encode());

        // Phase 5 — the signed path (relayed by CAROL), leverage retuned both ways.
        let reg = registerApiKeyCall {
            keyId: 0,
            pubkey: FixedBytes(sk.verifying_key().to_bytes()),
            expiry: 0,
        };
        r.ok(ALICE, &reg.abi_encode());
        r.ok(CAROL, &signed_place(&sk, 0, PRICE - 5 * TICK, QTY, [0xA1; 16]));
        let signed_buy = id(&r);
        r.ok(CAROL, &signed_leverage(&sk, 2));
        r.ok(ALICE, &setLeverageCall { marketId: MARKET_ID, leverage: 3 }.abi_encode());

        // Phase 6 — direct trading.
        r.ok(BOB, &place(1, PRICE, QTY, 0, 0));
        r.ok(BOB, &place(1, PRICE, QTY, 0, 0));
        r.ok(BOB, &place(1, PRICE + TICK, QTY, 0, 0));
        r.ok(BOB, &place(1, PRICE + 2 * TICK, QTY, 0, 0));
        r.refused(ALICE, &place(0, PRICE + 2 * TICK, 5 * QTY, 0, 2), "FOK order cannot be fully");
        r.refused(ALICE, &place(0, PRICE, QTY, 0, 3), "PostOnly order would match");
        r.ok(ALICE, &place(0, 0, QTY, 1, 1));
        r.ok(ALICE, &place(0, PRICE + 2 * TICK, 3 * QTY, 0, 0));
        r.ok(ALICE, &place(0, 0, QTY, 1, 1));
        r.ok(BOB, &place(1, PRICE + 10 * TICK, QTY, 0, 3));
        let po_ask = id(&r);
        r.ok(BOB, &cancelOrderCall { orderId: po_ask.into(), marketId: MARKET_ID }.abi_encode());
        r.ok(ALICE, &place(0, PRICE - 10 * TICK, QTY, 0, 0));
        let gtc = id(&r);
        let cancel = cancelOrderCall { orderId: gtc.into(), marketId: MARKET_ID }.abi_encode();
        r.ok(ALICE, &cancel);
        r.refused(ALICE, &cancel, "order not found");
        r.ok(ALICE, &place(1, PRICE + 50 * TICK, QTY, 0, 1));
        r.ok(CAROL, &signed_cancel(&sk, signed_buy));

        // Phase 7 — isolated margin in.
        let add = addPositionMarginCall { marketId: MARKET_ID, amount: 500_000 };
        r.ok(ALICE, &add.abi_encode());

        // Phase 8 — funding: a mid-epoch sample, the epoch boundary, a stale update.
        tick(&mut r, PRICE, 30);
        // The golden's late clock (v46 C): a new block, or inside the same one.
        if split {
            r.checkpoint("t=60: roles, the market, money in, leverage, signed and direct trading");
            r.next_block(3_600);
        } else {
            r.h.now = 3_600;
        }
        tick(&mut r, PRICE, 3_615);
        tick(&mut r, PRICE + TICK, 3_616);
        let remove = removePositionMarginCall { marketId: MARKET_ID, amount: 250_000 };
        r.ok(ALICE, &remove.abi_encode());

        // Phase 9 — insurance fund, crash, liquidation. The withdrawal is only PROPOSED (the
        // golden's Q37: it stays pending, its `pifw` in the commitment); the 72-hour execution is
        // `cross_adl_window`'s S10.
        r.ok(ADMIN, &depositInsuranceFundCall { amount: 50_000_000 }.abi_encode());
        let propose = proposeInsuranceFundWithdrawalCall { amount: 1_000_000 };
        r.ok(ADMIN, &propose.abi_encode());
        let propose = proposeInsuranceFundWithdrawalCall { amount: 1 };
        r.refused(BOB, &propose.abi_encode(), "not admin");
        r.ok(ALICE, &place(0, PRICE - 30 * TICK, QTY, 0, 0));
        r.ok(ALICE, &place(1, PRICE, QTY, 0, 0));
        r.ok(BOB, &place(0, PRICE - 20 * TICK, 3 * QTY, 0, 0));
        tick(&mut r, PRICE - 30 * TICK, 3_630);
        let liq = liquidateCall { user: ALICE, marketId: MARKET_ID };
        r.refused(CAROL, &liq.abi_encode(), "liquidate: no open position");

        // Phase 9b — CAROL funds up and closes BOB's residual short through the head bid.
        r.deposit(CAROL, 10_000_000u64);
        r.ok(CAROL, &transferToPerpCall { amount: 5_000_000 }.abi_encode());
        r.ok(BOB, &place(0, PRICE - 20 * TICK, QTY, 0, 0));
        r.ok(BOB, &place(0, PRICE - 20 * TICK, QTY, 0, 0));
        r.ok(CAROL, &place(1, PRICE - 20 * TICK, QTY, 0, 0));

        // Phase 9c — a resting sell against a non-flat position, priced at the assuming price.
        tick(&mut r, PRICE - 10 * TICK, 3_645);
        r.ok(CAROL, &place(1, PRICE - 19 * TICK, QTY, 0, 0));

        // Phase 9d — an untriggered reduce-only stop.
        let stop = placeAlgoOrderCall {
            algoType: 0,
            marketId: MARKET_ID,
            side: 0,
            orderType: 1,
            triggerPrice: PRICE + 20 * TICK,
            price: 0,
            quantity: QTY,
            tif: 0,
            workingType: 0,
            clientAlgoId: FixedBytes::default(),
            flags: 1,
        };
        r.ok(CAROL, &stop.abi_encode());

        // Phase 10 — solvent exit, key revoked, admin handed over.
        r.ok(BOB, &transferFromPerpCall { amount: 500_000_000 }.abi_encode());
        r.withdraw(BOB, 500_000_000u64);
        r.ok(ALICE, &revokeApiKeyCall { keyId: 0 }.abi_encode());
        // The two-step handover (vault round), the golden's call for call.
        let bob = transferAdminCall { newAdmin: BOB };
        r.refused(BOB, &bob.abi_encode(), "caller is not admin");
        r.refused(NEW_ADMIN, &acceptAdminCall {}.abi_encode(), "no admin transfer pending");
        r.ok(ADMIN, &transferAdminCall { newAdmin: NEW_ADMIN }.abi_encode());
        r.refused(BOB, &acceptAdminCall {}.abi_encode(), "caller is not the pending admin");
        r.ok(NEW_ADMIN, &acceptAdminCall {}.abi_encode());

        // Phase 11 — the freeze round's configuration, the golden's call for call (after the last
        // fee and the last withdrawal: no business value moves).
        let rates =
            setMarketFeeRatesCall { marketId: MARKET_ID, makerFeePpm: 200, takerFeePpm: 500 };
        r.refused(BOB, &rates.abi_encode(), "caller is not admin or market manager");
        r.ok(MANAGER, &rates.abi_encode());
        let limit = setWithdrawalLimitCall { limit: 1_000_000_000_000_000 };
        r.refused(MANAGER, &limit.abi_encode(), "not authorised: caller is not admin");
        r.ok(NEW_ADMIN, &limit.abi_encode());
        let sink = setFeeRecipientCall { recipient: FEE_SINK };
        r.refused(ADMIN, &sink.abi_encode(), "not authorised: caller is not admin");
        for bad in [PERP_DEX_ADDRESS, TEST_VAULT] {
            let bad = setFeeRecipientCall { recipient: bad };
            r.refused(NEW_ADMIN, &bad.abi_encode(), "setFeeRecipient: invalid recipient address");
        }
        r.ok(NEW_ADMIN, &sink.abi_encode());
        r
    }
}

#[test]
#[ignore = "fixture exporter — PERP_FIXTURE_OUT=<dir> cargo test -p perp-engine --lib \
            fixture_export -- --ignored"]
pub(super) fn fixture_export_isolated_golden() {
    // The golden's rules, whatever this binary's latest fork is.
    let _fork = crate::fork::testing::schedule(&[]);
    // The scenario as pinned: one block, its clock moving inside it (v46 C).
    let mut pin = isolated_golden::scenario(false);
    pin.checkpoint("end: the golden scenario's end state");
    assert_eq!(pin.blocks.len(), 1, "the golden scenario is one block");
    assert_eq!(
        B256::from(pin.commitment.to_be_bytes::<32>()),
        crate::trading::tests::golden::GOLDEN_COMMITMENT,
        "the replay is not the golden scenario write for write"
    );
    // The fixture: a block per clock value, ending with every getter byte-identical.
    let mut r = isolated_golden::scenario(true);
    r.checkpoint("end: the golden scenario's end state");
    assert_eq!(r.blocks.len(), 2);
    let (a, b) = (&pin.checkpoints[0].reads, &r.checkpoints.last().unwrap().reads);
    assert_eq!(a.len(), b.len());
    for (x, y) in a.iter().zip(b) {
        assert_eq!((x.name, &x.input), (y.name, &y.input));
        assert_eq!(x.ret, y.ret, "{}{}: block boundaries moved the end state", x.name, x.args);
    }
    emit(
        &r,
        "isolated_golden",
        "trading::tests::golden (commitment_golden_scenario), call for call, a block per clock \
         value (60, then 3_600 from the 3_615 push on; the golden moves its clock inside one \
         block, and the one-block run reproduces the pinned GOLDEN_COMMITMENT, the split run \
         ending with every getter byte-identical). ISOLATED margin: \
         roles, one market (8/9 decimals), fee rates, signed place / cancel / leverage, FOK and \
         PostOnly refusals, market / limit / IOC / PostOnly orders, cancels, isolated margin in \
         and out, a funding epoch, the insurance fund, an auto-liquidation with cancel-all and a \
         residual, an untriggered reduce-only stop, withdraw, the two-step admin handover \
         (transferAdmin + acceptAdmin), then the freeze round's configuration by the new admin and \
         the market manager (market default fee rates, the withdrawal limit, a separate fee \
         recipient) and its refusals.",
        None,
    );
}

// ── (b) the cross golden scenario ──────────────────────────────────────────────────────────────

mod cross_golden {
    use super::*;

    const ADMIN: Address = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    const ORACLE: Address = address!("0000000000000000000000000000000000000c1e");
    const ALICE: Address = address!("1111111111111111111111111111111111111111");
    const BOB: Address = address!("2222222222222222222222222222222222222222");
    const DAVE: Address = address!("4444444444444444444444444444444444444444");
    const ERIN: Address = address!("5555555555555555555555555555555555555555");
    const MAKER: Address = address!("7777777777777777777777777777777777777777");
    const FEE_SINK: Address = address!("fee0000000000000000000000000000000000005");
    const M1: u64 = 1;
    const M2: u64 = 2;
    const M3: u64 = 3;
    const MARKETS: [u64; 3] = [M1, M2, M3];
    const USD: u64 = 1_000_000;
    const BUY: u8 = 0;
    const SELL: u8 = 1;
    const GTC: u8 = 0;
    const IOC: u8 = 1;
    const ISOLATED: u8 = 1;

    const fn px(dollars: u64) -> u64 {
        dollars * 100
    }

    fn order(market: u64, side: u8, price: u64, qty: u64, tif: u8, flags: u8) -> Vec<u8> {
        placeOrderCall {
            marketId: market,
            side,
            price,
            quantity: qty,
            orderType: 0,
            tif,
            clientOrderId: FixedBytes::default(),
            flags,
        }
        .abi_encode()
    }

    /// The block clock moves to `t`. `split`: a new block, the one before it checkpointed as
    /// `label`; otherwise the clock moves inside the one block, as in `tests::cross_golden`.
    fn at(r: &mut Recorder, split: bool, t: u64, label: &str) {
        if r.h.now == t {
            return;
        }
        if split {
            r.checkpoint(label);
            r.next_block(t);
        } else {
            r.h.now = t;
        }
    }

    fn tick(r: &mut Recorder, split: bool, m: u64, dollars: u64, t: u64, label: &str) {
        at(r, split, t, label);
        let u = updateIndexPriceCall { marketId: m, indexPrice: px(dollars), timestamp: t };
        r.ok(ORACLE, &u.abi_encode());
    }

    /// `tests::cross_golden::run_cross_golden_scenario`, call for call, minus its views.
    pub(super) fn scenario(split: bool) -> Recorder {
        let mut rec = Recorder::new(900, 1);
        let r = &mut rec;
        for (u, label) in [
            (ADMIN, "admin"),
            (ORACLE, "oracle"),
            (ALICE, "alice"),
            (BOB, "bob"),
            (DAVE, "dave"),
            (ERIN, "erin"),
            (MAKER, "maker"),
            (FEE_SINK, "fee_sink"),
        ] {
            r.actor(u, label);
        }
        r.markets = MARKETS.to_vec();
        for (user, dollars) in [
            (ALICE, 1_000),
            (BOB, 5_000),
            (DAVE, 700),
            (ERIN, 1_000),
            (MAKER, 100_000),
            (ADMIN, 2_000),
        ] {
            r.mint(user, dollars * USD);
        }

        // Phase 0 (t = 900) — roles, the three markets and their default fee rates, the users'
        // fee rates, the fee recipient, the withdrawal limit.
        r.ok(ADMIN, &initAdminCall { admin: ADMIN }.abi_encode());
        r.init_vault(ADMIN);
        r.ok(ADMIN, &setOracleAddressCall { oracle: ORACLE }.abi_encode());
        for m in MARKETS {
            let add = addMarketCall {
                marketId: m,
                baseDecimals: 0,
                priceDecimals: 2,
                tickSize: 1,
                stepSize: 1,
                minQuantity: 1,
                maxQuantity: 1_000_000,
                maxPrice: px(1_000_000),
                priceUpdateInterval: 15,
                fundingInterval: if m == M1 { 3_600 } else { 0 },
                interestRate: 100,
                liquidationFeeRateBps: 5_000,
                initialMarkPrice: px(100),
                priceBandBps: crate::math::MAX_PRICE_BAND_BPS,
            };
            r.ok(ADMIN, &add.abi_encode());
            let rates = setMarketFeeRatesCall { marketId: m, makerFeePpm: 100, takerFeePpm: 400 };
            r.ok(ADMIN, &rates.abi_encode());
        }
        for user in [ALICE, BOB] {
            let rates = setUserFeeRatesCall { user, makerFeePpm: 200, takerFeePpm: 500 };
            r.ok(ADMIN, &rates.abi_encode());
        }
        r.ok(ADMIN, &setFeeRecipientCall { recipient: FEE_SINK }.abi_encode());
        r.ok(ADMIN, &setWithdrawalLimitCall { limit: 150 * u128::from(USD) }.abi_encode());

        // Phase 1 — money in; the admin seeds the insurance fund.
        for (user, dollars) in [
            (ALICE, 600),
            (BOB, 5_000),
            (DAVE, 700),
            (ERIN, 1_000),
            (MAKER, 100_000),
            (ADMIN, 2_000),
        ] {
            let spot = if user == ALICE { 1_000 } else { dollars };
            r.deposit(user, spot * USD);
            r.ok(user, &transferToPerpCall { amount: dollars * USD }.abi_encode());
        }
        r.ok(ADMIN, &depositInsuranceFundCall { amount: 1_000 * USD }.abi_encode());
        // ALICE withdraws $100 twice under the $150 limit on the NET outflow — the hour's deposits
        // offset both (spec §10 H1) — and a single $151 is refused by the limit.
        r.withdraw(ALICE, 100 * USD);
        r.withdraw(ALICE, 100 * USD);
        let refusal = r.try_withdraw(ALICE, 151 * USD).expect_err("the limit refuses it");
        assert_eq!(
            refusal,
            "vaultWithdraw: exceeds the global 24h withdrawal limit, try again later"
        );

        // Phase 2 — the first ticks on M1 and M3, and M2's only one (v46 C: its price is fresh
        // for its leverage, its trades and ERIN's M3 order; never again after).
        let l0 = "t=900: roles, markets, money in, first ticks, margin types, positions, resting \
                  bids";
        tick(r, split, M1, 100, 900, l0);
        tick(r, split, M3, 100, 900, l0);
        tick(r, split, M2, 100, 900, l0);

        // Phase 3 — margin types (the default is CROSSED; only these go ISOLATED) and leverage.
        for m in MARKETS {
            r.ok(BOB, &setMarginTypeCall { marketId: m, marginType: ISOLATED }.abi_encode());
        }
        r.ok(ALICE, &setMarginTypeCall { marketId: M2, marginType: ISOLATED }.abi_encode());
        for (user, m) in [(ALICE, M1), (DAVE, M2), (DAVE, M3), (ERIN, M3)] {
            r.ok(user, &setLeverageCall { marketId: m, leverage: 3 }.abi_encode());
        }

        // Phase 4 — positions; resting bids.
        r.ok(BOB, &order(M1, SELL, px(100), 10, GTC, 0));
        r.ok(ALICE, &order(M1, BUY, px(100), 10, IOC, 0));
        r.ok(MAKER, &order(M2, SELL, px(100), 10, GTC, 0));
        r.ok(DAVE, &order(M2, BUY, px(100), 10, IOC, 0));
        r.ok(ERIN, &order(M2, BUY, px(100), 2, GTC, 0));
        r.ok(ALICE, &order(M2, SELL, px(100), 2, IOC, 0));
        r.ok(BOB, &order(M3, BUY, px(100), 10, GTC, 0));
        r.ok(DAVE, &order(M3, SELL, px(100), 10, IOC, 0));
        r.ok(MAKER, &order(M3, SELL, px(190), 6, GTC, 0));
        r.ok(ALICE, &order(M1, BUY, px(50), 1, GTC, 0));
        r.ok(ALICE, &order(M2, BUY, px(60), 1, GTC, 0));
        r.ok(MAKER, &order(M1, BUY, px(70), 4, GTC, 0));
        // t = 915: M3's mark is lifted to $128 (band [$64, $192], v44 V2a) so ERIN's $190 IOC
        // fills inside the ±50% band, as in the cross golden.
        tick(r, split, M3, 128, 915, l0);
        r.ok(ERIN, &order(M3, BUY, px(190), 6, IOC, 0));

        // Phase 5 — M1's funding epoch.
        let l915 = "t=915: M3 ticked to $128; ERIN's IOC buy fills MAKER's $190 ask";
        tick(r, split, M1, 100, 1_800, l915);
        tick(r, split, M3, 100, 1_800, l915);
        let l1 = "t=1800: mid-epoch ticks on M1 and M3";
        tick(r, split, M1, 100, 4_500, l1);
        tick(r, split, M3, 100, 4_500, l1);

        // Phase 6 (t = 4515) — M1 crashes: ALICE's PARTIAL cross liquidation.
        let l2 = "t=4500: M1's funding epoch rolls over";
        tick(r, split, M1, 70, 4_515, l2);
        assert_eq!(count(r, "CrossLiquidationEnded"), 1, "ALICE's episode ended");

        // Phase 7 (t = 4530) — M3 spikes: DAVE bankrupt, ADL, the stale M2 leg skipped.
        let l3 = "t=4515: M1 crashes; ALICE's partial cross liquidation (cancel-all, IOC at the \
                  bankruptcy price, fee, flag ended)";
        tick(r, split, M3, 180, 4_530, l3);
        assert_eq!(count(r, "Adl"), 1, "DAVE's M3 short ADL-ed");

        // Phase 8 (t = 4545) — flagged, DAVE may only reduce; his reduce-only close ends the
        // episode and the insurance fund clears his negative wallet.
        let l4 = "t=4530: M3 spikes; DAVE bankrupt, ADL against BOB at the mark, stale M2 leg \
                  skipped, flag stays";
        at(r, split, 4_545, l4);
        let plain = order(M2, SELL, px(100), 1, IOC, 0);
        r.refused(DAVE, &plain, "-2023 User in liquidation mode now.");
        // M2 is stale (v46 C): MAKER's closing bid carries the reduce-only flag.
        r.ok(MAKER, &order(M2, BUY, px(100), 10, GTC, 1));
        r.ok(DAVE, &order(M2, SELL, px(100), 10, IOC, 1));
        assert_eq!(count(r, "CrossLiquidationEnded"), 2, "DAVE's episode ended too");
        rec
    }
}

#[test]
#[ignore = "fixture exporter — PERP_FIXTURE_OUT=<dir> cargo test -p perp-engine --lib \
            fixture_export -- --ignored"]
pub(super) fn fixture_export_cross_golden() {
    // The golden's rules, whatever this binary's latest fork is.
    let _fork = crate::fork::testing::schedule(&[]);
    // The scenario as pinned: one block, the clock moving inside it.
    let mut pin = cross_golden::scenario(false);
    pin.end_block();
    assert_eq!(pin.blocks.len(), 1);
    assert_eq!(
        B256::from(pin.commitment.to_be_bytes::<32>()),
        crate::tests::cross_golden::CROSS_GOLDEN_COMMITMENT,
        "the one-block replay is not the cross golden scenario write for write"
    );
    pin.checkpoint("end");
    // The fixture: a block per clock value, every block checkpointed.
    let mut r = cross_golden::scenario(true);
    r.checkpoint(
        "t=4545 (end): DAVE refused (-2023), closes his last leg reduce-only; the episode ends and \
         the insurance fund clears his negative wallet",
    );
    // Seven: v44's M3 tick at t = 915 (ERIN's $190 fill inside the ±50% band) is its own block.
    assert_eq!(r.blocks.len(), 7);
    let (a, b) = (&pin.checkpoints[0].reads, &r.checkpoints.last().unwrap().reads);
    assert_eq!(a.len(), b.len());
    for (x, y) in a.iter().zip(b) {
        assert_eq!((x.name, &x.input), (y.name, &y.input));
        assert_eq!(x.ret, y.ret, "{}{}: block boundaries moved the end state", x.name, x.args);
    }
    emit(
        &r,
        "cross_golden",
        "cross_golden_tests (cross_golden_scenario), call for call, a new block whenever the clock \
         moves (that scenario moves it inside one block; the one-block run reproduces the pinned \
         CROSS_GOLDEN_COMMITMENT and the split run ends with every getter byte-identical). Three \
         markets, MIXED accounts (ALICE CROSSED M1 / ISOLATED M2, BOB ISOLATED, DAVE / ERIN / \
         MAKER CROSSED), M1 funding settled into the cross wallet, ALICE's partial cross \
         liquidation with cancel-all (her ISOLATED market's order too), DAVE bankrupt with ADL \
         against an isolated winner, a stale market skipped (Q10), -2023, the flag ended by a \
         reduce-only close, and the negative-wallet clearance (AccountBalanceChanged reason 7). \
         v44: every market's band is the widest valid one (5000 bps), and M3 is ticked to $128 at \
         t = 915 so ERIN's $190 buy fills inside it. \
         Freeze round (v43): every market's default fee rates are 100 / 400 ppm, which DAVE, ERIN \
         and MAKER pay (ALICE and BOB have their own 200 / 500); every fee is credited to a \
         separate fee recipient (fee_sink); a $150 withdrawal limit on the net outflow admits \
         ALICE's two $100 withdrawals (the hour's deposits offset them) and refuses a single \
         $151.",
        None,
    );
}

// ── (c) / (d) the seeded random trace ──────────────────────────────────────────────────────────

mod random_trace {
    use super::*;

    const ADMIN: Address = address!("a0000000000000000000000000000000000000ad");
    const ORACLE: Address = address!("a0000000000000000000000000000000000000c1");
    const KEEPER: Address = address!("a0000000000000000000000000000000000000ee");
    /// Deep liquidity, ISOLATED at leverage 1 everywhere (both modes).
    const LP1: Address = address!("b000000000000000000000000000000000000001");
    /// Deep liquidity at leverage 1: CROSSED in the mixed trace, ISOLATED in the isolated one.
    const LP2: Address = address!("b000000000000000000000000000000000000002");
    const LPS: [Address; 2] = [LP1, LP2];
    /// The scenes' own accounts (never picked by a random step, so each scene starts from a state
    /// it knows): X1 the liquidation with cancel-all (CROSSED in the mixed trace), X2 the bankrupt
    /// short ADL-ed (CROSSED in the mixed trace), X3 the fat-finger close (CROSSED in the mixed
    /// trace: the negative-wallet clearance), X4 an ISOLATED long liquidated by X1's crash.
    const X1: Address = address!("d000000000000000000000000000000000000001");
    const X2: Address = address!("d000000000000000000000000000000000000002");
    pub(super) const X3: Address = address!("d000000000000000000000000000000000000003");
    const X4: Address = address!("d000000000000000000000000000000000000004");
    const SCENE_ACTORS: [(Address, &str, u64); 4] = [
        (X1, "x1_liquidated", 4_000),
        (X2, "x2_bankrupt", 20_000),
        (X3, "x3_fat_finger", 10_000),
        (X4, "x4_isolated_liquidated", 4_000),
    ];
    /// 2025-10-26 00:00 UTC: a multiple of every interval below (15 s, 3_600 s, 28_800 s).
    const T0: u64 = 1_761_436_800;
    const USD: u64 = 1_000_000;
    const BUY: u8 = 0;
    const SELL: u8 = 1;
    const LIMIT: u8 = 0;
    const MKT: u8 = 1;
    const GTC: u8 = 0;
    const IOC: u8 = 1;
    const FOK: u8 = 2;
    const POST_ONLY: u8 = 3;
    const RO: u8 = 0b01;
    const CLOSE_POSITION: u8 = 0b10;
    const CROSSED: u8 = 0;
    const ISOLATED: u8 = 1;
    /// `internalTransfer` wallet code of the perp wallet.
    const PERP_WALLET: u8 = 1;

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub(super) enum Mode {
        /// CROSSED by default, a third of (trader, market) pairs ISOLATED, switches allowed.
        Mixed,
        /// Every trading actor ISOLATED on every market before it trades; no switch back.
        Isolated,
    }

    /// A market: shaped like the devnet's BTC / ETH / SOL (`scripts/setup.js`), with funding fast
    /// enough to roll over inside the trace, the clearance fee on two of them, and a ±10% price
    /// band on one (the other two run the widest band the ABI accepts, ±50%, v44 V2a). All three on the harness's 3 / 2 decimals (the devnet SOL is 2 / 2): its shadow
    /// ledger values every notional with ONE decimals pair per run.
    #[derive(Clone, Copy)]
    struct Spec {
        id: u64,
        bd: u32,
        pd: u32,
        tick: u64,
        max_qty: u64,
        max_price: u64,
        mark0: u64,
        funding_interval: u64,
        interest: i64,
        fee_bps: u32,
        band_bps: u32,
        /// `(lower bound in dollars, max leverage)`, MM derived; empty = `addMarket`'s default
        /// (one bracket at 3x).
        tiers: &'static [(u64, u32)],
    }

    const SPECS: [Spec; 3] = [
        Spec {
            id: 2,
            bd: 3,
            pd: 2,
            tick: 10,
            max_qty: 1_000_000,
            max_price: 100_000_000,
            mark0: 10_000_000,
            funding_interval: 3_600,
            interest: 100,
            fee_bps: 5_000,
            band_bps: crate::math::MAX_PRICE_BAND_BPS,
            tiers: &[(0, 20), (50_000, 10), (250_000, 5)],
        },
        Spec {
            id: 4,
            bd: 3,
            pd: 2,
            tick: 1,
            max_qty: 10_000_000,
            max_price: 10_000_000,
            mark0: 300_000,
            funding_interval: 3_600,
            interest: -50,
            fee_bps: 5_000,
            band_bps: 1_000,
            tiers: &[(0, 10)],
        },
        Spec {
            id: 6,
            bd: 3,
            pd: 2,
            tick: 1,
            max_qty: 100_000_000,
            max_price: 1_000_000,
            mark0: 15_000,
            funding_interval: 0,
            interest: 0,
            fee_bps: 0,
            band_bps: crate::math::MAX_PRICE_BAND_BPS,
            tiers: &[],
        },
    ];

    fn max_lev(s: &Spec) -> u64 {
        s.tiers.first().map(|t| t.1 as u64).unwrap_or(3)
    }

    /// The largest notional (dollars) a scene opens at `max_lev`: 90 % of the first tier.
    fn first_tier_cap(s: &Spec) -> u64 {
        s.tiers.get(1).map(|t| t.0 * 9 / 10).unwrap_or(u64::MAX)
    }

    fn trader(i: u8) -> Address {
        let mut b = [0u8; 20];
        b[0] = 0xc0;
        b[19] = i;
        Address::from(b)
    }

    fn snap(p: u64, s: &Spec) -> u64 {
        (p.min(s.max_price) / s.tick * s.tick).max(s.tick)
    }

    /// `mk` moved by `bps` (up or down), on market `k`'s grid.
    fn off(k: usize, mk: u64, bps: u64, up: bool) -> u64 {
        let d = (mk as u128 * bps as u128 / 10_000) as u64;
        snap(if up { mk + d } else { mk.saturating_sub(d) }, &SPECS[k])
    }

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n.max(1)
        }

        fn pick<T: Copy>(&mut self, v: &[T]) -> T {
            v[self.below(v.len() as u64) as usize]
        }

        fn chance(&mut self, num: u64, den: u64) -> bool {
            self.below(den) < num
        }
    }

    fn order(m: u64, side: u8, price: u64, qty: u64, kind: u8, tif: u8, flags: u8) -> Vec<u8> {
        placeOrderCall {
            marketId: m,
            side,
            price,
            quantity: qty,
            orderType: kind,
            tif,
            clientOrderId: FixedBytes::default(),
            flags,
        }
        .abi_encode()
    }

    fn item(m: u64, side: u8, price: u64, qty: u64, kind: u8, tif: u8, flags: u8) -> PlaceItem {
        PlaceItem {
            marketId: m,
            side,
            price,
            quantity: qty,
            orderType: kind,
            tif,
            clientOrderId: FixedBytes::default(),
            flags,
        }
    }

    /// A conditional: `kind` 1 STOP_MARKET / 3 TAKE_PROFIT_MARKET (`flags` RO or CLOSE_POSITION,
    /// `qty` 0 with CLOSE_POSITION), or 4 TRAILING_STOP_MARKET (`price` = callback bps).
    fn algo(m: u64, side: u8, kind: u8, trigger: u64, price: u64, qty: u64, flags: u8) -> Vec<u8> {
        placeAlgoOrderCall {
            algoType: 0,
            marketId: m,
            side,
            orderType: kind,
            triggerPrice: trigger,
            price,
            quantity: qty,
            tif: 0,
            workingType: 0,
            clientAlgoId: FixedBytes::default(),
            flags,
        }
        .abi_encode()
    }

    pub(super) struct Gen {
        pub(super) r: Recorder,
        rng: Rng,
        mode: Mode,
        /// Every account that trades by its own decision: the six traders and their subs.
        traders: Vec<Address>,
        /// `(master, sub)`.
        subs: Vec<(Address, Address)>,
        index: [u64; 3],
        last_tick: [u64; 3],
        /// The markets in play, as indexes into [`SPECS`].
        ks: Vec<usize>,
    }

    impl Gen {
        /// Setup on the markets `ks` (indexes into [`SPECS`]), checkpointed as "setup".
        pub(super) fn new(seed: u64, mode: Mode, ks: &[usize]) -> Gen {
            let mut r = Recorder::new(T0, 1);
            let mut rng = Rng(seed);
            r.markets = ks.iter().map(|&k| SPECS[k].id).collect();
            for (a, l) in [(ADMIN, "admin"), (ORACLE, "oracle"), (KEEPER, "keeper")] {
                r.actor(a, l);
            }
            r.actor(LP1, "lp1");
            r.actor(LP2, "lp2");
            let traders: Vec<Address> = (1..=6).map(trader).collect();
            for (i, t) in traders.iter().enumerate() {
                r.actor(*t, &format!("t{}", i + 1));
            }
            for (x, label, _) in SCENE_ACTORS {
                r.actor(x, label);
            }
            r.mint(ADMIN, 5_000_000 * USD);
            for lp in LPS {
                r.mint(lp, 2_000_000_000 * USD);
            }
            for t in &traders {
                r.mint(*t, (20_000 + rng.below(180_000)) * USD);
            }
            for (x, _, dollars) in SCENE_ACTORS {
                r.mint(x, dollars * USD);
            }
            let mut g = Gen {
                r,
                rng,
                mode,
                traders: traders.clone(),
                subs: Vec::new(),
                index: [0; 3],
                last_tick: [0; 3],
                ks: ks.to_vec(),
            };

            // Block 1 — roles, markets and their tiers, the fee schedule, the insurance fund, the
            // first ticks.
            g.r.ok(ADMIN, &initAdminCall { admin: ADMIN }.abi_encode());
            g.r.init_vault(ADMIN);
            g.r.ok(ADMIN, &setOracleAddressCall { oracle: ORACLE }.abi_encode());
            for s in ks.iter().map(|&k| SPECS[k]) {
                let add = addMarketCall {
                    marketId: s.id,
                    baseDecimals: s.bd,
                    priceDecimals: s.pd,
                    tickSize: s.tick,
                    stepSize: 1,
                    minQuantity: 1,
                    maxQuantity: s.max_qty,
                    maxPrice: s.max_price,
                    priceUpdateInterval: 15,
                    fundingInterval: s.funding_interval,
                    interestRate: s.interest,
                    liquidationFeeRateBps: s.fee_bps,
                    initialMarkPrice: s.mark0,
                    priceBandBps: s.band_bps,
                };
                // Each market keeps `addMarket`'s 10 USDC minimum order notional (v44 V4), as the
                // devnet does. `rand_qty` draws from one unit up, so now and then a random
                // non-reduce-only order is worth less and is refused `placeOrder: notional below
                // minimum` (batch reason 37): one in mixed_random, one in isolated_random, none in
                // isolated_random_m2 at the pinned seeds, the coverage floors unchanged.
                g.r.ok(ADMIN, &add.abi_encode());
                if !s.tiers.is_empty() {
                    let tiers = setMarginTiersCall {
                        marketId: s.id,
                        lowerBounds: s.tiers.iter().map(|t| t.0 * USD).collect(),
                        maxLeverages: s.tiers.iter().map(|t| t.1).collect(),
                        maintMarginRatesPpm: s.tiers.iter().map(|_| 0).collect(),
                        notionalCap: 0,
                    };
                    g.r.ok(ADMIN, &tiers.abi_encode());
                }
            }
            g.r.ok(ADMIN, &setMaxMakerRebateCall { maxMakerRebatePpm: 100 }.abi_encode());
            for (i, t) in traders.iter().enumerate() {
                let maker = if i % 2 == 0 { -50 } else { 200 };
                let rates = setUserFeeRatesCall { user: *t, makerFeePpm: maker, takerFeePpm: 500 };
                g.r.ok(ADMIN, &rates.abi_encode());
            }
            g.r.deposit(ADMIN, 3_000_000 * USD);
            g.r.ok(ADMIN, &transferToPerpCall { amount: 2_000_000 * USD }.abi_encode());
            g.r.ok(ADMIN, &depositInsuranceFundCall { amount: 1_000_000 * USD }.abi_encode());
            for &k in ks {
                assert!(g.tick(k, SPECS[k].mark0));
            }

            // Block 2 — money in.
            g.r.next_block(T0 + 3);
            for lp in LPS {
                g.r.deposit(lp, 1_000_000_000 * USD);
                g.r.ok(lp, &transferToPerpCall { amount: 1_000_000_000 * USD }.abi_encode());
            }
            for t in traders.clone() {
                let held = g.erc20(t);
                let spot = held / 10 * (7 + g.rng.below(3));
                g.r.deposit(t, spot);
                let perp = spot / 10 * (6 + g.rng.below(4));
                g.r.ok(t, &transferToPerpCall { amount: perp }.abi_encode());
            }
            for (x, _, dollars) in SCENE_ACTORS {
                g.r.deposit(x, dollars * USD);
                g.r.ok(x, &transferToPerpCall { amount: dollars * USD }.abi_encode());
            }

            // Block 3 — margin types, leverage, sub-accounts.
            g.r.next_block(T0 + 6);
            for s in ks.iter().map(|&k| SPECS[k]) {
                let iso = setMarginTypeCall { marketId: s.id, marginType: ISOLATED };
                g.r.ok(LP1, &iso.abi_encode());
                if mode == Mode::Isolated {
                    g.r.ok(LP2, &iso.abi_encode());
                }
                for lp in LPS {
                    g.r.ok(lp, &setLeverageCall { marketId: s.id, leverage: 1 }.abi_encode());
                }
            }
            for t in traders.clone() {
                g.configure(t);
            }
            // The scene accounts: X1–X3 keep the default (CROSSED) in the mixed trace, X4 is
            // ISOLATED in both; every one at its markets' top leverage.
            for (x, _, _) in SCENE_ACTORS {
                for s in ks.iter().map(|&k| SPECS[k]) {
                    if mode == Mode::Isolated || x == X4 {
                        let iso = setMarginTypeCall { marketId: s.id, marginType: ISOLATED };
                        g.r.ok(x, &iso.abi_encode());
                    }
                    let lev = setLeverageCall { marketId: s.id, leverage: max_lev(&s) };
                    g.r.ok(x, &lev.abi_encode());
                }
            }
            for master in [traders[0], traders[3]] {
                g.r.ok(master, &createSubAccountCall { name: "sub".into() }.abi_encode());
                let sub = createSubAccountCall::abi_decode_returns(&g.r.last_ret).unwrap();
                let label = format!("{}.sub", g.label(master));
                g.r.actor(sub, &label);
                g.subs.push((master, sub));
                g.traders.push(sub);
                let x = u64::try_from(g.r.view(&getAccountCall { user: master }).maxWithdrawAmount)
                    .unwrap();
                let amount = ((10_000 + g.rng.below(20_000)) * USD).min(x / 2);
                let to_sub = internalTransferCall {
                    to: sub,
                    fromWallet: PERP_WALLET,
                    toWallet: PERP_WALLET,
                    amount,
                };
                g.r.ok(master, &to_sub.abi_encode());
                g.configure(sub);
            }
            g.r.checkpoint(
                "setup: roles, markets, fees, insurance fund, money in, margin types, leverage, \
                 sub-accounts",
            );
            g
        }

        fn label(&self, a: Address) -> String {
            self.r.actors.iter().find(|(x, _)| *x == a).unwrap().1.clone()
        }

        /// Margin type (by mode) and a random leverage on every market, through `asSubAccount` for
        /// a sub.
        fn configure(&mut self, u: Address) {
            for s in self.ks.clone().into_iter().map(|k| SPECS[k]) {
                let iso = match self.mode {
                    Mode::Isolated => true,
                    Mode::Mixed => self.rng.chance(1, 3),
                };
                if iso {
                    let input = setMarginTypeCall { marketId: s.id, marginType: ISOLATED };
                    self.call(u, input.abi_encode()).unwrap();
                }
                let cap = max_lev(&s);
                let lev = if self.rng.chance(1, 2) { cap } else { 1 + self.rng.below(cap) };
                let set = setLeverageCall { marketId: s.id, leverage: lev };
                self.call(u, set.abi_encode()).unwrap();
            }
        }

        fn master_of(&self, u: Address) -> Option<Address> {
            self.subs.iter().find(|(_, s)| *s == u).map(|(m, _)| *m)
        }

        /// `u`'s call, through `asSubAccount` when `u` is a sub.
        fn call(&mut self, u: Address, input: Vec<u8>) -> Result<Vec<Log>, String> {
            match self.master_of(u) {
                Some(master) => {
                    let wrapped = asSubAccountCall { subAccount: u, data: Bytes::from(input) };
                    self.r.send(master, &wrapped.abi_encode())
                }
                None => self.r.send(u, &input),
            }
        }

        /// A placement; the order id on success.
        #[allow(clippy::too_many_arguments)]
        fn place(
            &mut self,
            u: Address,
            m: u64,
            side: u8,
            price: u64,
            qty: u64,
            kind: u8,
            tif: u8,
            flags: u8,
        ) -> Option<Id> {
            let input = order(m, side, price, qty, kind, tif, flags);
            self.call(u, input).ok().map(|_| self.r.last_ret[..32].try_into().unwrap())
        }

        /// `u`'s external USDC wallet (the scenario's own record, [`Recorder::wallet`]).
        fn erc20(&mut self, u: Address) -> u64 {
            self.r.wallet(u)
        }

        /// `u`'s spot (deposited, not in the perp wallet) balance.
        fn spot(&mut self, u: Address) -> u64 {
            self.r.view(&getAccountCall { user: u }).usdcBalance.saturating_to()
        }

        fn mark(&mut self, m: u64) -> u64 {
            self.r.view(&getMarkPriceCall { marketId: m })
        }

        fn amount(&mut self, u: Address, m: u64) -> i64 {
            self.r.view(&getPositionCall { user: u, marketId: m }).amount
        }

        fn margin_type(&mut self, u: Address, m: u64) -> u8 {
            self.r.view(&getSymbolConfigCall { user: u, marketId: m }).marginType
        }

        fn open_orders(&mut self, u: Address, m: u64) -> Vec<Id> {
            let o = self.r.view(&getOpenOrdersCall { user: u, marketId: m });
            o.orderIds.iter().map(|id| id.0).collect()
        }

        fn is_open(&mut self, u: Address, m: u64, id: Id) -> bool {
            self.open_orders(u, m).contains(&id)
        }

        /// Size worth about `usd` dollars at the mark.
        fn qty_for(&mut self, k: usize, usd: u64) -> u64 {
            let s = SPECS[k];
            let mark = self.mark(s.id).max(1) as u128;
            let q = usd as u128 * 10u128.pow(s.bd + s.pd) / mark;
            (q as u64).clamp(1, s.max_qty)
        }

        fn rand_qty(&mut self, k: usize, usd: u64) -> u64 {
            let cap = self.qty_for(k, usd);
            1 + self.rng.below(cap)
        }

        // ── the oracle ──

        /// The oracle publishes `index` for market `k` at the block's aligned timestamp. `false`
        /// when that interval has already been published (the chain would ignore it).
        fn tick(&mut self, k: usize, index: u64) -> bool {
            let s = SPECS[k];
            let ts = self.r.h.now - self.r.h.now % 15;
            if ts <= self.last_tick[k] {
                return false;
            }
            let index = index.clamp(1, s.max_price);
            let u = updateIndexPriceCall { marketId: s.id, indexPrice: index, timestamp: ts };
            self.r.ok(ORACLE, &u.abi_encode());
            self.index[k] = index;
            self.last_tick[k] = ts;
            true
        }

        /// One block's oracle round: mostly small moves, sometimes a gap, now and then a
        /// market-wide crash or spike.
        fn oracle_round(&mut self) {
            let wide = self.rng.chance(1, 45);
            let down = self.rng.chance(3, 4);
            for k in self.ks.clone() {
                let cur = self.index[k];
                let (bps, up) = if wide {
                    (800 + self.rng.below(1_900), !down)
                } else if self.rng.chance(1, 2) {
                    let roll = self.rng.below(100);
                    let bps = match roll {
                        0..=59 => 5 + self.rng.below(100),
                        60..=89 => 100 + self.rng.below(300),
                        _ => 400 + self.rng.below(800),
                    };
                    (bps, self.rng.chance(1, 2))
                } else {
                    continue;
                };
                let d = (cur as u128 * bps as u128 / 10_000) as u64;
                let next = if up { cur + d } else { cur.saturating_sub(d) };
                self.tick(k, next);
            }
        }

        // ── the steps ──

        fn step(&mut self) {
            let k = self.rng.pick(&self.ks.clone());
            let m = SPECS[k].id;
            let u = self.rng.pick(&self.traders.clone());
            let mk = self.mark(m);
            match self.rng.below(100) {
                0..=29 => self.taker(u, k, mk),
                30..=41 => self.limit(u, k, mk),
                42..=45 => {
                    // A provider takes whatever rests (the traders' maker fills).
                    let side = self.rng.pick(&[BUY, SELL]);
                    let q = self.rand_qty(k, 60_000);
                    let lp = self.rng.pick(&LPS);
                    let _ = self.place(lp, m, side, 0, q, MKT, GTC, 0);
                }
                46..=49 => self.close(u, k, mk),
                50..=55 => self.cancels(u, m),
                56..=57 => {
                    let lev = 1 + self.rng.below(max_lev(&SPECS[k]));
                    let set = setLeverageCall { marketId: m, leverage: lev };
                    let _ = self.call(u, set.abi_encode());
                }
                58..=63 => self.money(u),
                64..=66 => self.switch_type(u, m),
                67..=69 => self.isolated_margin(u, m),
                70..=75 => self.conditional(u, k, mk),
                76..=78 => self.batch(u),
                79..=80 => {
                    let v = self.rng.pick(&self.traders.clone());
                    let liq = liquidateCall { user: v, marketId: m };
                    let _ = self.r.send(KEEPER, &liq.abi_encode());
                }
                81 => {
                    let drain = drainDeferredWorkCall { marketId: m };
                    let _ = self.r.send(KEEPER, &drain.abi_encode());
                }
                82..=83 => self.fat_finger(u),
                84..=86 => self.family_trade(k, mk),
                87..=94 => self.ladder(k, mk),
                95..=97 => self.pull(m),
                _ => self.cancel_algo(u, m),
            }
        }

        /// A taker order against liquidity a provider rests next to the mark: a market order, an
        /// IOC limit through it, or a FOK (sometimes larger than what rests — refused).
        fn taker(&mut self, u: Address, k: usize, mk: u64) {
            let m = SPECS[k].id;
            let usd = self.rng.pick(&[2_000u64, 10_000, 30_000, 80_000]);
            let qty = self.rand_qty(k, usd);
            let side = self.rng.pick(&[BUY, SELL]);
            let lp = self.rng.pick(&LPS);
            let price = off(k, mk, self.rng.below(50), side == BUY);
            let lq = self.place(lp, m, 1 - side, price, qty, LIMIT, GTC, 0);
            match self.rng.below(10) {
                0..=4 => {
                    let _ = self.place(u, m, side, 0, qty, MKT, GTC, 0);
                }
                5..=7 => {
                    let through = off(k, price, 20, side == BUY);
                    let _ = self.place(u, m, side, through, qty, LIMIT, IOC, 0);
                }
                _ => {
                    let q = if self.rng.chance(1, 4) { qty + 1 + qty / 2 } else { qty };
                    let _ = self.place(u, m, side, price, q, LIMIT, FOK, 0);
                }
            }
            if let Some(id) = lq {
                if self.is_open(lp, m, id) {
                    let c = cancelOrderCall { orderId: id.into(), marketId: m };
                    let _ = self.r.send(lp, &c.abi_encode());
                }
            }
        }

        /// A resting limit away from the mark: GTC, PostOnly or reduce-only.
        fn limit(&mut self, u: Address, k: usize, mk: u64) {
            let m = SPECS[k].id;
            let side = self.rng.pick(&[BUY, SELL]);
            let bps = 10 + self.rng.below(500);
            let price = off(k, mk, bps, side == SELL);
            let qty = self.rand_qty(k, 20_000);
            let (tif, flags) = match self.rng.below(20) {
                0..=11 => (GTC, 0),
                12..=16 => (POST_ONLY, 0),
                _ => (GTC, RO),
            };
            let _ = self.place(u, m, side, price, qty, LIMIT, tif, flags);
        }

        /// A reduce-only close of the whole position: as taker into provider liquidity, or as maker
        /// at the mark taken by a provider.
        fn close(&mut self, u: Address, k: usize, mk: u64) {
            let m = SPECS[k].id;
            let a = self.amount(u, m);
            if a == 0 {
                return;
            }
            let side = if a > 0 { SELL } else { BUY };
            let q = a.unsigned_abs();
            let lp = self.rng.pick(&LPS);
            if self.rng.chance(1, 2) {
                let lq = self.place(lp, m, 1 - side, mk, q, LIMIT, GTC, 0);
                let _ = self.place(u, m, side, 0, q, MKT, GTC, RO);
                if let Some(id) = lq {
                    if self.is_open(lp, m, id) {
                        let c = cancelOrderCall { orderId: id.into(), marketId: m };
                        let _ = self.r.send(lp, &c.abi_encode());
                    }
                }
            } else if self.place(u, m, side, mk, q, LIMIT, GTC, RO).is_some() {
                let _ = self.place(lp, m, 1 - side, 0, q, MKT, GTC, 0);
            }
        }

        /// One of `u`'s orders cancelled, or all of them in one batch.
        fn cancels(&mut self, u: Address, m: u64) {
            let ids = self.open_orders(u, m);
            if ids.is_empty() {
                return;
            }
            if ids.len() > 1 && self.rng.chance(1, 3) {
                let ids = ids.iter().map(|i| (*i).into()).collect();
                let _ = self.call(u, batchCancelOrdersCall { orderIds: ids }.abi_encode());
            } else {
                let id = self.rng.pick(&ids);
                let c = cancelOrderCall { orderId: id.into(), marketId: m };
                let _ = self.call(u, c.abi_encode());
            }
        }

        /// Money out at the withdrawable amount or one unit past it; spot out; money in.
        fn money(&mut self, u: Address) {
            let is_sub = self.master_of(u).is_some();
            match self.rng.below(4) {
                0 => {
                    let x =
                        u64::try_from(self.r.view(&getAccountCall { user: u }).maxWithdrawAmount)
                            .unwrap();
                    let amount = if self.rng.chance(2, 3) { (x / 3).max(1) } else { x + 1 };
                    let _ = self.call(u, transferFromPerpCall { amount }.abi_encode());
                }
                1 if !is_sub => {
                    let spot: u64 = self.spot(u);
                    if spot > 0 {
                        let _ = self.r.try_withdraw(u, spot / 2 + 1);
                    }
                }
                2 if !is_sub => {
                    let held = self.erc20(u);
                    if held > 0 {
                        let amount = held / 4 + 1;
                        let _ = self.r.try_deposit(u, amount);
                        let _ = self.r.send(u, &transferToPerpCall { amount }.abi_encode());
                    }
                }
                _ => {
                    let spot = self.spot(u);
                    let amount = (spot / 2).max(1);
                    let _ = self.call(u, transferToPerpCall { amount }.abi_encode());
                }
            }
        }

        /// A margin-type switch (mixed); in the isolated trace a redundant ISOLATED (refused
        /// `-4046`), which is what a client re-asserting its mode sends.
        fn switch_type(&mut self, u: Address, m: u64) {
            let t = match self.mode {
                Mode::Mixed => {
                    if self.margin_type(u, m) == CROSSED {
                        ISOLATED
                    } else {
                        CROSSED
                    }
                }
                Mode::Isolated => ISOLATED,
            };
            let _ = self.call(u, setMarginTypeCall { marketId: m, marginType: t }.abi_encode());
        }

        /// Isolated margin in or out, on a market where `u` holds an open position (the first one
        /// found from `m` on; ISOLATED or not — a CROSSED one is refused `-4049`).
        fn isolated_margin(&mut self, u: Address, m: u64) {
            let ks = self.ks.clone();
            let start = ks.iter().position(|&k| SPECS[k].id == m).unwrap();
            for i in 0..ks.len() {
                let mm = SPECS[ks[(start + i) % ks.len()]].id;
                if self.amount(u, mm) == 0 {
                    continue;
                }
                let amount = (1 + self.rng.below(500)) * USD;
                let input = if self.rng.chance(1, 2) {
                    addPositionMarginCall { marketId: mm, amount }.abi_encode()
                } else {
                    removePositionMarginCall { marketId: mm, amount: amount / 4 }.abi_encode()
                };
                let _ = self.call(u, input);
                return;
            }
        }

        /// A protective conditional on an open position, with provider liquidity a little through
        /// its trigger for it to fire into.
        fn conditional(&mut self, u: Address, k: usize, mk: u64) {
            let m = SPECS[k].id;
            let a = self.amount(u, m);
            if a == 0 {
                return;
            }
            let side = if a > 0 { SELL } else { BUY };
            let q = a.unsigned_abs();
            let bps = 50 + self.rng.below(600);
            // A stop sits on the losing side of the mark, a take-profit on the winning side.
            let stop_trigger = off(k, mk, bps, a < 0);
            let tp_trigger = off(k, mk, bps, a > 0);
            let (input, trigger) = match self.rng.below(5) {
                0 => (algo(m, side, 1, stop_trigger, 0, 0, CLOSE_POSITION), stop_trigger),
                1 => {
                    let part = 1 + self.rng.below(q);
                    (algo(m, side, 1, stop_trigger, 0, part, RO), stop_trigger)
                }
                2 => (algo(m, side, 3, tp_trigger, 0, 0, CLOSE_POSITION), tp_trigger),
                _ => {
                    let cb = 10 * (1 + self.rng.below(50));
                    (algo(m, side, 4, 0, cb, q, RO), stop_trigger)
                }
            };
            if self.call(u, input).is_ok() {
                let price = off(k, trigger, 150, side == BUY);
                let lp = self.rng.pick(&LPS);
                let _ = self.place(lp, m, 1 - side, price, q, LIMIT, GTC, 0);
            }
        }

        fn cancel_algo(&mut self, u: Address, m: u64) {
            let ids = self.r.view(&getOpenAlgoOrdersCall { user: u, marketId: m });
            if let Some(id) = ids.first() {
                let c = I::cancelAlgoOrderCall { algoId: *id, marketId: m };
                let _ = self.call(u, c.abi_encode());
            }
        }

        /// A batch of one to four placements over random markets.
        fn batch(&mut self, u: Address) {
            let mut items = Vec::new();
            for _ in 0..1 + self.rng.below(4) {
                let k = self.rng.pick(&self.ks.clone());
                let m = SPECS[k].id;
                let mk = self.mark(m);
                let side = self.rng.pick(&[BUY, SELL]);
                let q = self.rand_qty(k, 10_000);
                match self.rng.below(3) {
                    0 => {
                        let lp = self.rng.pick(&LPS);
                        let _ = self.place(lp, m, 1 - side, mk, q, LIMIT, GTC, 0);
                        items.push(item(m, side, 0, q, MKT, GTC, 0));
                    }
                    1 => {
                        let p = off(k, mk, 20 + self.rng.below(300), side == SELL);
                        items.push(item(m, side, p, q, LIMIT, POST_ONLY, 0));
                    }
                    _ => {
                        let p = off(k, mk, 20 + self.rng.below(300), side == SELL);
                        items.push(item(m, side, p, q, LIMIT, GTC, 0));
                    }
                }
            }
            let _ = self.call(u, batchPlaceOrdersCall { orders: items }.abi_encode());
        }

        /// A position closed as maker far through the mark (a fat finger): the realised loss can
        /// leave the wallet negative (CROSSED) or the silo short (ISOLATED).
        fn fat_finger(&mut self, u: Address) {
            for s in self.ks.clone().into_iter().map(|k| SPECS[k]) {
                let a = self.amount(u, s.id);
                if a == 0 {
                    continue;
                }
                let mk = self.mark(s.id);
                let k = SPECS.iter().position(|x| x.id == s.id).unwrap();
                // Clipped, not re-drawn, so the RNG stream and every later step stay the same:
                // beyond 50% off the mark (v44 V2a's widest band) the reduce-only close would be
                // refused as a too-good best.
                let bps = (1_500 + self.rng.below(4_000)).min(4_900);
                let side = if a > 0 { SELL } else { BUY };
                let price = off(k, mk, bps, a < 0);
                for id in self.open_orders(u, s.id) {
                    let c = cancelOrderCall { orderId: id.into(), marketId: s.id };
                    let _ = self.call(u, c.abi_encode());
                }
                let q = a.unsigned_abs();
                if self.place(u, s.id, side, price, q, LIMIT, GTC, RO).is_some() {
                    let lp = self.rng.pick(&LPS);
                    let _ = self.place(lp, s.id, 1 - side, 0, q, MKT, GTC, 0);
                }
                return;
            }
        }

        /// A master and its sub trade with each other, after an internal transfer.
        fn family_trade(&mut self, k: usize, mk: u64) {
            let m = SPECS[k].id;
            let (master, sub) = self.rng.pick(&self.subs.clone());
            let amount = (1 + self.rng.below(3_000)) * USD;
            let (to, from) = if self.rng.chance(1, 2) { (sub, master) } else { (master, sub) };
            let t =
                internalTransferCall { to, fromWallet: PERP_WALLET, toWallet: PERP_WALLET, amount };
            let _ = self.call(from, t.abi_encode());
            let q = self.rand_qty(k, 5_000);
            let side = self.rng.pick(&[BUY, SELL]);
            if let Some(id) = self.place(master, m, side, mk, q, LIMIT, GTC, 0) {
                let _ = self.place(sub, m, 1 - side, 0, q, MKT, GTC, 0);
                if self.is_open(master, m, id) {
                    let c = cancelOrderCall { orderId: id.into(), marketId: m };
                    let _ = self.r.send(master, &c.abi_encode());
                }
            }
        }

        /// LP1 replaces its standing ladder on one market: two levels a side.
        fn ladder(&mut self, k: usize, mk: u64) {
            let m = SPECS[k].id;
            self.pull(m);
            let mut items = Vec::new();
            for (i, bps) in [(0u64, 20 + self.rng.below(40)), (1, 80 + self.rng.below(120))] {
                let q = self.rand_qty(k, 40_000 + 40_000 * i);
                items.push(item(m, BUY, off(k, mk, bps, false), q, LIMIT, GTC, 0));
                let q = self.rand_qty(k, 40_000 + 40_000 * i);
                items.push(item(m, SELL, off(k, mk, bps, true), q, LIMIT, GTC, 0));
            }
            let _ = self.r.send(LP1, &batchPlaceOrdersCall { orders: items }.abi_encode());
        }

        /// LP1 pulls every quote it has on one market.
        fn pull(&mut self, m: u64) {
            let ids = self.open_orders(LP1, m);
            if !ids.is_empty() {
                let ids = ids.iter().map(|i| (*i).into()).collect();
                let _ = self.r.send(LP1, &batchCancelOrdersCall { orderIds: ids }.abi_encode());
            }
        }

        // ── the scenes ──

        /// Starts a block late enough that every market can tick again.
        fn fresh_block(&mut self) {
            let t = self.r.h.now - self.r.h.now % 15 + 15 + self.rng.below(5);
            self.r.next_block(t);
        }

        fn available(&mut self, u: Address) -> u64 {
            u64::try_from(self.r.view(&getAccountCall { user: u }).availableBalance.max(0))
                .unwrap()
        }

        /// `who` opens `side` worth `usd` dollars on market `k` against a provider's quote at the
        /// mark.
        fn open(&mut self, who: Address, k: usize, side: u8, usd: u64, lp: Address) -> u64 {
            let m = SPECS[k].id;
            let mk = self.mark(m);
            let q = self.qty_for(k, usd);
            self.place(lp, m, 1 - side, mk, q, LIMIT, GTC, 0).expect("the provider quotes");
            let input = order(m, side, 0, q, MKT, GTC, 0);
            self.call(who, input).unwrap_or_else(|e| panic!("{who} open on {m}: {e}"));
            q
        }

        /// The fat finger (books still empty): X3 buys about 2.5x its wallet on the last market in
        /// play (the SOL-shaped one when all three are), then closes it as maker 45 % under the
        /// mark. CROSSED (mixed): the realised loss
        /// leaves the wallet negative with no position left, and the insurance fund clears it at
        /// the end of the provider's call (Q8, reason 7). ISOLATED: the loss runs past the silo
        /// into bad debt.
        fn scene_fat_finger(&mut self) {
            let k = *self.ks.last().unwrap();
            let m = SPECS[k].id;
            self.fresh_block();
            let usd = (self.available(X3) / USD * 5 / 2).min(first_tier_cap(&SPECS[k]));
            let q = self.open(X3, k, BUY, usd, LP1);
            self.r.next_block(self.r.h.now + 3);
            let mk = self.mark(m);
            let price = off(k, mk, 4_500, false);
            self.place(X3, m, SELL, price, q, LIMIT, GTC, RO).expect("the close rests");
            self.place(LP2, m, BUY, 0, q, MKT, GTC, 0).expect("the provider takes it");
        }

        /// A crash on the BTC-shaped market: X1 (CROSSED in the mixed trace) long about 11x its
        /// available balance at 20x (inside the first tier), with a second leg and resting orders
        /// on the ETH-shaped market when it is in play; X4 (ISOLATED) long the same way, its silo
        /// topped up and half of that taken back. The provider bids 4 % and 6 % under the mark;
        /// the index drops 7 %. X1's liquidation cancels every order it has, X4's silo is
        /// liquidated.
        fn scene_crash(&mut self) {
            let (k, k2) = (self.ks[0], self.ks[1 % self.ks.len()]);
            let (m, m2) = (SPECS[k].id, SPECS[k2].id);
            self.fresh_block();
            let x1 = self.available(X1) / USD;
            if k2 != k {
                self.open(X1, k2, BUY, x1 / 5, LP1);
            }
            let q = self.open(X1, k, BUY, (x1 * 11).min(45_000), LP1);
            let x4 = self.available(X4) / USD;
            let q4 = self.open(X4, k, BUY, (x4 * 11).min(45_000), LP2);
            // X4 tops its silo up and takes half of it back out.
            let add = addPositionMarginCall { marketId: m, amount: 100 * USD };
            self.r.ok(X4, &add.abi_encode());
            let remove = removePositionMarginCall { marketId: m, amount: 50 * USD };
            self.r.ok(X4, &remove.abi_encode());
            let mk = self.mark(m);
            let mk2 = self.mark(m2);
            let _ = self.place(X1, m, BUY, off(k, mk, 1_500, false), 1, LIMIT, GTC, 0);
            if k2 != k {
                let _ = self.place(X1, m2, BUY, off(k2, mk2, 800, false), 1, LIMIT, GTC, 0);
            }
            for bps in [400, 600] {
                let price = off(k, mk, bps, false);
                let _ = self.place(LP1, m, BUY, price, (q + q4) / 4, LIMIT, GTC, 0);
            }
            self.fresh_block();
            let next = self.index[k] - self.index[k] * 7 / 100;
            assert!(self.tick(k, next), "the crash tick");
        }

        /// A spike on the last market in play (the SOL-shaped one at 3x when all three are) against
        /// X2, short about 2.7x its wallet (inside the first tier), after the provider pulled its
        /// quotes: the account is bankrupt, the book has little for the close, and the rest is
        /// ADL-ed against the longs in profit.
        fn scene_spike(&mut self) {
            let k = *self.ks.last().unwrap();
            let m = SPECS[k].id;
            self.fresh_block();
            let usd = (self.available(X2) / USD * 27 / 10).min(first_tier_cap(&SPECS[k]));
            self.open(X2, k, SELL, usd, LP2);
            self.pull(m);
            self.fresh_block();
            let next = self.index[k] + self.index[k] * 45 / 100;
            assert!(self.tick(k, next), "the spike tick");
        }

        /// The clock jumps past the next funding boundary and the oracle catches every market up;
        /// a trader takes some money out to its spot balance and off the venue.
        fn funding_jump(&mut self) {
            let t = (self.r.h.now / 3_600 + 1) * 3_600 + 5 + self.rng.below(40);
            self.r.next_block(t);
            for k in self.ks.clone() {
                let cur = self.index[k];
                let d = cur * self.rng.below(60) / 10_000;
                let next = if self.rng.chance(1, 2) { cur + d } else { cur - d };
                assert!(self.tick(k, next), "the catch-up tick");
            }
            let u = trader(1 + self.rng.below(6) as u8);
            let x =
                u64::try_from(self.r.view(&getAccountCall { user: u }).maxWithdrawAmount).unwrap();
            if x > 0 {
                let amount = (x / 4).max(1);
                self.r.ok(u, &transferFromPerpCall { amount }.abi_encode());
                self.r.withdraw(u, amount);
            }
        }

        /// The trace: the fat-finger scene on the empty books, then blocks of random steps until
        /// `target` calls, with the funding jumps at a third and two thirds, the crash at 40 % and
        /// the spike at 60 %, checkpointed at each quarter.
        pub(super) fn run(&mut self, target: usize) {
            let start = self.r.calls.len();
            self.scene_fat_finger();
            let mut next_cp = 1;
            let mut fired = [false; 4];
            while self.r.calls.len() < target {
                let done = (self.r.calls.len() - start) * 100 / (target - start);
                if done >= 33 && !fired[0] {
                    fired[0] = true;
                    self.funding_jump();
                } else if done >= 40 && !fired[1] {
                    fired[1] = true;
                    self.scene_crash();
                } else if done >= 60 && !fired[2] {
                    fired[2] = true;
                    self.scene_spike();
                } else if done >= 66 && !fired[3] {
                    fired[3] = true;
                    self.funding_jump();
                } else {
                    let dt = if self.rng.chance(1, 30) {
                        600 + self.rng.below(1_200)
                    } else {
                        2 + self.rng.below(4)
                    };
                    let t = self.r.h.now + dt;
                    self.r.next_block(t);
                    self.oracle_round();
                }
                for _ in 0..1 + self.rng.below(4) {
                    self.step();
                }
                let done = self.r.calls.len() - start;
                if next_cp < 4 && done * 4 >= (target - start) * next_cp {
                    let at = self.r.h.now;
                    self.r.checkpoint(&format!("trace {next_cp}/4 (t={at})"));
                    next_cp += 1;
                }
            }
            self.r.checkpoint("end");
        }
    }
}

/// `AccountBalanceChanged` rows of `user` with `reason`, as `totalCrossWalletBalance`s.
fn balance_rows(r: &Recorder, user: Address, reason: u8) -> Vec<i128> {
    let mut out = Vec::new();
    for c in &r.calls {
        for (_, l) in &c.logs {
            let t = l.data.topics();
            if t[0] == I::AccountBalanceChanged::SIGNATURE_HASH {
                let e = I::AccountBalanceChanged::decode_raw_log(t, &l.data.data).unwrap();
                if e.user == user && e.reason == reason {
                    out.push(e.totalCrossWalletBalance);
                }
            }
        }
    }
    out
}

/// What every random fixture must contain, whatever the mode.
fn assert_common_coverage(r: &Recorder, scenario: &str) {
    for key in [
        "Trade",
        "OrderRested",
        "OrderExpired",
        "OrderCancelled.reason=0",
        "OrderCancelled.reason=3",
        "Adl",
        "InsuranceFundChanged",
        "FundingRateComputed",
        "FundingSettled.amount!=0",
        "AlgoOrderPlaced",
        "AlgoOrderTriggered",
        "AlgoOrderActivated",
        "PositionMarginAdjusted",
        "SubAccountCreated",
        "InternalTransfer",
        "Deposit",
        "Withdraw",
        "TransferFromPerp",
        "Liquidation.marginType=1",
    ] {
        if count(r, key) == 0 {
            let (by_name, detail) = event_counts(&r.calls);
            panic!("{scenario}: no {key}\n  events {by_name:?}\n  detail {detail:?}");
        }
    }
    // At least two K9 maker rejects (a maker fill refused as opening into insolvency, the order
    // dropped with reason 2): perpdex-perf predicts each one and floors them at two per trace.
    let k9 = count(r, "OrderCancelled.reason=2");
    assert!(k9 >= 2, "{scenario}: {k9} K9 maker rejects (OrderCancelled reason 2), fewer than 2");
}

fn random_fixture(mode: random_trace::Mode, ks: &[usize], seed: u64, target: usize) -> Recorder {
    let mut g = random_trace::Gen::new(seed, mode, ks);
    g.run(target);
    g.r
}

/// Nothing CROSSED ever moves: the shape of the harness's `MARGIN_MODE=isolated` runs.
fn assert_isolated_only(r: &Recorder, scenario: &str) {
    for key in [
        "CrossLiquidationStarted",
        "CrossLiquidationEnded",
        "Liquidation.marginType=0",
        "PositionChanged.marginType=0",
        "MarginTypeChanged.marginType=0",
    ] {
        assert_eq!(count(r, key), 0, "{scenario}: {key}");
    }
}

const ROUTES: &str = "Random blocks of market / IOC / FOK / limit / PostOnly / reduce-only \
     orders, batches, cancels (single and batch), leverage, money in and out, isolated margin in \
     and out, stop / take-profit / closePosition / trailing conditionals, keeper liquidate() and \
     drainDeferredWork, provider ladders and pulls, master / sub trades, oracle moves with gaps, \
     market-wide crashes and clock jumps.";

#[test]
#[ignore = "fixture exporter — PERP_FIXTURE_OUT=<dir> cargo test -p perp-engine --lib \
            fixture_export -- --ignored"]
pub(super) fn fixture_export_mixed_random() {
    // Re-seeded for v44 V1 (was `0x0c20_55ed_2026_1026`): with the window basis bounded to ±3% of
    // the index the mark no longer follows a far book, every later random decision moves, and the
    // old seed placed no trailing stop (no `AlgoOrderActivated`). `…_2026_1214` reached every key
    // below but refused no maker (K9, `OrderCancelled` reason 2), so perpdex-perf's K9 floor went
    // blind on this trace; it is now a common floor (`assert_common_coverage`), and this is the
    // first seed from `…_2026_1215` up that reaches all of them (three K9 rejects).
    const SEED: u64 = 0x0c20_55ed_2026_1215;
    let r = random_fixture(random_trace::Mode::Mixed, &[0, 1, 2], SEED, 650);
    assert_common_coverage(&r, "mixed_random");
    for key in [
        "CrossLiquidationStarted",
        "Liquidation.marginType=0",
        "PositionChanged.marginType=0",
        "PositionChanged.marginType=1",
        "MarginTypeChanged.marginType=0",
        "MarginTypeChanged.marginType=1",
    ] {
        assert!(count(&r, key) > 0, "mixed_random: no {key}");
    }
    let q8 = balance_rows(&r, random_trace::X3, 7);
    assert_eq!(q8, vec![0], "mixed_random: X3's negative wallet cleared to 0 (Q8)");
    let description = format!(
        "Seeded random trace, MIXED margin types. Three markets shaped like the devnet's BTC / \
         ETH / SOL, all on 3 / 2 decimals: id 2 (20x / 10x / 5x tiers, the testnet clearance fee \
         5000 bps of what the close left, hourly funding), id 4 (10x, a 10% price band, the same \
         5000 bps fee, hourly negative-rate funding), id 6 (3x, no funding, no fee). Two \
         liquidity providers (LP1 ISOLATED, LP2 CROSSED), six \
         traders CROSSED by default with a third of their markets ISOLATED and switching both \
         ways, two sub-accounts trading through asSubAccount, maker-rebate and positive maker \
         rates. {ROUTES} Scenes: X3's fat-finger close leaves its CROSSED wallet negative with \
         no position and the insurance fund clears it (Q8, reason 7); funding epochs rolled at \
         1/3 and 2/3; a crash liquidates X1 (CROSSED: the episode, cancel-all across markets) \
         and X4 (ISOLATED) in one sweep; a spike makes X2 (CROSSED) bankrupt, ADL-ed."
    );
    emit(&r, "mixed_random", &description, Some(SEED));
}

#[test]
#[ignore = "fixture exporter — PERP_FIXTURE_OUT=<dir> cargo test -p perp-engine --lib \
            fixture_export -- --ignored"]
pub(super) fn fixture_export_isolated_random() {
    const SEED: u64 = 0x0150_1a7e_2026_1026;
    let r = random_fixture(random_trace::Mode::Isolated, &[0, 1, 2], SEED, 650);
    assert_common_coverage(&r, "isolated_random");
    assert_isolated_only(&r, "isolated_random");
    let description = format!(
        "The mixed_random generator and markets with every trading actor (both providers, the \
         six traders, the two sub-accounts, the scene accounts) setMarginType(ISOLATED) on every \
         market before it trades, as the harness's MARGIN_MODE=isolated provisioning does; the \
         margin-type step re-sends ISOLATED (refused -4046). Admin, oracle and keeper never trade \
         and keep the default. {ROUTES} Scenes: X3's fat-finger close runs past its silo into \
         bad debt; funding epochs rolled at 1/3 and 2/3; a crash liquidates X1 and X4 \
         (cancel-all); a spike liquidates X2 with ADL. No CROSSED position ever moves."
    );
    emit(&r, "isolated_random", &description, Some(SEED));
}

/// (d) on market 2 alone — what the harness's single-market runs (`MARKET_ID` = 2) look like.
#[test]
#[ignore = "fixture exporter — PERP_FIXTURE_OUT=<dir> cargo test -p perp-engine --lib \
            fixture_export -- --ignored"]
pub(super) fn fixture_export_isolated_random_m2() {
    const SEED: u64 = 0x0150_1a7e_0002_1026;
    let r = random_fixture(random_trace::Mode::Isolated, &[0], SEED, 650);
    assert_common_coverage(&r, "isolated_random_m2");
    assert_isolated_only(&r, "isolated_random_m2");
    let description = format!(
        "isolated_random on ONE market, id 2 (the BTC-shaped one: 3 / 2 decimals, 20x / 10x / 5x \
         tiers, the testnet 5000 bps clearance fee, hourly funding), which is what the harness's \
         single-market runs (MARKET_ID = 2) model end to end. Every trading actor ISOLATED. \
         {ROUTES} Scenes, \
         all on market 2: X3's fat-finger close into bad debt, funding epochs at 1/3 and 2/3, a \
         crash liquidating X1 and X4, a spike liquidating X2 with ADL."
    );
    emit(&r, "isolated_random_m2", &description, Some(SEED));
}

// ── (e) cross scenes: the shapes a random trace reaches rarely or never ────────────────────────

/// Deterministic scenes the harness review asked for, each one a shape a random trace reaches by
/// luck or not at all:
///
/// * an owner's cancel of an order that is not first in its queue: a checkpoint's `getBookLevel`
///   no longer lists it, and its `getOrder` reverts;
/// * a CROSSED loser ADL-ed at its bankruptcy price against a CROSSED winner that is already under
///   water (fallback tier: the fund covers its fill down to its `E`), in the same call as the
///   loser's capped clearance fee and the winner's negative-wallet clearance (Q8) — once with the
///   loser's address below the winner's and once above, since the end-of-call drain publishes
///   their reason-7 rows in address order;
/// * a CROSSED maker refused on a wallet the fund has cleared to 0 (no cash at hand), and a maker
///   refused because the fill would carry its leverage past its tier (both reason 2).
mod cross_scenes {
    use super::*;

    const ADMIN: Address = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    const ORACLE: Address = address!("0000000000000000000000000000000000000c1e");
    /// Deep liquidity, ISOLATED on every market.
    const LP: Address = address!("7777777777777777777777777777777777777777");
    /// The first ADL scene: the loser's address is BELOW the winner's.
    const L1: Address = address!("1111111111111111111111111111111111111111");
    const W1: Address = address!("2222222222222222222222222222222222222222");
    /// The second: the winner's address is below the loser's.
    const W2: Address = address!("5555555555555555555555555555555555555555");
    const L2: Address = address!("6666666666666666666666666666666666666666");
    /// The maker refused with no cash, and the maker refused at its tier.
    const C: Address = address!("3333333333333333333333333333333333333333");
    const D: Address = address!("4444444444444444444444444444444444444444");
    const TRADERS: [Address; 6] = [L1, W1, W2, L2, C, D];
    /// The two ADL markets: a 20% band, one 20x tier.
    const M20: u64 = 20;
    const M23: u64 = 23;
    /// The widest band (±50%, v44 V2a), one 20x tier: the winners' second legs, the cash-less
    /// maker, the cancelled id.
    const M21: u64 = 21;
    /// The widest band, 20x below $5k and 5x above: the tier refusal.
    const M22: u64 = 22;
    const MARKETS: [u64; 4] = [M20, M21, M22, M23];
    const USD: u64 = 1_000_000;
    const BUY: u8 = 0;
    const SELL: u8 = 1;
    const GTC: u8 = 0;
    const RO: u8 = 0b01;
    const ISOLATED: u8 = 1;
    const T0: u64 = 1_800;

    /// Every market prices in cents (`priceDecimals` 2) and trades whole units.
    const fn px(dollars: u64) -> u64 {
        dollars * 100
    }

    fn limit(m: u64, side: u8, price: u64, qty: u64, flags: u8) -> Vec<u8> {
        let c = placeOrderCall {
            marketId: m,
            side,
            price,
            quantity: qty,
            orderType: 0,
            tif: GTC,
            clientOrderId: FixedBytes::default(),
            flags,
        };
        c.abi_encode()
    }

    fn market(m: u64, side: u8, qty: u64) -> Vec<u8> {
        let c = placeOrderCall {
            marketId: m,
            side,
            price: 0,
            quantity: qty,
            orderType: 1,
            tif: GTC,
            clientOrderId: FixedBytes::default(),
            flags: 0,
        };
        c.abi_encode()
    }

    fn tick(r: &mut Recorder, m: u64, dollars: u64) {
        let ts = r.h.now - r.h.now % 15;
        let u = updateIndexPriceCall { marketId: m, indexPrice: px(dollars), timestamp: ts };
        r.ok(ORACLE, &u.abi_encode());
    }

    fn last_id(r: &Recorder) -> Id {
        r.last_ret[..32].try_into().unwrap()
    }

    /// A trader's perp wallet: $1,000, and $1,200 for the two under-water winners, whose M21 loss
    /// (76 units, so the sale stays inside the ±50% band) needs $380 of IM next to their $750 leg.
    fn wallet(u: Address) -> u64 {
        if u == W1 || u == W2 { 1_200 * USD } else { 1_000 * USD }
    }

    /// The ADL scene on `m`: `loser` short 150 at $100 against `winner`'s long; `winner` (with
    /// $1,200 in its wallet) then loses $3,800 on a reduce-only fat-finger of a second long (M21:
    /// 76 bought at $100, sold back at $50 — M21's lower band edge, v44 V2a), which leaves it at
    /// `E = −$2,600`. A spike to $116 takes the loser to `E = −$1,400` and the winner up to
    /// `−$200`: the sweep closes the loser at its MM-share bankruptcy price ($106.66 — inside the
    /// 20% band, so not clamped; no book), ADL-ing the winner — fallback tier, under water — whose
    /// fill the fund covers back up to `−$200`; the loser's clearance fee is half its last dollar of
    /// equity (O17 at the testnet 5000 bps) — the bankruptcy price's rounding dust (a short rounds
    /// DOWN: 150 × $106.66 = $15,999 against a $16,000 target), which a bankrupt account pays —
    /// and the winner, flat with a negative wallet, is cleared by the fund at the end of the call.
    fn adl_scene(r: &mut Recorder, m: u64, loser: Address, winner: Address, t: u64) {
        r.next_block(t);
        // The loser rests first, so it is ahead of the winner in the market's registry.
        r.ok(loser, &limit(m, SELL, px(100), 150, 0));
        r.ok(winner, &market(m, BUY, 150));
        r.ok(LP, &limit(M21, SELL, px(100), 76, 0));
        r.ok(winner, &market(M21, BUY, 76));
        r.next_block(t + 3);
        r.ok(winner, &limit(M21, SELL, px(50), 76, RO));
        r.ok(LP, &market(M21, BUY, 76));
        let e = r.view(&getAccountCall { user: winner }).crossMarginBalance;
        assert_eq!(e, -2_600 * i128::from(USD), "the winner is under water before the spike");
        r.next_block(t + 15);
        tick(r, m, 116);
        let w = r.view(&getAccountCall { user: winner });
        assert_eq!((w.totalCrossWalletBalance, w.positions.len()), (0, 0), "Q8 cleared the winner");
        assert_eq!(r.view(&getPositionCall { user: loser, marketId: m }).amount, 0);
    }

    pub(super) fn scenario() -> Recorder {
        let mut rec = Recorder::new(T0, 1);
        let r = &mut rec;
        for (u, label) in [
            (ADMIN, "admin"),
            (ORACLE, "oracle"),
            (LP, "lp"),
            (L1, "l1_loser"),
            (W1, "w1_underwater_winner"),
            (W2, "w2_underwater_winner"),
            (L2, "l2_loser"),
            (C, "c_cashless_maker"),
            (D, "d_tier_capped_maker"),
        ] {
            r.actor(u, label);
        }
        r.markets = MARKETS.to_vec();
        r.mint(ADMIN, 2_000_000 * USD);
        r.mint(LP, 10_000_000 * USD);
        for u in TRADERS {
            r.mint(u, wallet(u));
        }
        r.ok(ADMIN, &initAdminCall { admin: ADMIN }.abi_encode());
        r.init_vault(ADMIN);
        r.ok(ADMIN, &setOracleAddressCall { oracle: ORACLE }.abi_encode());
        for m in MARKETS {
            let band = if m == M20 || m == M23 { 2_000 } else { crate::math::MAX_PRICE_BAND_BPS };
            let add = addMarketCall {
                marketId: m,
                baseDecimals: 0,
                priceDecimals: 2,
                tickSize: 1,
                stepSize: 1,
                minQuantity: 1,
                maxQuantity: 1_000_000,
                maxPrice: 100_000_000,
                priceUpdateInterval: 15,
                fundingInterval: 0,
                interestRate: 0,
                liquidationFeeRateBps: 5_000,
                initialMarkPrice: px(100),
                priceBandBps: band,
            };
            r.ok(ADMIN, &add.abi_encode());
            let (lower_bounds, max_leverages) =
                if m == M22 { (vec![0, 5_000 * USD], vec![20, 5]) } else { (vec![0], vec![20]) };
            let tiers = setMarginTiersCall {
                marketId: m,
                maintMarginRatesPpm: vec![0; lower_bounds.len()],
                lowerBounds: lower_bounds,
                maxLeverages: max_leverages,
                notionalCap: 0,
            };
            r.ok(ADMIN, &tiers.abi_encode());
        }
        r.deposit(ADMIN, 1_000_000 * USD);
        r.ok(ADMIN, &transferToPerpCall { amount: 500_000 * USD }.abi_encode());
        r.ok(ADMIN, &depositInsuranceFundCall { amount: 100_000 * USD }.abi_encode());
        r.deposit(LP, 5_000_000 * USD);
        r.ok(LP, &transferToPerpCall { amount: 5_000_000 * USD }.abi_encode());
        for u in TRADERS {
            r.deposit(u, wallet(u));
            r.ok(u, &transferToPerpCall { amount: wallet(u) }.abi_encode());
        }
        // v46 C: every market's first push, at its $100 initial mark (no book, no trade: the mark
        // stays $100), so its price is fresh for the scenes below (Q44).
        for m in MARKETS {
            tick(r, m, 100);
        }
        for m in MARKETS {
            r.ok(LP, &setMarginTypeCall { marketId: m, marginType: ISOLATED }.abi_encode());
            for u in TRADERS {
                r.ok(u, &setLeverageCall { marketId: m, leverage: 20 }.abi_encode());
            }
        }
        r.checkpoint("setup: roles, markets, money in, every trader CROSSED at 20x");

        // ── The second of two orders at one price, cancelled by its owner: its id leaves the
        //    level's FIFO with it ──
        r.next_block(T0 + 3);
        r.ok(LP, &limit(M21, SELL, px(500), 1, 0));
        let first = last_id(r);
        r.ok(LP, &limit(M21, SELL, px(500), 1, 0));
        let second = last_id(r);
        r.ok(LP, &cancelOrderCall { orderId: second.into(), marketId: M21 }.abi_encode());
        let level = r.view(&getBookLevelCall { marketId: M21, side: SELL, price: px(500) });
        let ids: Vec<Id> = level.iter().map(|x| x.0).collect();
        assert_eq!(ids, vec![first], "the cancelled id leaves the FIFO");
        let get = getOrderCall { orderId: second.into(), marketId: M21 }.abi_encode();
        let (reverted, _) = r.probe(|h| static_call(h, &get));
        assert!(reverted, "getOrder of the cancelled id reverts");
        r.checkpoint("one order in the M21 ask level at $500, a second one cancelled");

        adl_scene(r, M20, L1, W1, T0 + 15);
        r.checkpoint("ADL of L1 against the under-water W1 (loser's address below)");
        adl_scene(r, M23, L2, W2, T0 + 45);
        r.checkpoint("ADL of L2 against the under-water W2 (winner's address below)");

        // ── A CROSSED maker whose wallet the fund cleared: its opening bid is refused (2) ──
        // (v46 C: M21 and M22 were last pushed at T0; this scene and the next stay within 75 s.)
        r.next_block(T0 + 66);
        r.ok(C, &limit(M21, BUY, px(90), 10, 0));
        r.ok(LP, &limit(M22, SELL, px(100), 40, 0));
        r.ok(C, &market(M22, BUY, 40));
        // Sold back at $50, M22's lower band edge: −$1,000, which the fund clears.
        r.ok(C, &limit(M22, SELL, px(50), 40, RO));
        r.ok(LP, &market(M22, BUY, 40));
        let c = r.view(&getAccountCall { user: C });
        assert_eq!(c.totalCrossWalletBalance, 0, "Q8 cleared C (its bid holds no position)");
        // The walk reaches C's bid, refuses it, finds nothing else and expires the remainder.
        r.ok(LP, &market(M21, SELL, 10));
        assert_eq!(r.view(&getPositionCall { user: C, marketId: M21 }).amount, 0);

        // ── A maker whose fill would carry its leverage past its tier: refused (2) ──
        r.next_block(T0 + 72);
        r.ok(D, &limit(M22, BUY, px(100), 80, 0));
        r.ok(LP, &market(M22, SELL, 80));
        let d = r.view(&getPositionCall { user: D, marketId: M22 });
        assert_eq!(d.amount, 0, "D's bid was refused, not filled");
        r.checkpoint("end");
        rec
    }
}

#[test]
#[ignore = "fixture exporter — PERP_FIXTURE_OUT=<dir> cargo test -p perp-engine --lib \
            fixture_export -- --ignored"]
pub(super) fn fixture_export_cross_scenes() {
    let r = cross_scenes::scenario();
    for (key, at_least) in [
        ("CrossLiquidationStarted", 2),
        ("Adl", 2),
        ("OrderCancelled.reason=2", 2),
        ("AccountBalanceChanged.reason=7", 6),
    ] {
        assert!(count(&r, key) >= at_least, "cross_scenes: {key} < {at_least}");
    }
    emit(
        &r,
        "cross_scenes",
        "Deterministic scenes on four markets (ids 20-23, 0 / 2 decimals, $100 marks): an \
         owner's cancel of the second order at a price, whose id leaves the level's FIFO, under \
         a checkpoint; twice, a CROSSED loser ADL-ed at its band-clamped bankruptcy price against \
         an under-water CROSSED winner (fallback tier, the fund covering the fill), with the \
         loser's clearance fee half its last dollar and the winner's negative wallet \
         cleared (Q8) in the same call - first with the loser's address below the winner's, \
         then above; a CROSSED maker refused on the wallet the fund cleared to 0; a maker \
         refused at its leverage tier.",
        None,
    );
}

// ── (f) cross episodes: stale legs, the flag, and the close order ──────────────────────────────

/// The account-level episode's own decisions, each in a call of its own:
///
/// * F (CROSSED on M24 and M25) is caught by a crash on M24 while M25's mark is stale (no tick for
///   longer than three oracle intervals, Q10): the episode closes M24 and leaves M25 alone, so the
///   flag stays. F's opening order is refused (-2023); its reduce-only one on M25 rests, a provider
///   takes it (R1: a flagged maker's reduce-only order fills), and with no cross position left the
///   flag ends at the end of that call.
/// * H (CROSSED on M24, ISOLATED on M26) is caught by the same crash and recovers in one step;
///   later its ISOLATED M26 position is liquidated next to its cross wallet.
/// * E (CROSSED on M27, M28 and M29, each fresh) is made bankrupt by a crash on M27: the episode
///   closes ALL three in one call, in its documented order — the trigger market first, then by
///   maintenance margin DESCENDING (M29 before M28, against market-id order).
mod cross_episodes {
    use super::*;

    const ADMIN: Address = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    const ORACLE: Address = address!("0000000000000000000000000000000000000c1e");
    /// Deep liquidity, ISOLATED on every market.
    const LP: Address = address!("7777777777777777777777777777777777777777");
    const F: Address = address!("1111111111111111111111111111111111111111");
    const G: Address = address!("2222222222222222222222222222222222222222");
    const H: Address = address!("3333333333333333333333333333333333333333");
    const E: Address = address!("4444444444444444444444444444444444444444");
    const TRADERS: [Address; 4] = [F, G, H, E];
    /// Hourly-ish funding (every 60 s, 300 ppm) so the episode's funding settles move money.
    const M24: u64 = 24;
    const M25: u64 = 25;
    const M26: u64 = 26;
    /// No funding: the close-order scene.
    const M27: u64 = 27;
    const M28: u64 = 28;
    const M29: u64 = 29;
    const MARKETS: [u64; 6] = [M24, M25, M26, M27, M28, M29];
    const USD: u64 = 1_000_000;
    const BUY: u8 = 0;
    const SELL: u8 = 1;
    const GTC: u8 = 0;
    const RO: u8 = 0b01;
    const ISOLATED: u8 = 1;
    const T0: u64 = 3_600;

    /// Every market prices in cents (`priceDecimals` 2) and trades whole units.
    const fn px(dollars: u64) -> u64 {
        dollars * 100
    }

    fn limit(m: u64, side: u8, price: u64, qty: u64, flags: u8) -> Vec<u8> {
        let c = placeOrderCall {
            marketId: m,
            side,
            price,
            quantity: qty,
            orderType: 0,
            tif: GTC,
            clientOrderId: FixedBytes::default(),
            flags,
        };
        c.abi_encode()
    }

    fn market(m: u64, side: u8, qty: u64) -> Vec<u8> {
        let c = placeOrderCall {
            marketId: m,
            side,
            price: 0,
            quantity: qty,
            orderType: 1,
            tif: GTC,
            clientOrderId: FixedBytes::default(),
            flags: 0,
        };
        c.abi_encode()
    }

    fn tick(r: &mut Recorder, m: u64, cents: u64) -> Vec<Log> {
        let ts = r.h.now - r.h.now % 15;
        let u = updateIndexPriceCall { marketId: m, indexPrice: cents, timestamp: ts };
        r.ok(ORACLE, &u.abi_encode())
    }

    /// `marketId` of every CROSSED `Liquidation` of `user` in `logs`, in log order.
    fn cross_steps(logs: &[Log], user: Address) -> Vec<u64> {
        let mut out = Vec::new();
        for l in logs {
            let t = l.data.topics();
            if t[0] == I::Liquidation::SIGNATURE_HASH {
                let e = I::Liquidation::decode_raw_log(t, &l.data.data).unwrap();
                if e.user == user && e.marginType == 0 {
                    out.push(e.marketId);
                }
            }
        }
        out
    }

    fn flagged(logs: &[Log], user: Address, started: bool) -> bool {
        logs.iter().any(|l| {
            let t = l.data.topics();
            let hash = if started {
                I::CrossLiquidationStarted::SIGNATURE_HASH
            } else {
                I::CrossLiquidationEnded::SIGNATURE_HASH
            };
            t[0] == hash && Address::from_word(t[1]) == user
        })
    }

    pub(super) fn scenario() -> Recorder {
        let mut rec = Recorder::new(T0, 1);
        let r = &mut rec;
        for (u, label) in [
            (ADMIN, "admin"),
            (ORACLE, "oracle"),
            (LP, "lp"),
            (F, "f_stale_leg"),
            (G, "g"),
            (H, "h_cross_and_isolated"),
            (E, "e_three_legs"),
        ] {
            r.actor(u, label);
        }
        r.markets = MARKETS.to_vec();
        r.mint(ADMIN, 2_000_000 * USD);
        r.mint(LP, 10_000_000 * USD);
        for u in TRADERS {
            r.mint(u, 2_000 * USD);
        }
        r.ok(ADMIN, &initAdminCall { admin: ADMIN }.abi_encode());
        r.init_vault(ADMIN);
        r.ok(ADMIN, &setOracleAddressCall { oracle: ORACLE }.abi_encode());
        for m in MARKETS {
            let funded = m <= M26;
            let add = addMarketCall {
                marketId: m,
                baseDecimals: 0,
                priceDecimals: 2,
                tickSize: 1,
                stepSize: 1,
                minQuantity: 1,
                maxQuantity: 1_000_000,
                maxPrice: 100_000_000,
                priceUpdateInterval: 15,
                fundingInterval: if funded { 60 } else { 0 },
                interestRate: if funded { 300 } else { 0 },
                liquidationFeeRateBps: 5_000,
                initialMarkPrice: px(100),
                // The widest band the ABI accepts (v44 V2a, ±50%): the crashes (12%, 6.5%, 30%)
                // and their bankruptcy prices (within 8% of the mark) all lie inside it.
                priceBandBps: crate::math::MAX_PRICE_BAND_BPS,
            };
            r.ok(ADMIN, &add.abi_encode());
            let tiers = setMarginTiersCall {
                marketId: m,
                lowerBounds: vec![0],
                maxLeverages: vec![20],
                maintMarginRatesPpm: vec![0],
                notionalCap: 0,
            };
            r.ok(ADMIN, &tiers.abi_encode());
        }
        r.deposit(ADMIN, 1_000_000 * USD);
        r.ok(ADMIN, &transferToPerpCall { amount: 500_000 * USD }.abi_encode());
        r.ok(ADMIN, &depositInsuranceFundCall { amount: 100_000 * USD }.abi_encode());
        r.deposit(LP, 5_000_000 * USD);
        r.ok(LP, &transferToPerpCall { amount: 5_000_000 * USD }.abi_encode());
        for u in TRADERS {
            r.deposit(u, 2_000 * USD);
            r.ok(u, &transferToPerpCall { amount: 2_000 * USD }.abi_encode());
        }
        // Every market's first push, at its $100 initial mark (no book, no trade: the mark stays
        // $100) — before the leverage below, which a never-pushed market's stale price would
        // refuse (v46 C, Q44). M24–M26 start their funding epochs here.
        for m in MARKETS {
            tick(r, m, px(100));
        }
        for m in MARKETS {
            r.ok(LP, &setMarginTypeCall { marketId: m, marginType: ISOLATED }.abi_encode());
            for u in TRADERS {
                r.ok(u, &setLeverageCall { marketId: m, leverage: 20 }.abi_encode());
            }
        }
        // H: ISOLATED on M26 (an isolated leg next to its cross wallet).
        r.ok(H, &setMarginTypeCall { marketId: M26, marginType: ISOLATED }.abi_encode());
        r.checkpoint("setup: roles, markets, money in, traders CROSSED at 20x, H ISOLATED on M26");

        // ── F: CROSSED on M24 and M25; G and H on M24 too; H ISOLATED on M26 ──
        r.next_block(T0 + 5);
        r.ok(LP, &limit(M24, SELL, px(100), 200, 0));
        r.ok(F, &market(M24, BUY, 200));
        r.ok(LP, &limit(M25, SELL, px(100), 150, 0));
        r.ok(F, &market(M25, BUY, 150));
        r.ok(LP, &limit(M24, SELL, px(100), 100, 0));
        r.ok(G, &market(M24, BUY, 100));
        r.ok(LP, &limit(M24, SELL, px(100), 100, 0));
        r.ok(H, &market(M24, BUY, 100));
        r.ok(LP, &limit(M26, SELL, px(100), 200, 0));
        r.ok(H, &market(M26, BUY, 200));
        // A funding epoch on M24-M26.
        r.next_block(T0 + 61);
        for m in [M24, M25, M26] {
            tick(r, m, px(100));
        }
        r.checkpoint("legs open, a funding epoch rolled");

        // ── The crash on M24 while M25's mark ages past three intervals ──
        r.next_block(T0 + 100);
        tick(r, M24, px(100));
        tick(r, M26, px(100));
        r.ok(LP, &limit(M24, BUY, px(89), 60, 0));
        r.next_block(T0 + 130);
        let crash = tick(r, M24, px(88));
        assert!(flagged(&crash, F, true), "F's episode starts");
        assert_eq!(cross_steps(&crash, F), vec![M24], "F's stale M25 leg is not closed");
        assert!(!flagged(&crash, F, false), "F stays flagged (its M25 leg is left)");
        r.checkpoint("the M24 crash: F flagged with its stale M25 leg, H back to health");

        // F may only reduce: an opening order is refused (-2023); its reduce-only sell rests at the
        // stored mark and a provider takes it, which leaves no cross position: the flag ends.
        r.next_block(T0 + 135);
        r.refused(F, &limit(M25, SELL, px(100), 10, 0), "2023");
        r.ok(F, &limit(M25, SELL, px(100), 150, RO));
        let take = r.ok(LP, &market(M25, BUY, 150));
        assert!(flagged(&take, F, false), "F's flag ends with its last cross position");
        // H: its ISOLATED M26 long liquidated into a bid, next to its cross wallet.
        r.next_block(T0 + 145);
        r.ok(LP, &limit(M26, BUY, px(92), 300, 0));
        tick(r, M26, 9_350);
        assert_eq!(r.view(&getPositionCall { user: H, marketId: M26 }).amount, 0);
        r.checkpoint("F's flag ended by a reduce-only fill; H's isolated M26 liquidated");

        // ── E: three fresh CROSSED legs, made bankrupt by a crash on one of them ──
        // MM = N / 40 per leg: M27 $10,000 → 250, M28 $3,000 → 75, M29 $6,000 → 150.
        // (v46 C: their setup push is 160 s old — the three are pushed again, at $100, first.)
        r.next_block(T0 + 160);
        for m in [M27, M28, M29] {
            tick(r, m, px(100));
        }
        for (m, qty) in [(M27, 100), (M28, 30), (M29, 60)] {
            r.ok(LP, &limit(m, SELL, px(100), qty, 0));
            r.ok(E, &market(m, BUY, qty));
        }
        r.next_block(T0 + 175);
        tick(r, M28, px(100));
        tick(r, M29, px(100));
        r.next_block(T0 + 180);
        let crash = tick(r, M27, px(70));
        assert_eq!(
            cross_steps(&crash, E),
            vec![M27, M29, M28],
            "the trigger market first, then maintenance margin descending"
        );
        assert!(flagged(&crash, E, false), "E's episode ends with no cross position");
        r.checkpoint("end");
        rec
    }
}

#[test]
#[ignore = "fixture exporter — PERP_FIXTURE_OUT=<dir> cargo test -p perp-engine --lib \
            fixture_export -- --ignored"]
pub(super) fn fixture_export_cross_episodes() {
    let r = cross_episodes::scenario();
    for (key, at_least) in [
        ("CrossLiquidationStarted", 3),
        ("CrossLiquidationEnded", 3),
        ("Liquidation.marginType=0", 5),
        ("Liquidation.marginType=1", 1),
        ("FundingSettled.amount!=0", 1),
    ] {
        assert!(count(&r, key) >= at_least, "cross_episodes: {key} < {at_least}");
    }
    emit(
        &r,
        "cross_episodes",
        "Deterministic cross-episode scenes on six markets (ids 24-29, 0 / 2 decimals, $100 \
         marks; 24-26 roll funding every 60 s): a crash on M24 catches F while its M25 mark is \
         stale, so the episode closes M24 only and the flag stays; F's opening order is refused \
         (-2023), its reduce-only sell rests and is taken, and the flag ends with its last cross \
         position; H recovers in one step, and later its ISOLATED M26 position is liquidated next \
         to its cross wallet; E's three fresh cross legs (M27, M28, M29) are all closed in one \
         call after a crash on M27 - the trigger market first, then by maintenance margin \
         descending (M29 before M28).",
        None,
    );
}

// ── (g) the cross ADL window: `maxPrice` lowered under the stored mark ───────────────────────────

/// Every CROSSED ADL fill is held at `maxPrice` (umi 2026-11-19, the cross half of D2): the episode
/// fills a cross loser at `min(its price, maxPrice)`. The price differs only in the WINDOW between
/// an `updateMarket` that lowers `maxPrice` under the stored mark and the next oracle update, where
/// `liquidate()` runs on the stored mark. Each scene opens its accounts at $100 on the window
/// market MW, ticks MW at $100, sets the CROSSED loser's (3x) wallet by a realized loss on ML (a
/// round trip from $100 down to a reduce-only sell at $50 or $51, inside ML's ±50% band — v44
/// V2a; ML has one 20x tier so the larger legs fit next to the scenes' other legs),
/// lowers MW's `maxPrice`, and has KEEPER `liquidate()` it: the book is empty, so the rest is ADL'd
/// at the episode's price held at `maxPrice`. Then MW's `maxPrice` (and fee) go back, so every scene
/// runs on the same market, flat between scenes.
///
/// * S1 / S2: a LONG loser (`E` $100) held at $95 (wallet $50) and at $85 (−$50, cleared by the
///   fund at the end of the call, Q8);
/// * S3: a SHORT loser held at $95 in its favour (wallet $150), its ISOLATED long winner clean;
/// * S4: a SHORT loser at $60 against two ISOLATED longs: the 1x one clean and filled FIRST, the 3x
///   one (equity −$33.33 at $60) fallback tier, its $33.333334 the fund's;
/// * S5: a capped long's gap priced into the episode's next leg (MG) at its bankruptcy price, $110;
/// * S6: a CROSSED long winner (`E` $20, a leg on MG kept) that cannot carry the sale at $60: held
///   to `min(E, 0)`, its wallet 0 and the fund $380;
/// * S7: a CROSSED short winner (`E` $20) under the $25 slippage at $95, served after the
///   ISOLATED holder of a higher address — order only, no cover;
/// * S8: `E` −$50 with a leg unpriced (MS, never ticked: stale) — the mark held at $70, the stale
///   leg left open and the account still flagged;
/// * S9: the testnet clearance fee (5000 bps: 50% of what the close left, O17) on a long held at
///   $95: $25;
/// * S10: S2 with $20 left in the fund, taken down there by the 72-hour insurance-fund withdrawal
///   (proposed, refused at eta − 1, executed at eta — the one real execution any fixture replays):
///   the $50 deficit takes the fund to −$30, `InsuranceFundChanged(−50, −30)` and
///   `InsuranceFundDepleted(MW, 30)` (O15);
/// * S11: the negative fund refuses a withdrawal proposal, a deposit fills it first, a replacing
///   proposal cancels the pending one first, the guardian cancels, an empty cancel is silent.
mod cross_adl_window {
    use super::*;
    use crate::interface::IPerpDex::setGuardianAddressCall;

    const ADMIN: Address = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    const ORACLE: Address = address!("0000000000000000000000000000000000000c1e");
    /// ISOLATED 3x on ML: the other side of every realized loss.
    const LP: Address = address!("7777777777777777777777777777777777777777");
    const KEEPER: Address = address!("9999999999999999999999999999999999999999");
    /// S11: the guardian that cancels a pending insurance-fund withdrawal.
    const GUARDIAN: Address = address!("9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a");
    const A1: Address = address!("1100000000000000000000000000000000000001");
    const B1: Address = address!("2100000000000000000000000000000000000001");
    const A2: Address = address!("1100000000000000000000000000000000000002");
    const B2: Address = address!("2100000000000000000000000000000000000002");
    const A3: Address = address!("1100000000000000000000000000000000000003");
    const B3: Address = address!("2100000000000000000000000000000000000003");
    const A4: Address = address!("1100000000000000000000000000000000000004");
    const B4: Address = address!("2100000000000000000000000000000000000004");
    const C4: Address = address!("3100000000000000000000000000000000000004");
    const A5: Address = address!("1100000000000000000000000000000000000005");
    const B5: Address = address!("2100000000000000000000000000000000000005");
    const C5: Address = address!("3100000000000000000000000000000000000005");
    const A6: Address = address!("1100000000000000000000000000000000000006");
    const D6: Address = address!("0600000000000000000000000000000000000006");
    const A7: Address = address!("1100000000000000000000000000000000000007");
    const B7: Address = address!("2100000000000000000000000000000000000007");
    /// Below B7: first at the mark, served after B7 at $95.
    const D7: Address = address!("0700000000000000000000000000000000000007");
    const A8: Address = address!("1100000000000000000000000000000000000008");
    const B8: Address = address!("2100000000000000000000000000000000000008");
    const A9: Address = address!("1100000000000000000000000000000000000009");
    const B9: Address = address!("2100000000000000000000000000000000000009");
    const A10: Address = address!("1100000000000000000000000000000000000010");
    const B10: Address = address!("2100000000000000000000000000000000000010");
    const TRADERS: [Address; 25] = [
        A1, B1, A2, B2, A3, B3, A4, B4, C4, A5, B5, C5, A6, D6, A7, B7, D7, A8, B8, A9, B9, A10,
        B10, ADMIN, KEEPER,
    ];
    /// The window market: every scene's liquidation.
    const MW: u64 = 40;
    /// A second, priced leg (S5's next leg, S6's winner's kept leg).
    const MG: u64 = 41;
    /// Pushed at setup and once more at T0 + 60, never after (v46 C): fresh for S8's opening
    /// order at T0 + 120 (60 s ≤ 5 intervals), stale for its liquidation in the same block (60 s >
    /// 3 intervals, Q10) — S8's unpriced leg.
    const MS: u64 = 42;
    /// Where each loser realizes the loss that sets its wallet.
    const ML: u64 = 49;
    const MARKETS: [u64; 4] = [MW, MG, MS, ML];
    const USD: u64 = 1_000_000;
    const BUY: u8 = 0;
    const SELL: u8 = 1;
    const GTC: u8 = 0;
    const RO: u8 = 0b01;
    const ISOLATED: u8 = 1;
    const T0: u64 = 1_800;
    const MAXP: u64 = 100_000_000;

    /// Every market prices in cents (`priceDecimals` 2) and trades whole units.
    const fn px(dollars: u64) -> u64 {
        dollars * 100
    }

    fn limit(m: u64, side: u8, price: u64, qty: u64, flags: u8) -> Vec<u8> {
        let c = placeOrderCall {
            marketId: m,
            side,
            price,
            quantity: qty,
            orderType: 0,
            tif: GTC,
            clientOrderId: FixedBytes::default(),
            flags,
        };
        c.abi_encode()
    }

    fn market(m: u64, side: u8, qty: u64) -> Vec<u8> {
        let c = placeOrderCall {
            marketId: m,
            side,
            price: 0,
            quantity: qty,
            orderType: 1,
            tif: GTC,
            clientOrderId: FixedBytes::default(),
            flags: 0,
        };
        c.abi_encode()
    }

    fn tick(r: &mut Recorder, m: u64) {
        let ts = r.h.now - r.h.now % 15;
        let u = updateIndexPriceCall { marketId: m, indexPrice: px(100), timestamp: ts };
        r.ok(ORACLE, &u.abi_encode());
        assert_eq!(r.view(&getMarkPriceCall { marketId: m }), px(100));
    }

    /// `updateMarket(MW)`: `maxPrice` and the clearance fee; the stored mark stays.
    fn set_max(r: &mut Recorder, max_price: u64, fee_bps: u32) {
        let u = updateMarketCall {
            marketId: MW,
            tickSize: 1,
            stepSize: 1,
            minQuantity: 1,
            maxQuantity: 1_000_000,
            maxPrice: max_price,
            priceUpdateInterval: 15,
            fundingInterval: 0,
            interestRate: 0,
            liquidationFeeRateBps: fee_bps,
            // The widest band the ABI accepts (v44 V2a, ±50%): the clamp's upper edge is
            // `maxPrice` in every window here, as it was at the old 10_000.
            priceBandBps: crate::math::MAX_PRICE_BAND_BPS,
        };
        r.ok(ADMIN, &u.abi_encode());
        assert_eq!(r.view(&getMarkPriceCall { marketId: MW }), px(100), "the stored mark stays");
    }

    /// `user` buys `qty` on ML at $100 from LP and sells it back reduce-only at `price` (cents).
    /// The sell rests no lower than $50, ML's lower band edge at its $100 mark (v44 V2a: a band
    /// is at most ±50%; $50 itself is in band, so it rests and fills): a loss of $900 is 18 @ $50,
    /// $980 is 20 @ $51, $1,550 is 31 @ $50 (each was 10 or 20 units at $10, $2 or $22.50).
    fn realize_loss(r: &mut Recorder, user: Address, qty: u64, price: u64) {
        r.ok(LP, &limit(ML, SELL, px(100), qty, 0));
        r.ok(user, &market(ML, BUY, qty));
        r.ok(user, &limit(ML, SELL, price, qty, RO));
        r.ok(LP, &market(ML, BUY, qty));
        assert_eq!(r.view(&getPositionCall { user, marketId: ML }).amount, 0);
    }

    /// `winner` (ISOLATED at `lev`) rests the other side of `qty` at $100 on `m`; `loser` takes it.
    fn open(r: &mut Recorder, m: u64, loser: Address, side: u8, winner: Address, qty: u64, lev: u64) {
        r.ok(winner, &setMarginTypeCall { marketId: m, marginType: ISOLATED }.abi_encode());
        r.ok(winner, &setLeverageCall { marketId: m, leverage: lev }.abi_encode());
        r.ok(winner, &limit(m, 1 - side, px(100), qty, 0));
        r.ok(loser, &market(m, side, qty));
    }

    /// A CROSSED account's stored wallet `W` and its `E`.
    fn w_e(r: &mut Recorder, u: Address) -> (i128, i128) {
        let a = r.view(&getAccountCall { user: u });
        (a.totalCrossWalletBalance, a.crossMarginBalance)
    }

    /// `liquidate(loser, MW)` by KEEPER: its `(adlUser, marketId, qty, price)` rows.
    fn liquidate(r: &mut Recorder, loser: Address) -> Vec<(Address, u64, u64, u64)> {
        let logs = r.ok(KEEPER, &liquidateCall { user: loser, marketId: MW }.abi_encode());
        assert_eq!(r.view(&getPositionCall { user: loser, marketId: MW }).amount, 0);
        logs.iter()
            .filter(|l| l.data.topics().first() == Some(&I::Adl::SIGNATURE_HASH))
            .map(|l| I::Adl::decode_raw_log(l.data.topics(), &l.data.data).unwrap())
            .map(|a| (a.adlUser, a.marketId, a.qty, a.price))
            .collect()
    }

    /// S1 / S2 / S3 / S9 / S10: `loser` `side` 10 against `winner` (ISOLATED 3x), its wallet set
    /// to $100 (`E` $100 against `Σ MM` $166.67), `maxPrice` lowered to `max_price`.
    fn one_on_one(
        r: &mut Recorder,
        t: u64,
        loser: Address,
        winner: Address,
        side: u8,
        max_price: u64,
        fee_bps: u32,
    ) -> Vec<(Address, u64, u64, u64)> {
        r.next_block(t);
        // v46 C: after S10's 72-hour wait, every last push is days old. MW and ML are traded
        // here, and MG holds LP's CROSSED short of 1 (S6): a stale MG would refuse LP's opening
        // sell on ML (a stale cross leg, reason 40). MS stays stale (S8's leg).
        if t > T0 + 300 {
            for m in [MW, ML, MG] {
                tick(r, m);
            }
        }
        open(r, MW, loser, side, winner, 10, 3);
        tick(r, MW);
        realize_loss(r, loser, 18, px(50));
        assert_eq!(w_e(r, loser), (100 * i128::from(USD), 100 * i128::from(USD)));
        set_max(r, max_price, fee_bps);
        let a = liquidate(r, loser);
        set_max(r, MAXP, 0);
        a
    }

    pub(super) fn scenario() -> Recorder {
        let mut rec = Recorder::new(T0, 1);
        let r = &mut rec;
        r.actor(ORACLE, "oracle");
        r.actor(LP, "lp");
        for (u, label) in [
            (A1, "s1_long_loser_95"),
            (B1, "s1_winner"),
            (A2, "s2_long_loser_85_q8"),
            (B2, "s2_winner"),
            (A3, "s3_short_loser_95"),
            (B3, "s3_long_winner_clean"),
            (A4, "s4_short_loser_60"),
            (B4, "s4_long_winner_3x_fallback"),
            (C4, "s4_long_winner_1x_clean"),
            (A5, "s5_two_leg_loser_gap"),
            (B5, "s5_winner_mw"),
            (C5, "s5_winner_mg_next_leg"),
            (A6, "s6_short_loser_60"),
            (D6, "s6_cross_long_winner_covered"),
            (A7, "s7_long_loser_95"),
            (B7, "s7_isolated_short_winner"),
            (D7, "s7_cross_short_winner_served_last"),
            (A8, "s8_loser_stale_leg"),
            (B8, "s8_winner_both_legs"),
            (A9, "s9_long_loser_95_fee"),
            (B9, "s9_winner"),
            (A10, "s10_long_loser_85_fund_short"),
            (B10, "s10_winner"),
            (ADMIN, "admin"),
            (KEEPER, "keeper"),
            (GUARDIAN, "s11_guardian"),
        ] {
            r.actor(u, label);
        }
        r.markets = MARKETS.to_vec();
        r.mint(ADMIN, 2_000_000 * USD);
        r.mint(LP, 10_000_000 * USD);
        for u in TRADERS {
            if u != ADMIN {
                r.mint(u, 2_000 * USD);
            }
        }
        r.ok(ADMIN, &initAdminCall { admin: ADMIN }.abi_encode());
        r.init_vault(ADMIN);
        r.ok(ADMIN, &setOracleAddressCall { oracle: ORACLE }.abi_encode());
        for m in MARKETS {
            let add = addMarketCall {
                marketId: m,
                baseDecimals: 0,
                priceDecimals: 2,
                tickSize: 1,
                stepSize: 1,
                minQuantity: 1,
                maxQuantity: 1_000_000,
                maxPrice: MAXP,
                priceUpdateInterval: 15,
                fundingInterval: 0,
                interestRate: 0,
                liquidationFeeRateBps: 0,
                initialMarkPrice: px(100),
                priceBandBps: crate::math::MAX_PRICE_BAND_BPS,
            };
            r.ok(ADMIN, &add.abi_encode());
        }
        // ML's one 20x tier: at $5 of IM a unit every `realize_loss` round trip fits next to the
        // scenes' other legs (S5's tightest: $666.67 + $90 against $1,100). ML positions open and
        // close inside `realize_loss`, so its maintenance margin never reaches an asserted number.
        let tiers = setMarginTiersCall {
            marketId: ML,
            lowerBounds: vec![0],
            maxLeverages: vec![20],
            maintMarginRatesPpm: vec![0],
            notionalCap: 0,
        };
        r.ok(ADMIN, &tiers.abi_encode());
        // v46 C: every market's first push, at its $100 initial mark, before the leverage below
        // (a never-pushed market's price is stale, Q44). ML and MW are pushed again where a scene
        // would otherwise trade them more than 75 s after their last push.
        for m in MARKETS {
            tick(r, m);
        }
        r.deposit(ADMIN, 1_000_000 * USD);
        r.ok(ADMIN, &transferToPerpCall { amount: 500_000 * USD }.abi_encode());
        r.ok(ADMIN, &depositInsuranceFundCall { amount: 1_000 * USD }.abi_encode());
        r.deposit(LP, 5_000_000 * USD);
        r.ok(LP, &transferToPerpCall { amount: 5_000_000 * USD }.abi_encode());
        r.ok(LP, &setMarginTypeCall { marketId: ML, marginType: ISOLATED }.abi_encode());
        r.ok(LP, &setLeverageCall { marketId: ML, leverage: 3 }.abi_encode());
        for u in TRADERS {
            if u == ADMIN || u == KEEPER {
                continue;
            }
            let amt = match u {
                A5 => 1_100,
                A8 => 1_500,
                _ => 1_000,
            };
            r.deposit(u, amt * USD);
            r.ok(u, &transferToPerpCall { amount: amt * USD }.abi_encode());
            for m in MARKETS {
                let leverage = if m == ML { 20 } else { 3 };
                r.ok(u, &setLeverageCall { marketId: m, leverage }.abi_encode());
            }
        }
        r.checkpoint("setup: roles, four markets at $100 (MW 40, MG 41, MS 42, ML 49), money in");

        // S1 / S2: a long loser held at $95, and at $85 (Q8).
        let a = one_on_one(r, T0 + 15, A1, B1, BUY, px(95), 0);
        assert_eq!(a, [(B1, MW, 10, px(95))]);
        assert_eq!(w_e(r, A1).0, 50 * i128::from(USD));
        let a = one_on_one(r, T0 + 30, A2, B2, BUY, px(85), 0);
        assert_eq!(a, [(B2, MW, 10, px(85))]);
        assert_eq!(w_e(r, A2).0, 0, "−$50 cleared by the fund");
        assert_eq!(r.view(&getInsuranceFundCall {}), i128::from(950 * USD));
        // S3: a short loser held at $95 in its favour.
        let a = one_on_one(r, T0 + 45, A3, B3, SELL, px(95), 0);
        assert_eq!(a, [(B3, MW, 10, px(95))]);
        assert_eq!(w_e(r, A3).0, 150 * i128::from(USD));
        // S4: a short loser at $60, the clean 1x winner first, the 3x one fallback.
        r.next_block(T0 + 60);
        // MS's last push (see `MS`).
        tick(r, MS);
        open(r, MW, A4, SELL, B4, 5, 3);
        open(r, MW, A4, SELL, C4, 5, 1);
        tick(r, MW);
        realize_loss(r, A4, 18, px(50));
        set_max(r, px(60), 0);
        let a = liquidate(r, A4);
        set_max(r, MAXP, 0);
        assert_eq!(a, [(C4, MW, 5, px(60)), (B4, MW, 5, px(60))]);
        assert_eq!(w_e(r, A4).0, 500 * i128::from(USD));
        assert_eq!(r.view(&getInsuranceFundCall {}), i128::from(950 * USD - 33_333_334));
        r.checkpoint("S1-S4: long and short losers held at maxPrice; a fallback long winner");

        // S5: the gap of a capped long priced into the next leg.
        r.next_block(T0 + 75);
        open(r, MW, A5, BUY, B5, 10, 3);
        open(r, MG, A5, BUY, C5, 10, 3);
        tick(r, MW);
        tick(r, MG);
        realize_loss(r, A5, 18, px(50));
        assert_eq!(w_e(r, A5), (200 * i128::from(USD), 200 * i128::from(USD)));
        set_max(r, px(70), 0);
        let a = liquidate(r, A5);
        set_max(r, MAXP, 0);
        assert_eq!(a, [(B5, MW, 10, px(70)), (C5, MG, 10, px(110))]);
        assert_eq!(w_e(r, A5).0, 0);
        // S6: a CROSSED long winner that cannot carry the sale at $60, keeping its MG leg.
        r.next_block(T0 + 90);
        // ML's setup push is 90 s old (v46 C): pushed again, fresh through S9.
        tick(r, ML);
        r.ok(D6, &limit(MW, BUY, px(100), 10, 0));
        r.ok(A6, &market(MW, SELL, 10));
        r.ok(LP, &limit(MG, SELL, px(100), 1, 0));
        r.ok(D6, &market(MG, BUY, 1));
        tick(r, MW);
        tick(r, MG);
        realize_loss(r, A6, 18, px(50));
        realize_loss(r, D6, 20, px(51));
        assert_eq!(w_e(r, D6), (20 * i128::from(USD), 20 * i128::from(USD)));
        set_max(r, px(60), 0);
        let a = liquidate(r, A6);
        set_max(r, MAXP, 0);
        assert_eq!(a, [(D6, MW, 10, px(60))]);
        assert_eq!(w_e(r, A6).0, 500 * i128::from(USD));
        assert_eq!(w_e(r, D6), (0, 0), "held to min(E, 0)");
        assert_eq!(r.view(&getPositionCall { user: D6, marketId: MG }).amount, 1);
        // S7: a CROSSED short winner under the slippage, served last.
        r.next_block(T0 + 105);
        r.ok(D7, &limit(MW, SELL, px(100), 5, 0));
        r.ok(A7, &market(MW, BUY, 5));
        open(r, MW, A7, BUY, B7, 5, 3);
        tick(r, MW);
        realize_loss(r, A7, 18, px(50));
        realize_loss(r, D7, 20, px(51));
        set_max(r, px(95), 0);
        let fund = r.view(&getInsuranceFundCall {});
        let a = liquidate(r, A7);
        set_max(r, MAXP, 0);
        assert_eq!(a, [(B7, MW, 5, px(95)), (D7, MW, 5, px(95))]);
        assert_eq!(w_e(r, D7).0, 45 * i128::from(USD));
        assert_eq!(r.view(&getInsuranceFundCall {}), fund, "order only: no cover");
        // S8: E < 0 with a stale leg: the mark held at $70, MS left open.
        r.next_block(T0 + 120);
        open(r, MW, A8, BUY, B8, 10, 3);
        open(r, MS, A8, BUY, B8, 10, 3);
        tick(r, MW);
        realize_loss(r, A8, 31, px(50));
        assert_eq!(w_e(r, A8), (-50 * i128::from(USD), -50 * i128::from(USD)));
        set_max(r, px(70), 0);
        let a = liquidate(r, A8);
        set_max(r, MAXP, 0);
        assert_eq!(a, [(B8, MW, 10, px(70))]);
        assert_eq!(w_e(r, A8).0, -350 * i128::from(USD));
        assert_eq!(r.view(&getPositionCall { user: A8, marketId: MS }).amount, 10);
        r.checkpoint("S5-S8: the next leg, CROSSED winners, a stale leg");

        // S9: the testnet clearance fee (5000 bps — 50% of what the close left, O17) on a long
        // held at $95: the close leaves `E` $50, the account is closed out, so it pays $25.
        let a = one_on_one(r, T0 + 135, A9, B9, BUY, px(95), 5_000);
        assert_eq!(a, [(B9, MW, 10, px(95))]);
        assert_eq!(w_e(r, A9).0, 25 * i128::from(USD));
        // S10: S2 with $20 in the fund — taken down there by the 72-hour withdrawal (O16): proposed,
        // refused one second early, executed at its first executable second (the one real
        // execution a fixture replays), then S2 again. The $50 deficit takes the fund to −$30
        // (O15): `InsuranceFundChanged(−50, −30)` and `InsuranceFundDepleted(MW, 30)`.
        r.next_block(T0 + 149);
        let f = r.view(&getInsuranceFundCall {});
        let amount = u64::try_from(f - i128::from(20 * USD)).unwrap();
        r.ok(ADMIN, &proposeInsuranceFundWithdrawalCall { amount }.abi_encode());
        let eta = T0 + 149 + crate::types::ADMIN_DELAY_SECS;
        let p = r.view(&getPendingInsuranceFundWithdrawalCall {});
        assert_eq!((p.amount, p.executableAt), (amount, eta));
        r.next_block(eta - 1);
        let execute = executeInsuranceFundWithdrawalCall {}.abi_encode();
        r.refused(ADMIN, &execute, "the 72-hour delay has not passed");
        r.next_block(eta);
        r.ok(ADMIN, &execute);
        assert_eq!(r.view(&getInsuranceFundCall {}), i128::from(20 * USD));
        let a = one_on_one(r, eta + 15, A10, B10, BUY, px(85), 0);
        assert_eq!(a, [(B10, MW, 10, px(85))]);
        assert_eq!(w_e(r, A10).0, 0);
        assert_eq!(r.view(&getInsuranceFundCall {}), -30 * i128::from(USD));
        r.checkpoint("S9-S10: the clearance fee; the 72-hour withdrawal; the fund below zero");

        // S11: the signed fund's after-life (O15 / O16). A negative fund refuses a withdrawal
        // proposal; a deposit fills the hole first; a proposal replaced restarts the clock with
        // its `InsuranceFundWithdrawalCancelled` first; the guardian cancels it; an empty cancel
        // is a silent success.
        r.next_block(eta + 30);
        let propose = |amount| proposeInsuranceFundWithdrawalCall { amount }.abi_encode();
        r.refused(ADMIN, &propose(1), "fund balance is not positive");
        r.ok(ADMIN, &depositInsuranceFundCall { amount: 50 * USD }.abi_encode());
        assert_eq!(r.view(&getInsuranceFundCall {}), 20 * i128::from(USD));
        r.ok(ADMIN, &setGuardianAddressCall { guardian: GUARDIAN }.abi_encode());
        r.refused(ADMIN, &propose(21 * USD), "amount exceeds fund balance");
        r.ok(ADMIN, &propose(10 * USD));
        r.next_block(eta + 45);
        let logs = r.ok(ADMIN, &propose(5 * USD));
        let names: Vec<_> = logs.iter().map(|l| event_name(&l.data.topics()[0])).collect();
        assert_eq!(
            names,
            ["InsuranceFundWithdrawalCancelled", "InsuranceFundWithdrawalProposed"],
            "a replacing proposal cancels the old one first"
        );
        let p = r.view(&getPendingInsuranceFundWithdrawalCall {});
        let eta2 = eta + 45 + crate::types::ADMIN_DELAY_SECS;
        assert_eq!((p.amount, p.executableAt), (5 * USD, eta2));
        let cancel = cancelInsuranceFundWithdrawalCall {}.abi_encode();
        r.refused(KEEPER, &cancel, "not authorised: caller is not admin or guardian");
        r.ok(GUARDIAN, &cancel);
        assert!(r.ok(GUARDIAN, &cancel).is_empty(), "an empty cancel writes and logs nothing");
        assert_eq!(r.view(&getPendingInsuranceFundWithdrawalCall {}).amount, 0);
        r.checkpoint("end");
        rec
    }
}

#[test]
#[ignore = "fixture exporter — PERP_FIXTURE_OUT=<dir> cargo test -p perp-engine --lib \
            fixture_export -- --ignored"]
pub(super) fn fixture_export_cross_adl_window() {
    let r = cross_adl_window::scenario();
    for (key, at_least) in [
        ("CrossLiquidationStarted", 10),
        ("Adl", 13),
        ("InsuranceFundDepleted", 1),
        ("AccountBalanceChanged.reason=7", 2),
        ("Liquidation.marginType=0", 11),
    ] {
        assert!(count(&r, key) >= at_least, "cross_adl_window: {key} < {at_least}");
    }
    emit(
        &r,
        "cross_adl_window",
        "Deterministic scenes in the WINDOW between an updateMarket that lowers maxPrice under the \
         stored $100 mark and the next oracle update (markets 40-42 and 49, 0 / 2 decimals), \
         every CROSSED ADL fill held at maxPrice (umi 2026-11-19): long losers at $95 and at $85 \
         (Q8), a short loser at $95, a short loser at $60 against a clean 1x and a fallback 3x \
         long winner, a capped long's gap priced into its next leg, a CROSSED long winner held to \
         min(E, 0) and covered by the fund, a CROSSED short winner served last, E < 0 with a \
         stale leg (the mark held at $70), the testnet clearance fee (5000 bps of what the close \
         left), the 72-hour insurance-fund withdrawal executed (proposed, refused at eta - 1, \
         executed at eta), the SIGNED fund going below zero (InsuranceFundChanged to -$30, \
         InsuranceFundDepleted), and then a refused proposal on the negative fund, a deposit \
         filling it, a replacing proposal and a guardian cancel.",
        None,
    );
}

// ── (i) engine faults: every T4 skip shape, from real deterministic vehicles ───────────────────

/// What T4 does with an ENGINE FAULT (a bug, never a market condition) inside one item of a system
/// loop, and with a post-write fault inside a batch item — the receipts the harness must classify
/// as tier-1 engine findings. No call can produce such a fault (that is what makes it a bug), so
/// the VEHICLES are blobs corrupted between blocks: a committed record replaced by `0xc1` (a
/// msgpack byte no value starts with), which every node reads identically and which decodes to a
/// `Reject` — deterministic, like every fault T4 absorbs. They are applied at a block boundary,
/// outside every call, and restored at the next one; they are not calls, so the fixture carries no
/// record of them beyond this description and the skip rows themselves.
///
/// One block with three corrupt records — the fee recipient's ACCOUNT, P's POSITION and X's
/// POSITION — then:
///
/// * B's batch (a 1% taker fee): its crossing item fills, then the fee credit cannot read the fee
///   recipient's account — after the flush — so the WHOLE transaction reverts with
///   `batch item 0: …` and no logs;
/// * one oracle crash tick, in which
///   * the out-of-band expiry of X's stranded bid fails after its level detach (its owner's
///     position does not decode): `SweepItemSkipped` kind 3, the order stays resting;
///   * S's stop fires and its market sell fills MK's fee-charging bid, whose fee credit fails after
///     the flush: `AlgoOrderTriggered`, `AlgoOrderCancelled(12)`, `SweepItemSkipped` kind 2;
///   * A's liquidation reaches MK's bid after writing and faults the same way: rolled back,
///     QUARANTINED, `SweepItemSkipped` kind 0 quarantined;
///   * the liquidation sweep cannot read P's position at all (before any checkpoint):
///     `SweepItemSkipped` kind 0, not quarantined.
///
/// The records are then restored, and the next blocks show the aftermath: the next tick passes the
/// quarantined A over, liquidates P and expires X's bid; A, still under water, closes itself with a
/// reduce-only order, which ends the quarantine.
mod engine_faults {
    use super::*;
    use context_interface::journaled_state::PerpBlob as Blob;

    const ADMIN: Address = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    const ORACLE: Address = address!("0000000000000000000000000000000000000c1e");
    /// Fee-free liquidity, ISOLATED.
    const LP: Address = address!("7777777777777777777777777777777777777777");
    /// A maker charging a 0.1% maker fee — what every fault's fill reaches.
    const MK: Address = address!("6666666666666666666666666666666666666666");
    /// The liquidation candidate whose attempt faults after writing (quarantined).
    const A: Address = address!("1111111111111111111111111111111111111111");
    /// The liquidation candidate whose position record cannot be read (a pre-check skip).
    const P: Address = address!("2222222222222222222222222222222222222222");
    /// The stop owner (a 1% taker fee).
    const S: Address = address!("3333333333333333333333333333333333333333");
    /// The owner of the stranded bid whose expiry faults.
    const X: Address = address!("4444444444444444444444444444444444444444");
    /// The batch sender (a 1% taker fee).
    const B: Address = address!("5555555555555555555555555555555555555555");
    const M: u64 = 30;
    const USD: u64 = 1_000_000;
    const BUY: u8 = 0;
    const SELL: u8 = 1;
    const RO: u8 = 0b01;
    const ISOLATED: u8 = 1;
    const T0: u64 = 3_600;
    /// The vehicle: a byte no msgpack value starts with.
    const CORRUPT: u8 = 0xc1;

    const fn px(dollars: u64) -> u64 {
        dollars * 100
    }

    fn limit(side: u8, price: u64, qty: u64, flags: u8) -> Vec<u8> {
        placeOrderCall {
            marketId: M,
            side,
            price,
            quantity: qty,
            orderType: 0,
            tif: 0,
            clientOrderId: FixedBytes::default(),
            flags,
        }
        .abi_encode()
    }

    fn market(side: u8, qty: u64, flags: u8) -> Vec<u8> {
        placeOrderCall {
            marketId: M,
            side,
            price: 0,
            quantity: qty,
            orderType: 1,
            tif: 0,
            clientOrderId: FixedBytes::default(),
            flags,
        }
        .abi_encode()
    }

    fn tick(r: &mut Recorder, cents: u64) -> Vec<Log> {
        let ts = r.h.now - r.h.now % 15;
        let u = updateIndexPriceCall { marketId: M, indexPrice: cents, timestamp: ts };
        r.ok(ORACLE, &u.abi_encode())
    }

    fn rows<E: SolEvent>(logs: &[Log]) -> Vec<E> {
        logs.iter()
            .filter(|l| l.data.topics()[0] == E::SIGNATURE_HASH)
            .map(|l| E::decode_raw_log(l.data.topics(), &l.data.data).unwrap())
            .collect()
    }

    /// `(user, kind, itemId, quarantined)` of every skip row, in log order.
    fn skips(logs: &[Log]) -> Vec<(Address, u8, Id, bool)> {
        rows::<I::SweepItemSkipped>(logs)
            .into_iter()
            .map(|e| {
                assert_eq!(e.marketId, M);
                assert_eq!(e.reason, "msgpack decode error", "the vehicle's reason");
                (e.user, e.kind, e.itemId.0, e.quarantined)
            })
            .collect()
    }

    /// Replaces the COMMITTED record at `key` by the vehicle byte; returns what it was. At a block
    /// boundary only (nothing of the key is in the live store or the overlay).
    fn corrupt(r: &mut Recorder, key: B256) -> (Vec<u8>, Option<std::sync::Arc<Blob>>) {
        assert_eq!(r.open_calls, 0, "vehicles go in at a block boundary");
        r.h.committed.insert(key, (vec![CORRUPT], None)).expect("a committed record")
    }

    pub(super) fn scenario() -> Recorder {
        let mut rec = Recorder::new(T0, 1);
        let r = &mut rec;
        for (u, label) in [
            (ADMIN, "admin_fee_recipient"),
            (ORACLE, "oracle"),
            (LP, "lp"),
            (MK, "mk_fee_maker"),
            (A, "a_quarantined"),
            (P, "p_unreadable"),
            (S, "s_stop"),
            (X, "x_stranded_bid"),
            (B, "b_batch"),
        ] {
            r.actor(u, label);
        }
        r.markets = vec![M];
        r.mint(ADMIN, 1_000_000 * USD);
        r.mint(LP, 10_000_000 * USD);
        for u in [MK, A, P, S, X, B] {
            r.mint(u, 10_000 * USD);
        }
        r.ok(ADMIN, &initAdminCall { admin: ADMIN }.abi_encode());
        r.init_vault(ADMIN);
        r.ok(ADMIN, &setOracleAddressCall { oracle: ORACLE }.abi_encode());
        let add = addMarketCall {
            marketId: M,
            baseDecimals: 0,
            priceDecimals: 2,
            tickSize: 1,
            stepSize: 1,
            minQuantity: 1,
            maxQuantity: 1_000_000,
            maxPrice: 100_000_000,
            priceUpdateInterval: 15,
            fundingInterval: 0,
            interestRate: 0,
            liquidationFeeRateBps: 0,
            initialMarkPrice: px(100),
            // ±10%: the out-of-band expiry runs.
            priceBandBps: 1_000,
        };
        r.ok(ADMIN, &add.abi_encode());
        let tiers = setMarginTiersCall {
            marketId: M,
            lowerBounds: vec![0],
            maxLeverages: vec![20],
            maintMarginRatesPpm: vec![0],
            notionalCap: 0,
        };
        r.ok(ADMIN, &tiers.abi_encode());
        r.deposit(ADMIN, 500_000 * USD);
        r.ok(ADMIN, &transferToPerpCall { amount: 100_000 * USD }.abi_encode());
        r.ok(ADMIN, &depositInsuranceFundCall { amount: 100_000 * USD }.abi_encode());
        r.deposit(LP, 5_000_000 * USD);
        r.ok(LP, &transferToPerpCall { amount: 5_000_000 * USD }.abi_encode());
        for u in [MK, A, P, S, X, B] {
            r.deposit(u, 10_000 * USD);
            r.ok(u, &transferToPerpCall { amount: 10_000 * USD }.abi_encode());
            r.ok(u, &setMarginTypeCall { marketId: M, marginType: ISOLATED }.abi_encode());
        }
        r.ok(LP, &setMarginTypeCall { marketId: M, marginType: ISOLATED }.abi_encode());
        // The first tick before the leverage: a never-pushed market's price is stale, and a
        // leverage raise there is refused (v46 C, Q44).
        tick(r, px(100));
        // A and P at 10x (under water below ~$92.5), S at 2x (safe).
        for (u, lev) in [(A, 10), (P, 10), (S, 2)] {
            r.ok(u, &setLeverageCall { marketId: M, leverage: lev }.abi_encode());
        }
        r.checkpoint("setup: one ISOLATED market at $100, +/-10% band, no fees yet");

        // ── The longs, the stop, the book ──
        r.next_block(T0 + 15);
        for u in [A, P, S] {
            r.ok(LP, &limit(SELL, px(100), 10, 0));
            r.ok(u, &market(BUY, 10, 0));
        }
        let stop = placeAlgoOrderCall {
            algoType: 0,
            marketId: M,
            side: SELL,
            orderType: crate::types::AlgoOrderType::StopMarket as u8,
            triggerPrice: px(95),
            price: 0,
            quantity: 10,
            tif: 0,
            workingType: 0,
            clientAlgoId: FixedBytes::default(),
            flags: RO,
        };
        r.ok(S, &stop.abi_encode());
        let stop_id: Id = r.last_ret[..32].try_into().unwrap();
        // X's bid at $99: in band now, stranded above the band after the crash.
        r.ok(X, &limit(BUY, px(99), 1, 0));
        let x_bid: Id = r.last_ret[..32].try_into().unwrap();
        // The fees (a maker's rate is snapshotted when its order rests, so MK's comes first).
        let fee = |user, maker: i64, taker: u64| {
            setUserFeeRatesCall { user, makerFeePpm: maker, takerFeePpm: taker }.abi_encode()
        };
        r.ok(ADMIN, &fee(MK, 1_000, 0));
        r.ok(ADMIN, &fee(S, 0, 10_000));
        r.ok(ADMIN, &fee(B, 0, 10_000));
        // MK's fee-charging bid at $90 is the first in-band bid after the crash; LP's below it.
        r.ok(MK, &limit(BUY, px(90), 5, 0));
        r.ok(LP, &limit(BUY, px(84), 100, 0));
        // LP's ask for B's batch to cross.
        r.ok(LP, &limit(SELL, px(100), 5, 0));
        r.checkpoint("A and P 10x long, S 2x long with a stop at $95, X's bid at $99, fee makers set");

        // ── The vehicles, at the block boundary ──
        r.end_block();
        let saved = [
            (perp_core::keys::account_key(ADMIN), corrupt(r, perp_core::keys::account_key(ADMIN))),
            (perp_core::keys::position_key(P, M), corrupt(r, perp_core::keys::position_key(P, M))),
            (perp_core::keys::position_key(X, M), corrupt(r, perp_core::keys::position_key(X, M))),
        ];
        r.next_block(T0 + 30);
        r.faults = true;
        // B's batch: item 0 fills LP's ask, then cannot credit the fee — after the flush.
        let batch = batchPlaceOrdersCall {
            orders: vec![PlaceItem {
                marketId: M,
                side: BUY,
                price: px(100),
                quantity: 1,
                orderType: 0,
                tif: 0,
                clientOrderId: FixedBytes::default(),
                flags: 0,
            }],
        };
        let reason = r.send(B, &batch.abi_encode()).expect_err("the batch reverts whole");
        assert_eq!(reason, "batch item 0: msgpack decode error");
        // The crash tick.
        let crash = tick(r, px(85));
        r.faults = false;
        assert_eq!(
            skips(&crash),
            vec![
                (X, crate::sweep_skip::SkipKind::BandExpiry as u8, x_bid, false),
                (S, crate::sweep_skip::SkipKind::TriggerFire as u8, stop_id, false),
                (A, crate::sweep_skip::SkipKind::IsolatedLiquidation as u8, [0; 32], true),
                (P, crate::sweep_skip::SkipKind::IsolatedLiquidation as u8, [0; 32], false),
            ],
            "every item kind skipped, in sweep order (the registry's: A opened before P)"
        );
        let cancels: Vec<(Id, u8)> =
            rows::<I::AlgoOrderCancelled>(&crash).iter().map(|e| (e.algoId.0, e.reason)).collect();
        assert_eq!(cancels, vec![(stop_id, crate::types::CancelReason::TriggerFaulted as u8)]);
        assert!(rows::<I::Trade>(&crash).is_empty(), "no fill of any faulted item survived");
        assert!(rows::<I::Liquidation>(&crash).is_empty());
        assert!(rows::<I::OrderCancelled>(&crash).is_empty(), "X's bid still rests");
        r.end_block();
        for (key, was) in saved {
            r.h.committed.insert(key, was);
        }
        r.checkpoint("the fault block: a whole-reverted batch, and a tick that skipped one item of each kind");

        // ── The aftermath: the records restored, the index lower still ──
        r.next_block(T0 + 45);
        let next = tick(r, px(80));
        assert!(skips(&next).is_empty(), "the next tick skips nothing");
        let liquidated: Vec<Address> = rows::<I::Liquidation>(&next).iter().map(|e| e.user).collect();
        assert_eq!(liquidated, vec![P], "P is liquidated; the quarantined A is passed over");
        let expired: Vec<(Id, u8)> =
            rows::<I::OrderCancelled>(&next).iter().map(|e| (e.orderId.0, e.reason)).collect();
        assert!(
            expired.contains(&(x_bid, crate::types::CancelReason::PriceBandExpiry as u8)),
            "X's stranded bid expires: {expired:?}"
        );
        // A, still under water and quarantined, closes itself reduce-only.
        r.ok(A, &market(SELL, 10, RO));
        assert_eq!(r.view(&getPositionCall { user: A, marketId: M }).amount, 0);
        r.checkpoint("end");
        rec
    }
}

#[test]
#[ignore = "fixture exporter — PERP_FIXTURE_OUT=<dir> cargo test -p perp-engine --lib \
            fixture_export -- --ignored"]
pub(super) fn fixture_export_engine_faults() {
    let r = engine_faults::scenario();
    for (key, at_least) in [
        ("SweepItemSkipped.kind=0.quarantined=true", 1),
        ("SweepItemSkipped.kind=0.quarantined=false", 1),
        ("SweepItemSkipped.kind=2.quarantined=false", 1),
        ("SweepItemSkipped.kind=3.quarantined=false", 1),
        ("AlgoOrderCancelled.reason=12", 1),
    ] {
        assert!(count(&r, key) >= at_least, "engine_faults: {key} < {at_least}");
    }
    assert!(
        r.calls.iter().any(|c| !c.success
            && c.revert.as_deref().is_some_and(|s| s.starts_with("batch item 0: "))),
        "engine_faults: no whole-reverted batch"
    );
    emit(
        &r,
        "engine_faults",
        "T4 engine-fault receipts on one ISOLATED market (id 30, 0 / 2 decimals, +/-10% band, \
         $100 mark), from deterministic vehicles: between two blocks three COMMITTED records are \
         replaced by the byte 0xc1 (which decodes to the deterministic reject 'msgpack decode \
         error') - the fee recipient's account, P's position and X's position - and restored \
         after the next block. That block holds a batchPlaceOrders whose crossing item fills and \
         then cannot credit its 1% taker fee (the WHOLE transaction reverts, 'batch item 0: \
         msgpack decode error', no logs), and an oracle crash tick that skips one item of each \
         kind: X's stranded bid (its expiry fails after the level detach: SweepItemSkipped kind \
         3, the order stays resting), S's stop (its fill of a fee-charging maker cannot be \
         credited after the flush: AlgoOrderTriggered, AlgoOrderCancelled reason 12, \
         SweepItemSkipped kind 2), A (its liquidation reaches the same maker after writing: \
         rolled back, SweepItemSkipped kind 0, QUARANTINED) and P (its position cannot be read \
         before any checkpoint: SweepItemSkipped kind 0, not quarantined). The next tick passes \
         A over, liquidates P and expires X's bid; A closes itself reduce-only, which ends the \
         quarantine. These are not calls: nothing but this text records the vehicles.",
        None,
    );
}

// ── (j) same-second blocks: several blocks per block.timestamp second, as 0G seals them ────────

mod same_second;

/// The calls `same_second` marks as KEY calls, which `tests::fault_sweep` sweeps whatever the
/// stride.
#[cfg(feature = "fault-inject")]
pub(super) const SAME_SECOND_KEY_CALLS: u64 = same_second::KEY_CALLS;

#[test]
#[ignore = "fixture exporter — PERP_FIXTURE_OUT=<dir> cargo test -p perp-engine --lib \
            fixture_export -- --ignored"]
pub(super) fn fixture_export_same_second() {
    let r = same_second::scenario();
    let shared = r.blocks.windows(2).filter(|w| w[0].timestamp == w[1].timestamp).count();
    assert!(shared >= 30, "blocks sharing a second: {shared}");
    let mut per_second: BTreeMap<u64, usize> = BTreeMap::new();
    for b in &r.blocks {
        *per_second.entry(b.timestamp).or_default() += 1;
    }
    let most = per_second.values().copied().max().unwrap_or(0);
    assert!(most >= 5, "the busiest second holds {most} blocks");
    for (key, at_least) in [
        ("Liquidation.marginType=1", 2),
        ("FundingRateComputed", 3),
        ("AlgoOrderTriggered", 5),
        ("AlgoOrderActivated", 4),
        ("FundingSettled.amount!=0", 3),
    ] {
        assert!(count(&r, key) >= at_least, "same_second: {key} < {at_least}");
    }
    // Every refusal, by reason — the multiset the harness pins. The duplicates: TS-3's same-second
    // resends, the resends at the last valid second of the burst's oldest and youngest signatures
    // and of the bucket-243 pair, the collection's own first order (TS-1); the recv window: a
    // recvWindow-0 order a second late and K1 twice (its marker held, then collected); the
    // refusals after a burn: a cancel of an order already gone and the halted market (TS-3b).
    let mut reverts: BTreeMap<&str, usize> = BTreeMap::new();
    for c in &r.calls {
        if let Some(why) = c.revert.as_deref() {
            *reverts.entry(why).or_default() += 1;
        }
    }
    let dup = |f: &str| format!("{f}: duplicate signature (already submitted)");
    let (place, cancel) = (dup("placeOrderSigned"), dup("cancelOrderSigned"));
    let (algo, algo_cancel) = (dup("placeAlgoOrderSigned"), dup("cancelAlgoOrderSigned"));
    let batch_place = dup("batchPlaceOrdersSigned");
    let batch_cancel = dup("batchCancelOrdersSigned");
    let (to, from) = (dup("transferToPerpSigned"), dup("transferFromPerpSigned"));
    let (lev, mt) = (dup("setLeverageSigned"), dup("setMarginTypeSigned"));
    let want: BTreeMap<&str, usize> = BTreeMap::from([
        (place.as_str(), 7),
        (cancel.as_str(), 5),
        (algo.as_str(), 2),
        (algo_cancel.as_str(), 1),
        (batch_place.as_str(), 1),
        (batch_cancel.as_str(), 1),
        (to.as_str(), 1),
        (from.as_str(), 1),
        (lev.as_str(), 1),
        (mt.as_str(), 1),
        ("placeOrderSigned: timestamp expired (outside recvWindow)", 3),
        ("placeOrderSigned: timestamp is in the future", 1),
        ("cancelOrder: order not found", 1),
        ("placeAlgoOrderSigned: market halted", 1),
        ("placeAlgoOrder: order would immediately trigger", 1),
    ]);
    assert_eq!(reverts, want, "same_second: the refusals");
    eprintln!("same_second: {shared} block pairs share a second, at most {most} a second");
    emit(
        &r,
        "same_second",
        "Several blocks per block.timestamp second (0G's shape). SIG 60: a burst of signed calls \
         in the seen-signature bucket of 3615 (duplicates refused, another clientOrderId / amount \
         / the next second accepted, recvWindow 0, every signed selector, a signed conditional \
         spent on the halted market (TS-3b), five seen-log pages); one signed pair in each clock \
         bucket 242-246, resends of the oldest and youngest burst signatures at their last valid \
         second (duplicates) and of the oldest after it (timestamp expired, its marker held); the \
         burst collected by the signed calls of second 3705 on, whose own markers stay. MID 61: \
         the mid sampler keeps the first best-quote change of second 3601 (price2 10_025 at window \
         3645). FUND 62: the 3660 boundary across five blocks of one second, an early rollover \
         (window 3720 in second 3700). ALGO 63: a stop and two trailing stops of one tag fired in \
         FIFO in second 3645, then a trailing peak moved by a second accepted window of that \
         block-second and two trailing stops of two tags fired by a third. LIQ 64: two \
         liquidations in two blocks of second 3650, a stale re-tick between them. SIDE 65: \
         priceUpdateInterval 15 -> 10 between two pushes of one raw stamp in second 3620, every \
         later push landing its slot (SIDE-1), the epoch settled at 3660.",
        None,
    );
}

// ── (k) v44 scenes: the user and market-wide cancels, the trigger budget ───────────────────────

mod v44_scenes;

/// The calls each v44 scene marks as KEY calls, which `tests::fault_sweep` sweeps whatever the
/// stride: `(cancel_all, market_cancel, trigger_budget)`.
#[cfg(feature = "fault-inject")]
pub(super) const V44_KEY_CALLS: (u64, u64, u64) = (
    v44_scenes::cancel_all::KEY_CALLS,
    v44_scenes::market_cancel::KEY_CALLS,
    v44_scenes::trigger_budget::KEY_CALLS,
);

/// Successful calls of `function` in `r`.
fn ok_calls(r: &Recorder, function: &str) -> usize {
    r.calls
        .iter()
        .filter(|c| c.success && call_name(c.input[..4].try_into().unwrap()) == function)
        .count()
}

/// How many `function` calls of the recording were refused.
fn refused_calls(r: &Recorder, function: &str) -> usize {
    r.calls
        .iter()
        .filter(|c| !c.success && call_name(c.input[..4].try_into().unwrap()) == function)
        .count()
}

#[test]
#[ignore = "fixture exporter — PERP_FIXTURE_OUT=<dir> cargo test -p perp-engine --lib \
            fixture_export -- --ignored"]
pub(super) fn fixture_export_cancel_all() {
    let r = v44_scenes::cancel_all::scenario();
    for (key, want) in [("OrderCancelled.reason=0", 9), ("AlgoOrderCancelled.reason=0", 7)] {
        assert_eq!(count(&r, key), want, "cancel_all: {key}");
    }
    for (function, want) in
        [("cancelAllOrders", 3), ("cancelAllOrdersSigned", 2), ("asSubAccount", 3)]
    {
        assert_eq!(ok_calls(&r, function), want, "cancel_all: successful {function} calls");
    }
    emit(
        &r,
        "cancel_all",
        "v44 V5a, the user cancel-all, on two markets (ids 70 / 71, 0 / 2 decimals, $100, the \
         widest band). A (long 10, CROSSED) holds four M70 book orders - a bid and an ask behind \
         the provider's at the same level, another bid, a reduce-only ask - and five conditionals \
         (a stop-market, a take-profit LIMIT holding a reduce-only slot, a closePosition \
         take-profit, an active and a pending trailing stop), plus a bid on M71: \
         cancelAllOrders(70) cancels the nine with reason 0 and returns (4, 5), leaving M71; \
         again returns (0, 0) and emits nothing; an unknown market is refused; A then sells into \
         the provider's $98 bid. B (short 10) signs cancelAllOrdersSigned with API key 0 and R, \
         an EOA, relays it: (2, 2) - a reduce-only bid, an ask, a stop-market, an active trailing \
         stop; the same bytes again are a duplicate; a signed unknown market is refused after \
         the burn (its resend a duplicate); a signed call with nothing left returns (0, 0), \
         emits nothing and is spent. MS's sub-account cancels its bid and ask through \
         asSubAccount(cancelAllOrders) (2, 0). With M71 HALTED, A's cancelAllOrders(71) still \
         cancels its bid (Q37); then both markets tick at $100 and nothing fires.",
        None,
    );
}

#[test]
#[ignore = "fixture exporter — PERP_FIXTURE_OUT=<dir> cargo test -p perp-engine --lib \
            fixture_export -- --ignored"]
pub(super) fn fixture_export_market_cancel() {
    let r = v44_scenes::market_cancel::scenario();
    for (key, want) in [
        ("MarketOrdersCancelled", 3),
        ("OrderCancelled.reason=13", 313),
        ("AlgoOrderCancelled.reason=13", 4),
    ] {
        assert_eq!(count(&r, key), want, "market_cancel: {key}");
    }
    assert_eq!(ok_calls(&r, "cancelMarketOrders"), 4, "market_cancel: successful calls");
    emit(
        &r,
        "market_cancel",
        "v44 V5b, the market-wide cancel, on two markets (ids 72 / 73, 0 / 2 decimals, $100, the \
         widest band) with a guardian. M72's book: 150 provider asks from $130.00 up (the first \
         best-quote change of their second, so the push before the halt publishes price2 = \
         index + 3%, V1), 150 provider bids from $99.00 down, 10 bids of the other provider \
         behind them at the top 10 levels, a long's reduce-only ask at $140 and its four \
         conditionals (a stop-market, a closePosition take-profit, an active and a pending \
         trailing stop). Refused: on the NORMAL market, on it REDUCE_ONLY, from a stranger, an \
         unknown market. Halted by the guardian, the admin's cancelMarketOrders cancels 256 \
         (asks far to near, then bids far to near; done = false; MarketOrdersCancelled), the \
         guardian's the other 55 and the four conditionals (done = true: the price2 basis is \
         reset), a third returns (0, 0, true) and emits nothing; every order reason 13. After \
         the resume the first push publishes price2 = index, and a taker fills against a new ask. \
         M73 (a bid and an ask) is drained in one call under the GLOBAL halt, then refused once \
         the global status is normal again.",
        None,
    );
}

#[test]
#[ignore = "fixture exporter — PERP_FIXTURE_OUT=<dir> cargo test -p perp-engine --lib \
            fixture_export -- --ignored"]
pub(super) fn fixture_export_trigger_budget() {
    let r = v44_scenes::trigger_budget::scenario();
    for (key, want) in [
        ("AlgoOrderTriggered", 35 + 65 + 5),
        ("AlgoOrderCancelled.reason=6", 65),
        ("Liquidation.marginType=1", 23),
    ] {
        assert_eq!(count(&r, key), want, "trigger_budget: {key}");
    }
    assert_eq!(ok_calls(&r, "drainDeferredWork"), 2, "trigger_budget: the drains");
    emit(
        &r,
        "trigger_budget",
        "v44 V3, the trigger budget of one oracle tick or drain, on two markets (ids 74 / 75, 0 / \
         2 decimals, $100, one 5x tier: 10% maintenance; an empty book, so the $85 crash mark is \
         the index). M74: 35 reduce-only stop-markets of 1 at $90 held by 1x longs of 10 (each \
         fire places a market child that expires unfilled: a PLACING fire) and 22 ISOLATED 5x \
         longs of 1 (under maintenance at $85, solvent; closed by ADL against the provider). The \
         crash tick fires 30 stops and liquidates 20 (50 - 30 placing fires), the rest deferred; \
         the keeper's drainDeferredWork fires the other 5 and liquidates the other 2, returning \
         false. M75: 65 reduce-only stop-markets at $90.01 held by three accounts with no \
         position (32 / 32 / 1, the per-market cap; each fire is a NO-OP spent with reason 6) \
         ahead of 5 real stops at $90 and one underwater long. The crash tick spends 64 no-ops on \
         their own cap, fires no real stop (the walk stops deferred) and liquidates the long on \
         the full 50; the drain spends the 65th no-op and fires the 5 real stops, returning \
         false.",
        None,
    );
}

// ── (l) v45 scene: the isolated-flip fee split ─────────────────────────────────────────────────

mod v45_scenes;

/// The calls the v45 scene marks as KEY calls (every flip, and the later fills its reserves fund),
/// which `tests::fault_sweep` sweeps whatever the stride.
#[cfg(feature = "fault-inject")]
pub(super) const V45_KEY_CALLS: u64 = v45_scenes::flip_fee::KEY_CALLS;

#[test]
#[ignore = "fixture exporter — PERP_FIXTURE_OUT=<dir> cargo test -p perp-engine --lib \
            fixture_export -- --ignored"]
pub(super) fn fixture_export_flip_fee() {
    let r = v45_scenes::flip_fee::scenario();
    for (key, want) in [
        ("Trade", 30),
        ("OrderCancelled", 2),
        ("Liquidation", 0),
        ("PositionChanged.marginType=1", 28),
        ("PositionChanged.marginType=0", 31),
    ] {
        assert_eq!(count(&r, key), want, "flip_fee: {key}");
    }
    emit(
        &r,
        "flip_fee",
        "v45, the isolated-flip fee split (as narrowed after its fourth review: an ISOLATED-only \
         TAKER's flip pays its closing leg's share of the fee from the wallet's headroom, every \
         MAKER keeps v44's split), on markets shaped like the devnet's market 8 (ids 80-83, 0 / 4 \
         decimals, mark $0.0803, 500 ppm maker and taker, every account at 2x). M80 ISOLATED: A \
         buys 3_722 from B's ask (pure opens); then B rests a flip BID of 3_726, S (CROSSED) a \
         BID of 3_726 behind it, and A sells 3_726 IOC. B's maker fill would leave its new 4-unit \
         long 11_002 of margin (v44's split, the whole 149_598 fee), under maintenance: it is \
         cancelled MakerInsolvent (reason 2), as in v44. A's taker flip fills against S: 149_598 \
         (500 ppm of the full 299_197_800), of which the new short's 160_600 margin pays only its \
         pro-rata floor(149_598 x 321_200 / 299_197_800) = 160 and the wallet the other 149_438, \
         leaving 160_440 (before v45 A was refused). M81 CROSSED, C and D, a two-sided flip for \
         contrast: no silo, each wallet pays the whole fee. Both markets tick at $0.0803, nothing \
         is liquidated. M82 ISOLATED (widest band), maker flips at v44's split: E and F open long \
         3_722 from G (silo 149_288_862 after the opening fee) and rest a flip SELL of 7_444; at \
         a ~0.09 mark E transfers its whole wallet out, F all but 200_000; back at 0.0803 G fills \
         each flip (fee 298_876): the silo pays the whole fee - E wallet 0, silo 148_989_986 \
         (M1-capped at its cash); F wallet 50_562, silo 149_139_424. T (with a SELL of 1 resting \
         on M83, wallet 298_876 before) likewise: wallet 149_438, silo 149_139_424; S then buys \
         the 1 on M83, funded in full (wallet 109_288). Taker flips: H and K (long 3_722, no \
         order) keep 149_438 and 199_438 and sell 7_444 IOC into G's bid - H ZERO headroom (silo \
         149_139_424, v44's result, wallet 0), K PARTIAL (the wallet pays 50_000, silo \
         149_189_424, wallet 0). Q (a CROSSED long of 200 on M81) and R (a second SELL of 200, \
         both filled in one walk): maker flips at v44's split. W (long 3_722, a BID of 1 resting \
         on M83, wallet 298_876) sells 7_444 IOC: the reserve of its bid, 40_150 + 8_030 (the fee \
         at the 10% ceiling), is kept back and the wallet pays 101_258 of the closing share (silo \
         149_240_682, wallet 48_180); Q flips back as a taker, cross-exposed: v44's split; S then \
         sells 1 into W's bid, funded in full (wallet 8_030). W then arms a reduce-only \
         STOP_MARKET SELL of 1 on M83, tops up 1 USDC and flips M82 back as a taker: with a \
         conditional armed, v44's split (silo 149_139_424, wallet 810_412). P's crossing GTC \
         SELL of 7_445 leaves 1 to rest: zero headroom, v44's split, its 100_000 left for the \
         rest (lien 40_250). U, on M83 (no minimum notional), rests a far BID of 1 at 0.0700 \
         next to the m8 SELL of 3_726 and S buys it: the maker flip is cancelled \
         MakerInsolvent, as in v44.",
        None,
    );
}

// ── (m) v46 scenes: modify, the signed twins, key scopes, the stale guard, backlog, re-arm ──────

mod v46_scenes;

/// The calls `v46_round` marks as KEY calls, which `tests::fault_sweep` sweeps whatever the
/// stride. (`rearm` is not swept: its vehicle is an engine fault on purpose.)
#[cfg(feature = "fault-inject")]
pub(super) const V46_KEY_CALLS: u64 = v46_scenes::v46_round::KEY_CALLS;

#[test]
#[ignore = "fixture exporter — PERP_FIXTURE_OUT=<dir> cargo test -p perp-engine --lib \
            fixture_export -- --ignored"]
pub(super) fn fixture_export_v46_round() {
    let r = v46_scenes::v46_round::scenario();
    for (key, want) in [
        ("ApiKeyPermissionsSet", 1),
        ("ApiKeyRevoked", 1),
        ("PositionMarginAdjusted", 1),
        ("CrossLiquidationStarted", 1),
        ("CrossLiquidationEnded", 1),
        ("Liquidation", 2),
        ("SweepBacklog", 1),
    ] {
        assert_eq!(count(&r, key), want, "v46_round: {key}");
    }
    for (function, want) in [
        ("modifyOrders", 2),
        ("modifyOrdersSigned", 1),
        ("addPositionMarginSigned", 1),
        ("revokeApiKeySigned", 1),
        ("registerApiKeyWithPermissions", 1),
    ] {
        assert_eq!(ok_calls(&r, function), want, "v46_round: successful {function} calls");
    }
    emit(
        &r,
        "v46_round",
        "v46, the round's new calls and rules, on two markets (ids 90 / 91, 0 / 2 decimals, $100, \
         one 5x tier: 10% maintenance, no fees, no minimum notional). B registers a LEGACY key 0 \
         (registerApiKey: ApiKeyRegistered only), K a SCOPED key 1 \
         (registerApiKeyWithPermissions: permissions 0, markets [90]; ApiKeyRegistered then \
         ApiKeyPermissionsSet at the next log index). C goes CROSSED long 10 on both markets and \
         keeps 420 of its 1_000; B ISOLATED long 2 on M90 at 1x; D ISOLATED long 5 on M91. \
         modifyOrders by A, whose ask a1 LP has filled: STOP_ON_FAILURE over [a1, a2] reverts \
         whole ('cancel item 0: cancelOrder: order not found'); ALLOW_FAILURE over the same \
         records a1 gone (tag 0, reason 1), cancels a2 and places two asks; STOP_ON_FAILURE over \
         [a3] replaces it. Relayed by R: B's modifyOrdersSigned (STOP_ON_FAILURE, the new id \
         keccak256(signature || u32BE(0))), B's addPositionMarginSigned (+5 USDC; its resend a \
         duplicate); K's signed order on M91 refused after the burn ('placeOrder: api key not \
         permitted for this market', its resend a duplicate), on M90 accepted, and its \
         transferFromPerpSigned refused ('api key lacks the transfer permission'); B's key \
         revokes itself, and an order it signed before is refused at the key check. With M91 \
         unpushed for 90 s (stale; getPriceStaleness recorded): D's non-reduce-only bid there is \
         refused (reason 38's text) while its reduce-only ask and an unflagged IOC close of 1 \
         pass; C is refused an order on the FRESH M90 (reason 40's text) and transferFromPerp. \
         M90's crash push ($60; the mark $61.80, the window basis clamped to +3%) runs C's cross \
         episode: the M90 leg is closed first (ADL at the mark), which leaves C below M91's \
         maintenance, and the M91 leg (its mark 105 s old, past 3 intervals) is skipped - \
         SweepBacklog(90, false, 32, 0, ...), the push's last log; C stays flagged \
         (getLiquidationQuarantine recorded: inLiquidation). M91's push then lifts the guard and \
         finishes the episode: the M91 leg closed, CrossLiquidationEnded, no row.",
        None,
    );
}

#[test]
#[ignore = "fixture exporter — PERP_FIXTURE_OUT=<dir> cargo test -p perp-engine --lib \
            fixture_export -- --ignored"]
pub(super) fn fixture_export_rearm() {
    let r = v46_scenes::rearm::scenario();
    for (key, want) in [
        ("SweepItemSkipped.kind=0.quarantined=true", 1),
        ("LiquidationRearmed", 1),
        ("Liquidation", 1),
    ] {
        assert_eq!(count(&r, key), want, "rearm: {key}");
    }
    emit(
        &r,
        "rearm",
        "v46, the liquidation quarantine re-arm, on one ISOLATED market (id 92, 0 / 2 decimals, \
         $100, a 20x tier). A is long 10 at 10x; MK (a 0.1% maker fee) bids 5 at $90, LP 100 at \
         $84. Between two blocks the fee recipient's (the admin's) COMMITTED account record is \
         replaced by the byte 0xc1 (it decodes to 'msgpack decode error') and restored after the \
         next block, as in engine_faults: the $85 crash tick's liquidation of A fills MK's bid \
         and cannot credit its fee after writing, so it is rolled back and QUARANTINED \
         (SweepItemSkipped kind 0, quarantined). getLiquidationQuarantine(A) then returns \
         (false, false, [92]); rearmLiquidation is refused for a stranger, an unknown market, \
         kind 2 and kind 1 (no cross quarantine); the admin's rearmLiquidation(A, 92, 0) emits \
         LiquidationRearmed and the view returns (false, false, []); a repeat is 'position not \
         quarantined'. The next tick liquidates A. These vehicles are not calls: nothing but \
         this text records them.",
        None,
    );
}

// ── (n) v47 scenes: modifyOrder, TP/SL on an entry, positions that end, the batch price update ──

mod v47_scenes;

/// The calls each v47 scene marks as KEY calls, which `tests::fault_sweep` sweeps whatever the
/// stride. (`batch_faults` is not swept: its vehicles are engine faults on purpose.)
#[cfg(feature = "fault-inject")]
pub(super) const V47_MODIFY_ORDER_KEY_CALLS: u64 = v47_scenes::modify_order::KEY_CALLS;
#[cfg(feature = "fault-inject")]
pub(super) const V47_POSITION_END_KEY_CALLS: u64 = v47_scenes::position_end::KEY_CALLS;
#[cfg(feature = "fault-inject")]
pub(super) const V47_POSITION_END_BUDGET_KEY_CALLS: u64 =
    v47_scenes::position_end_budget::KEY_CALLS;
#[cfg(feature = "fault-inject")]
pub(super) const V47_ATTACHED_TPSL_KEY_CALLS: u64 = v47_scenes::attached_tpsl::KEY_CALLS;
#[cfg(feature = "fault-inject")]
pub(super) const V47_ATTACHED_QUANTITY_KEY_CALLS: u64 =
    v47_scenes::attached_quantity::KEY_CALLS;
#[cfg(feature = "fault-inject")]
pub(super) const V47_ATTACHED_LEGS_KEY_CALLS: u64 = v47_scenes::attached_legs::KEY_CALLS;
#[cfg(feature = "fault-inject")]
pub(super) const V47_BATCH_PUSH_KEY_CALLS: u64 = v47_scenes::batch_push::KEY_CALLS;

#[test]
#[ignore = "fixture exporter — PERP_FIXTURE_OUT=<dir> cargo test -p perp-engine --lib \
            fixture_export -- --ignored"]
pub(super) fn fixture_export_modify_order() {
    let r = v47_scenes::modify_order::scenario();
    for (key, want) in [
        ("OrderModified", 23),
        ("OrderTpslAttached", 6),
        ("OrderTpslResolved.outcome=0", 2),
        ("OrderTpslResolved.outcome=4", 1),
        ("OrderCancelled.reason=5", 1),
        ("OrderCancelled.reason=7", 1),
        ("OrderCancelled.reason=9", 1),
        ("OrderExpired.reason=9", 1),
        ("AlgoOrderTriggered", 1),
    ] {
        assert_eq!(count(&r, key), want, "modify_order: {key}");
    }
    for (function, want) in [("modifyOrder", 24), ("modifyOrderSigned", 2), ("asSubAccount", 2)] {
        assert_eq!(ok_calls(&r, function), want, "modify_order: successful {function} calls");
    }
    assert_eq!(refused_calls(&r, "modifyOrder"), 21, "modify_order: refused modifyOrder calls");
    emit(
        &r,
        "modify_order",
        "v47, modifyOrder and modifyOrderSigned, on one market (id 100, 0 / 2 decimals, $100, a 5x \
         tier, 200 / 500 ppm fees, no minimum notional). A's bid a1 (5 at $99, behind and in front \
         of LP's) goes to $98.50 after six refusals that leave it in its place (order not found, \
         not owner, nothing to change, a total of 0, tpslMode 4, a trigger without its bit), comes \
         back to $99 last in the queue, and with 2 filled takes a total of 8 and then of 4 at the \
         same price: it is last each time, and a taker of 4 fills the others first. A total of 2 \
         with 3 filled ends it (OrderCancelled 0; its price, 0, is not looked at). a2 crosses: 2 \
         filled and 3 rest at $101, then a total of 4 at $102 fills it whole, no terminal row. a3 \
         pays the maker rate of its placement (200 ppm), then, once moved, the one set meanwhile \
         (100 ppm); a4, a sell moved under the mark, rests at an assuming price of the mark. a5 \
         carries TP 110 / SL 90: moved to $111 it is refused, its TP is changed to 112 in place \
         (no OrderModified; the next taker fills it before the bid behind it), both are kept in a \
         move, the SL becomes 91 in another, and with the market HALTED a change in place and a \
         move are refused while a total equal to the 2 filled ends it. With a TP of 99 that is \
         refused as well (under the mark of 100, although above the price); with an SL of 92 it \
         logs OrderTpslAttached (112 / 92), OrderCancelled and the two legs at 112 and 92. a6 has \
         both triggers removed (outcome 4) and is then cancelled. a7 (PostOnly) is refused at a \
         crossing price and fills in its old place; a9 (EXPIRE_TAKER) is refused where it would \
         meet A's own ask first, and ended by it (OrderExpired 1 + 3, reason 9) after a fill; a10 \
         (the default mode) cancels that ask (9) and rests. C, long 10: its reduce-only c1 is \
         refused 6 behind its other ask of 6, accepted with 4, cut from 20 to 10 in front of it, \
         and evicted (7) when that ask moves in front. The band is then 4% for one call: A's a11 \
         passes C's reduce-only ask at $95 by and fills C's other one, so the first is evicted \
         (5). Relayed by T: B's (ISOLATED) signed modify that brings TP/SL, its resend a \
         duplicate, one refused after the burn (not owner), one that fills b1 whole (its legs for \
         all 3 it opened). s1, the order of A's sub-account, is refused to A and modified through \
         asSubAccount; the signed form is not allowed there. The push to $97 fires C's limit stop: \
         1 of 4 fills, the rest is moved twice under the conditional's id. After the push to $95, \
         N (long 40 at 5x) is $39.94 short of margin: a total of 8 instead of 10, and a cheaper \
         price, are refused, 7 is accepted. The checkpoint after a modify reads getBookLevel at \
         the price it left and at the one it reached; where orders share a level, T also reads the \
         queue by a call right after it.",
        None,
    );
}

#[test]
#[ignore = "fixture exporter — PERP_FIXTURE_OUT=<dir> cargo test -p perp-engine --lib \
            fixture_export -- --ignored"]
pub(super) fn fixture_export_position_end() {
    let r = v47_scenes::position_end::scenario();
    for (key, want) in [
        ("AlgoOrderCancelled.reason=11", 4 + 3 + 3 + 2),
        ("AlgoOrderCancelled.reason=3", 3 + 2),
        ("AlgoOrderCancelled.reason=6", 1),
        ("AlgoOrderTriggered", 3),
        ("Liquidation.marginType=1", 1),
        ("Liquidation.marginType=0", 1),
        ("SweepBacklog", 2),
    ] {
        assert_eq!(count(&r, key), want, "position_end: {key}");
    }
    assert_eq!(ok_calls(&r, "placeAlgoOrder"), 22, "position_end: the conditionals");
    emit(
        &r,
        "position_end",
        "v47, the conditional orders that end with their position, on two markets (ids 110 / 111, \
         0 / 2 decimals, $100, 5x tiers, no fees). On M110 A (long 10) holds a closePosition stop \
         and take-profit, an activated and a waiting trailing stop and a reduce-only stop of 4, \
         and on M111 a closePosition stop; B (short 10) a closePosition stop, two trailing stops \
         and a reduce-only take-profit; C (long 10) two trailing stops, a closePosition stop and a \
         reduce-only take-profit; D (long 5, ISOLATED 5x) two take-profits and a waiting trailing \
         stop there and a take-profit on M111, E (long 5, CROSSED 5x) a take-profit on each. A \
         sells its 10, B buys 15: AlgoOrderCancelled 11, with no AlgoOrderTriggered, for \
         everything bound to the position, in the order of the owner's list; the fixed-quantity \
         ones and M111's stay. With maxQuantity lowered to 4, a push to $98.90 fires C's activated \
         trailing stop for 4 of 10 and re-arms it as a fixed stop for 6 at $99 (SweepBacklog; it \
         is now the last of C's list); T then buys C's resting ask of 6, and C's three bound ones \
         end in T's call. A is long 3 again with a closePosition stop at $89 and a waiting \
         trailing stop. The push to $87 (mark 87.20) fires A's old reduce-only stop at $90, whose \
         match closes the 3 and ends the two (11): the one at $89 does not fire; B's reduce-only \
         take-profit finds a long and is spent with reason 6; D is liquidated on M110, which \
         cancels its three there with reason 3, the reduce-only one too, and leaves M111's; E's \
         cross liquidation cancels its conditionals on both markets with reason 3.",
        None,
    );
}

#[test]
#[ignore = "fixture exporter — PERP_FIXTURE_OUT=<dir> cargo test -p perp-engine --lib \
            fixture_export -- --ignored"]
pub(super) fn fixture_export_position_end_budget() {
    let r = v47_scenes::position_end_budget::scenario();
    for (key, want) in [
        ("AlgoOrderPlaced", 130 + 5),
        ("AlgoOrderCancelled.reason=11", 4 + 5 + 3),
        ("AlgoOrderTriggered", 1),
        ("AlgoOrderActivated", 0),
    ] {
        assert_eq!(count(&r, key), want, "position_end_budget: {key}");
    }
    emit(
        &r,
        "position_end_budget",
        "v47, a match that ends more positions than it may look at the conditionals of, on one \
         market (id 112, 0 / 2 decimals, $100, a 5x tier, no fees). T (short 5) and G, H (long 1 \
         each) hold 32 stops each, J (long 1) 31: all for a fixed quantity but the last of each \
         list, which is a closePosition stop. K (long 1) has a closePosition stop and a waiting \
         trailing stop, L (long 1) one closePosition stop. T buys the five resting asks in one \
         IOC: six positions end, and the match looks at 128 conditionals at most, the taker's \
         first, then the makers' as it met them, a whole account at a time, the fixed ones counted \
         like the others. AlgoOrderCancelled 11 for the closePosition stops of T, G, H and J; K's \
         two do not fit into the 1 left and stay in getOpenAlgoOrders, and L's stays too, because \
         the match stops at K. T, G, H and J do it once more with 32 conditionals each, J with two \
         closePosition stops: 128 fit, all five end. K and L are long 1 again. L sells its 1: that \
         match ends its old stop (reason 11, no AlgoOrderTriggered). The push to $79 fires K's old \
         stop (AlgoOrderTriggered, then reason 11, nothing placed), the push to $112 reaches the \
         trailing stop's activation price (reason 11 alone); K keeps its 1.",
        None,
    );
}

#[test]
#[ignore = "fixture exporter — PERP_FIXTURE_OUT=<dir> cargo test -p perp-engine --lib \
            fixture_export -- --ignored"]
pub(super) fn fixture_export_attached_tpsl() {
    let r = v47_scenes::attached_tpsl::scenario();
    for (key, want) in [
        ("OrderTpslAttached", 33 + 4),
        ("OrderTpslResolved.outcome=0", 10),
        ("OrderTpslResolved.outcome=1", 1),
        ("OrderTpslResolved.outcome=2", 3),
        ("OrderTpslResolved.outcome=3", 2 + 18 + 1),
        ("OrderTpslResolved.outcome=4", 1),
        ("OrderCancelled.reason=2", 1),
        ("OrderCancelled.reason=9", 1),
        ("AlgoOrderPlaced", 18),
        ("AlgoOrderCancelled.reason=11", 8),
        ("Liquidation.marginType=1", 1),
    ] {
        assert_eq!(count(&r, key), want, "attached_tpsl: {key}");
    }
    for (function, want) in [
        ("placeOrderWithTpsl", 32),
        ("placeOrderWithTpslSigned", 1),
        ("modifyOrder", 5),
    ] {
        assert_eq!(ok_calls(&r, function), want, "attached_tpsl: successful {function} calls");
    }
    for (function, want) in [("placeOrderWithTpsl", 12), ("placeOrderWithTpslSigned", 4)] {
        assert_eq!(refused_calls(&r, function), want, "attached_tpsl: refused {function} calls");
    }
    assert_eq!(refused_calls(&r, "modifyOrder"), 1, "attached_tpsl: one trigger too many");
    emit(
        &r,
        "attached_tpsl",
        "v47, placeOrderWithTpsl and placeOrderWithTpslSigned, on one market (id 120, 0 / 2 \
         decimals, $100, a tick of 5 cents, a 5x tier, no market fees, no minimum notional). A's \
         bid a1 (10 at $99, TP 110, SL 90) rests after ten refusals (no trigger, reduce-only, \
         tick, maxPrice, the side of each trigger; each call also has the mistakes that are judged \
         after its own). T fills 4: getOrderTpsl still returns the pair, and no conditional \
         exists. T fills 6: OrderTpslResolved (0, quantity 10) and the two AlgoOrderPlaced are in \
         T's call. a2 (TP only) is cancelled unfilled (outcome 1); a3 (SL only) is cancelled with \
         2 of 5 filled and arms 2; a4, a market order, and a5, an IOC that fills 2 of 5, arm in \
         their own calls (a5 is EXPIRE_TAKER, and so are its legs: flags 5). Outcome 2, three \
         times: a6 sells into A's own long; a7 had filled 2 before modifyOrder gave it TP/SL; the \
         3 that a9 had filled belong to a position that a10 has closed (its legs end with reason \
         11, a9 goes on until it is cancelled). a8 fills 2, loses its TP/SL (outcome 4), gets \
         others and fills 1: legs for 1. A's sale a13 meets A's a12, 4 of 10 filled: \
         OrderCancelled 9 in the walk, OrderTpslResolved at the end of the match. a15, a FOK for \
         20 over a long of 7, buys 10 from A's own ask and 10 from LP: legs for the 10 it added. \
         cancelAllOrders with a16 filled 2 of 6 and a17, a plain bid that modifyOrder gave a TP: \
         outcome 3 for both and no legs, the four older legs cancelled (0). B's signed ask relayed \
         by T: its resend is a duplicate, another slTriggerPrice under the same signature is \
         refused, and one with a TP on the wrong side is refused after the burn. F, G and H flip \
         from 10 short to 2 long, ISOLATED at 1x with a 1% taker fee of 12 USDC: F, with a plain \
         bid in the book, keeps 198 of margin (v45's split); G, whose bid carries a stop-loss, and \
         H, whose flipping IOC carries a take-profit itself, 188 (the new margin pays it all), and \
         H's leg is for the 2 it opened. C rests 15 entries with two triggers and one with one, \
         next to a stop: 32 conditionals, of which one exists; two more entries, another stop and \
         a trigger for C's plain bid (modifyOrder) are refused, a new trigger for an entry that \
         has two is not. A's a18 has filled 1 of 3. The admin halts the market and cancels all of \
         it: reason 13, outcome 3, a18 included. D (ISOLATED, 5x) is long 1 from d1; at a mark of \
         $84 T's sale meets d1, a fill would put D under its maintenance, and d1 is cancelled with \
         reason 2 and resolves for the 1 at the end of T's match. At $78 D is liquidated: d2 is \
         cancelled (3) with outcome 3, d1's legs with reason 3.",
        None,
    );
}

#[test]
#[ignore = "fixture exporter — PERP_FIXTURE_OUT=<dir> cargo test -p perp-engine --lib \
            fixture_export -- --ignored"]
pub(super) fn fixture_export_attached_quantity() {
    let r = v47_scenes::attached_quantity::scenario();
    for (key, want) in [
        ("OrderTpslAttached", 5),
        ("OrderTpslResolved.outcome=0", 4),
        ("OrderTpslResolved.outcome=2", 1),
        ("AlgoOrderPlaced", 8),
        ("AlgoOrderCancelled.reason=11", 6),
        ("OrderModified", 1),
    ] {
        assert_eq!(count(&r, key), want, "attached_quantity: {key}");
    }
    assert_eq!(ok_calls(&r, "placeOrderWithTpsl"), 5, "attached_quantity: the entries");
    emit(
        &r,
        "attached_quantity",
        "v47, how much the legs of an entry with TP/SL are for: what the entry opened in the \
         position that is open when it ends, at most that position. One market (id 122, 0 / 2 \
         decimals, $100, a 5x tier, no fees). A's bid a1 (6 at $99) fills 3 when it is placed, \
         rests, and fills 1 more; A sells 1 with another order and cancels a1 with 4 of 6 filled: \
         OrderTpslResolved (0, quantity 3). a3 (9 at $98) fills 2, A closes that position, buys 4 \
         with another order, a3 fills 3 more and is moved to $97; cancelled with 5 of 9 filled and \
         A long 7: quantity 3. T buys A's ask a6 (10 at $101): A goes from 7 long to 3 short, the \
         legs of a3 end with reason 11, and then a6 resolves for 3. a7 (8 at $98) buys 5, of which \
         3 close that short (a6's legs end, 11); A buys 4 more and cancels a7: quantity 2. B, \
         short 5, asks for 15 at $101 with TP/SL (b2) and buys 10 of it with a FOK: its position \
         is what it was, and b2, cancelled with 10 of 15 filled, resolves with outcome 2.",
        None,
    );
}

#[test]
#[ignore = "fixture exporter — PERP_FIXTURE_OUT=<dir> cargo test -p perp-engine --lib \
            fixture_export -- --ignored"]
pub(super) fn fixture_export_attached_legs() {
    let r = v47_scenes::attached_legs::scenario();
    for (key, want) in [
        ("OrderTpslResolved.outcome=0", 8),
        ("AlgoOrderPlaced", 16),
        ("AlgoOrderTriggered", 10),
        ("AlgoOrderReduced", 3),
        ("AlgoOrderCancelled.reason=11", 1),
        ("AlgoOrderCancelled.reason=14", 3),
        ("AlgoOrderCancelled.reason=0", 1),
        ("OrderExpired.reason=0", 4),
        ("SweepBacklog", 2),
    ] {
        assert_eq!(count(&r, key), want, "attached_legs: {key}");
    }
    emit(
        &r,
        "attached_legs",
        "v47, the legs of entries with TP/SL (placeOrderWithTpsl) after they exist, on one market \
         (id 121, 0 / 2 decimals, $100, a 5x tier, no fees). The push to $110 fires A's \
         take-profit, which closes all of its 10: the stop-loss ends in that match \
         (AlgoOrderCancelled 11); and the stop-loss of B, a short, which closes the 10 it is for \
         and leaves 5 others: the take-profit ends after it (14). At $90 C's stop-loss meets bids \
         for 4 of its 10: OrderExpired 4 + 6, it is spent, and AlgoOrderReduced cuts the \
         take-profit to 6. With maxQuantity lowered to 6 the push to $88 fires D's stop-loss for 6 \
         of 10; it is re-armed for 4 with no event of its own (getAlgoOrder), the take-profit is \
         cut to 4 (AlgoOrderReduced), SweepBacklog says that work is left, and drainDeferredWork \
         fires the 4: reason 14, D's 2 other contracts stay. A enters again (10, TP 94, SL 80) and \
         sells 7 by hand: at a mark of $94.50 the take-profit sells 2 of the 3 left, and the \
         stop-loss is cut to 8 with 1 contract open. C cancels the take-profit of its second pair \
         (0); the stop-loss stays. At $80 there are 4 bids for three stop-losses: A's closes its \
         1, C's fills 3 of 4 and has no other leg, D's fills nothing and leaves its take-profit at \
         4. B's second entry, an ask at $105 with a take-profit at $103, is accepted with the mark \
         at $98.50; T fills it, the leg is due when it is created and fires in the next push, and \
         the stop-loss ends with 14.",
        None,
    );
}

#[test]
#[ignore = "fixture exporter — PERP_FIXTURE_OUT=<dir> cargo test -p perp-engine --lib \
            fixture_export -- --ignored"]
pub(super) fn fixture_export_batch_push() {
    let r = v47_scenes::batch_push::scenario();
    for (key, want) in [
        ("MarkPriceUpdated", 6 + 5 + 1 + 3 + 2 + 5 + 1 + 5 + 5),
        ("IndexPriceStepSkipped.stage=0", 3),
        ("FundingRateComputed", 2),
        ("AlgoOrderTriggered", 3),
        ("CrossLiquidationStarted", 3),
        ("CrossLiquidationEnded", 3),
        ("Liquidation.marginType=0", 6),
        ("Liquidation.marginType=1", 1),
        ("SweepBacklog", 1 + 2),
    ] {
        assert_eq!(count(&r, key), want, "batch_push: {key}");
    }
    for (function, want) in [("updateIndexPrices", 10), ("updateIndexPrice", 1)] {
        assert_eq!(ok_calls(&r, function), want, "batch_push: successful {function} calls");
    }
    assert_eq!(refused_calls(&r, "updateIndexPrices"), 7, "batch_push: refused rounds");
    emit(
        &r,
        "batch_push",
        "v47, updateIndexPrices over six markets (ids 130 to 135, 0 / 2 decimals, $100, 5x tiers, \
         no fees; 15 s windows, 30 s on M133; funding every 60 s on M132 and M133, interest 500). \
         H (CROSSED) is long 10 on M130 and short 10 on M131, S (CROSSED) long 10 on both with a \
         stop on M131, L (ISOLATED) long 5 on M130, K (CROSSED) long 10 on M132 and on M134, N \
         (CROSSED) long 10 on M133 and on M134, T long 5 on M135 with a stop. One round takes M130 \
         and M131 to $70: five MarkPriceUpdated (M133's window is not newer: no row), then S's \
         stop on M131, then L's liquidation on M130. H is not touched and S keeps its M130 leg; on \
         a copy of the chain, not in this file, the two prices in single pushes liquidate H, and \
         the same round without the stop liquidates S. Seven refused rounds (not the oracle, 0 and \
         17 markets, different lengths, descending, a duplicate, 61 s ahead) and one at an old \
         window, a silent no-op. With M135 HALTED and M131 pushed alone first, a round of seven \
         items: IndexPriceStepSkipped stage 0 for M130 (price 0), M132 (above maxPrice) and 999 \
         (unknown), nothing for M131, marks for M133 and M134, and M135's frozen mark with its new \
         index. The resend with other prices writes M130 and M132 only, the next one nothing. At + \
         60 s M135 is open again and M134 is missing: both funding epochs end (FundingRateComputed \
         after its market's MarkPriceUpdated), T's stop fires for 3 of 5 (maxQuantity is 3 there \
         now), and K's episode, begun by M132 at $62, closes K's M134 leg at that market's old \
         mark; the round ends with M135's SweepBacklog (work left). At + 75 s a round of M135 \
         alone, HALTED again: its mark stays at 72.10, and the 2 that T's stop at $90 still has to \
         sell are not sold. At + 90 s, open again, the stop fires for them, M134 is missing again \
         and M133 falls to $61: N's M133 leg is closed, its M134 leg (a mark 60 s old, past 3 \
         intervals) is not: SweepBacklog bit 5 for M133, N stays in liquidation, and a second row \
         clears M135's. At + 165 s an order on M134 is refused (stale price); a round stamped + \
         105 s with M134 in it and M131 at $110 runs H's episode in M130's sweep, which closes \
         M130 and then M131, both at marks 60 s old that this call computed, then finishes N's on \
         M134; the same order is accepted.",
        None,
    );
}

#[test]
#[ignore = "fixture exporter — PERP_FIXTURE_OUT=<dir> cargo test -p perp-engine --lib \
            fixture_export -- --ignored"]
pub(super) fn fixture_export_batch_faults() {
    let r = v47_scenes::batch_faults::scenario();
    for (key, want) in [
        ("IndexPriceStepSkipped.stage=0", 1),
        ("IndexPriceStepSkipped.stage=1", 1),
        ("IndexPriceStepSkipped.stage=2", 1),
        ("SweepItemSkipped.kind=1.quarantined=true", 1),
        ("OrderCancelled.reason=3", 1),
        ("OrderTpslResolved.outcome=0", 1),
        ("LiquidationRearmed", 1),
        ("Liquidation", 2),
    ] {
        assert_eq!(count(&r, key), want, "batch_faults: {key}");
    }
    assert_eq!(ok_calls(&r, "updateIndexPrices"), 5, "batch_faults: the rounds");
    emit(
        &r,
        "batch_faults",
        "v47, a round of updateIndexPrices with an engine fault in each stage, on four markets \
         (ids 140 to 143, 0 / 2 decimals, $100, 5x tiers, no fees). A (CROSSED) is long 10 on M141 \
         with a stop at $90 and long 11 on M143, 1 of them from an entry with TP/SL of which 3 \
         still rest; B (ISOLATED) is long 5 on M142 with a stop for 2. Between two blocks three \
         COMMITTED records are replaced by the byte 0xc1 and restored after the next block, as in \
         engine_faults: M140's premium accumulator, M141's list of stop prices, M142's list of \
         accounts. In that block a single push of M141 reverts whole ('corrupt trigger-price list \
         blob'), and the round to $80 succeeds: IndexPriceStepSkipped stage 0 for M140 (no price), \
         the marks of the other three, stage 1 for M141 (A's stop does not run), B's stop on M142 \
         and stage 2 for M142 (B, under its maintenance, is not looked at), and on M143 A's \
         episode, which meets M141's list, is rolled back and quarantines A (SweepItemSkipped kind \
         1). M141 still takes an order that opens. Then, with the records restored: the same round \
         again writes M140 alone; getLiquidationQuarantine(A) is (false, true, []); T's sale on \
         M143 meets A's entry, which is cancelled with reason 3 and resolves with outcome 0 for \
         the 1 at the end of T's match. The next round fires A's stop on M141 and liquidates B, \
         and passes A over; rearmLiquidation(A, M143, 1) by the admin, and the round after it \
         liquidates A, legs included (3). The vehicles are not calls: nothing but this text \
         records them.",
        None,
    );
}
