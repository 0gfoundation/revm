//! **Freeze round S1** (`docs/perpdex-freeze-round-spec.md`), through the full call shell:
//!
//! * **D1 — market default fee rates.** Each market carries ONE default maker and ONE default taker
//!   rate (`setMarketFeeRates`, admin or market manager, `0..=5_000` ppm; `getMarketFeeRates`).
//!   The rate a fill charges is merged PER FIELD (F3 / Q5): an account's own `setUserFeeRates`
//!   rate when it is non-zero, else the market's — on every path that takes or rests (plain,
//!   batch item, fired conditional, fired trailing stop, a crossing GTC's deferred remainder, a
//!   sub-account's inherited 0 / 0), with the liquidation close's waiver and the resting snapshot
//!   unchanged. `getEffectiveFeeRates` reports the merge.
//! * **D5 — the fee recipient.** `setFeeRecipient` (admin; 0 = follow the admin) moves every fee
//!   credited afterwards to that account (`getFeeRecipient` reads `(stored, effective)`); it
//!   refuses this precompile and the current or pending vault, and the vault calls refuse it back.
//!   The recipient is resolved once per match, PRE-WRITE (Q35), so with no recipient at all both
//!   fee paths refuse cleanly with the old text (batch reason 31).
//!
//! The market is `fee_spec`'s: base 0 / price 6 decimals, tick 1, step 1, so a fill of `q` at `p`
//! has notional `n = p·q` micro-USDC and a fee is `floor(n · ppm / 1e6)`.

use alloy_sol_types::{SolCall, SolEvent};
use context::{BlockEnv, CfgEnv, Context, ContextTr, Journal, JournalTr, TxEnv};
use database::InMemoryDB;
use primitives::{address, hardfork::SpecId, Address, FixedBytes, U256};

use crate::batch::{PerpBatchReason, BATCH_STATUS_RECORD_LEN};
use crate::call::PerpOutput;
use crate::host::PerpHost;
use crate::interface::IPerpDex::{
    acceptAdminCall, addMarketCall, asSubAccountCall, batchPlaceOrdersCall, createSubAccountCall,
    depositInsuranceFundCall, getEffectiveFeeRatesCall, getFeeRecipientCall,
    getMarketFeeRatesCall, getUserFeeRatesCall, initVaultCall, placeAlgoOrderCall,
    placeOrderCall, proposeVaultChangeCall, setFeeRecipientCall, setMarketFeeRatesCall,
    setMaxMakerRebateCall, setUserFeeRatesCall, transferAdminCall, updateIndexPriceCall,
    updateMarketCall, AdminTransferred, FeeRecipientUpdated, Liquidation, MarketFeeRatesUpdated,
    PlaceItem, Trade,
};
use crate::tests::test_vault::{deploy_test_vault_code, TEST_VAULT, TEST_VAULT_CODE};
use crate::types::{
    derive_sub_account, AccountUpdateReason, MarginTiers, Market, PerpPosition,
    ADMIN_DELAY_EXPIRY_SECS, ADMIN_DELAY_SECS,
};
use crate::{run_perp_dex_call, storage, PERP_DEX_ADDRESS};

type TestCtx = Context<BlockEnv, TxEnv, CfgEnv, InMemoryDB, Journal<InMemoryDB>, ()>;

/// The taker in most scenarios.
const ALICE: Address = address!("1111111111111111111111111111111111111111");
/// Makers.
const BOB: Address = address!("2222222222222222222222222222222222222222");
const CAROL: Address = address!("3333333333333333333333333333333333333333");
const DAVE: Address = address!("4444444444444444444444444444444444444444");
const ADMIN: Address = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
const MANAGER: Address = address!("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
const STRANGER: Address = address!("cccccccccccccccccccccccccccccccccccccccc");
/// The separately set fee recipient.
const SINK: Address = address!("5151515151515151515151515151515151515151");
/// The admin a handover moves to.
const NEXT_ADMIN: Address = address!("6666666666666666666666666666666666666666");
/// A deployed contract a vault change may propose.
const NEW_VAULT: Address = address!("5afe00000000000000000000000000000000beef");
const MARKET_ID: u64 = 1;
/// $100.000000 at price_decimals 6.
const MARK: u64 = 100_000_000;
const WALLET: i64 = 1_000_000_000_000_000;
const GAS: u64 = 30_000_000;

const BUY: u8 = 0;
const SELL: u8 = 1;
const LIMIT: u8 = 0;
const MKT: u8 = 1;
const GTC: u8 = 0;

/// The devnet provisioning (F1): maker 0.02%, taker 0.05%.
const M_MAKER: u64 = 200;
const M_TAKER: u64 = 500;

const E_NOT_ROLE: &str = "not authorised: caller is not admin or market manager";
const E_NOT_ADMIN: &str = "not authorised: caller is not admin";
const E_NO_ADMIN: &str = "not authorised: admin not initialised";
const E_TAKER_MAX: &str = "setMarketFeeRates: taker fee exceeds 5000 ppm (0.5%)";
const E_MAKER_MAX: &str = "setMarketFeeRates: maker fee exceeds 5000 ppm (0.5%)";
const E_SET_UNKNOWN: &str = "setMarketFeeRates: unknown market";
const E_BAD_RECIPIENT: &str = "setFeeRecipient: invalid recipient address";
const E_NO_RECIPIENT: &str = "placeOrder: fee recipient not initialised";

// ── Fixture ──────────────────────────────────────────────────────────────────────────────────

fn make_ctx() -> TestCtx {
    crate::margin::margin_type::test_gate::isolated_by_default();
    let mut ctx: TestCtx = Context::new(InMemoryDB::default(), SpecId::CANCUN);
    for a in [PERP_DEX_ADDRESS, ALICE, BOB, CAROL, DAVE, ADMIN, MANAGER, STRANGER, SINK, NEXT_ADMIN]
    {
        JournalTr::load_account(ctx.journal_mut(), a).unwrap();
    }
    ctx
}

/// `fee_spec`'s world: the admin, MANAGER as market manager, market 1 at a $100 mark with NO
/// default rates yet, a $1e9 perp wallet for ALICE, BOB, CAROL and DAVE, and EMPTY admin / SINK
/// wallets, so every unit either holds afterwards is a fee. Incidental logs discarded.
fn fresh() -> TestCtx {
    let mut ctx = make_ctx();
    storage::save_admin(&mut ctx, ADMIN).unwrap();
    // Oracle-only price pushes (v44 V2b): the admin is this fixture's oracle too.
    storage::save_oracle(&mut ctx, ADMIN).unwrap();
    storage::save_market_manager(&mut ctx, MANAGER).unwrap();
    crate::tests::save_live_market(
        &mut ctx,
        &Market {
            market_id: MARKET_ID,
            base_decimals: 0,
            price_decimals: 6,
            tick_size: 1,
            step_size: 1,
            min_quantity: 1,
            max_quantity: 1_000_000,
            max_price: 1_000_000_000_000,
            price_update_interval: 15,
            status: 0,
            funding_interval: 0,
            interest_rate: 0,
            liquidation_fee_rate_bps: 0,
            price_band_bps: 0,
            mark_price: 0,
            tiers: MarginTiers::default(),
            basis_mode: 0,
            deferred_work: 0,
            cumulative_funding_index: 0,
            maker_fee_ppm: 0,
            taker_fee_ppm: 0,
            min_notional: 0,
            mark_ts: 0,
        },
    )
    .unwrap();
    storage::save_mark_price(&mut ctx, MARKET_ID, MARK).unwrap();
    for u in [ALICE, BOB, CAROL, DAVE] {
        set_wallet(&mut ctx, u, WALLET);
    }
    let _ = take_logs(&mut ctx);
    ctx
}

/// [`fresh`] with market 1 at the devnet rates (`setMarketFeeRates(1, 200, 500)` by the manager).
fn fresh_priced() -> TestCtx {
    let mut ctx = fresh();
    set_market(&mut ctx, M_MAKER, M_TAKER);
    ctx
}

fn set_wallet(ctx: &mut TestCtx, user: Address, perp: i64) {
    let mut a = storage::load_account(ctx, user).unwrap();
    a.perp_wallet_balance = i128::from(perp);
    storage::save_account(ctx, user, a, AccountUpdateReason::Adjustment).unwrap();
}

/// Seeds `user` with `amount` contracts entered at the $100 mark, off-book.
fn seed_pos(ctx: &mut TestCtx, user: Address, amount: i64, leverage: u64) {
    storage::save_position(
        ctx,
        user,
        MARKET_ID,
        &PerpPosition {
            amount,
            v_quote_balance: -amount * MARK as i64,
            margin: amount.abs() * MARK as i64 / leverage as i64,
            leverage,
            ..crate::margin::margin_type::never_set_position()
        },
        AccountUpdateReason::Adjustment,
    )
    .unwrap();
    let _ = take_logs(ctx);
}

/// Gives `addr` contract code (what the vault calls check).
fn deploy(ctx: &mut TestCtx, addr: Address) {
    let j = ctx.journal_mut();
    j.load_account(addr).unwrap();
    j.set_code(addr, state::Bytecode::new_raw(TEST_VAULT_CODE.to_vec().into()));
}

// ── Shell helpers ────────────────────────────────────────────────────────────────────────────

fn take_logs(ctx: &mut TestCtx) -> Vec<primitives::Log> {
    JournalTr::take_logs(ctx.journal_mut())
}

fn revert_reason(out: &PerpOutput) -> String {
    crate::tests::test_vault::reason(out)
}

fn call(ctx: &mut TestCtx, caller: Address, input: &[u8], is_static: bool) -> PerpOutput {
    run_perp_dex_call(input, GAS, caller, U256::ZERO, is_static, ctx).expect("no hard failure")
}

/// One SUCCESSFUL shell call; returns the output and exactly this call's logs.
fn ok(ctx: &mut TestCtx, caller: Address, input: &[u8]) -> (PerpOutput, Vec<primitives::Log>) {
    let _ = take_logs(ctx);
    let out = call(ctx, caller, input, false);
    assert!(!out.reverted, "unexpected revert: {}", revert_reason(&out));
    (out, take_logs(ctx))
}

/// A REJECTED shell call: the exact reason, no perp write, no log.
fn rejected(ctx: &mut TestCtx, caller: Address, input: &[u8], expect: &str) {
    let _ = take_logs(ctx);
    let writes = ctx.perp_write_count();
    let out = call(ctx, caller, input, false);
    assert!(out.reverted, "expected the revert `{expect}`, but the call SUCCEEDED");
    assert_eq!(revert_reason(&out), expect);
    assert_eq!(ctx.perp_write_count(), writes, "[{expect}] the rejected call wrote perp state");
    assert!(take_logs(ctx).is_empty(), "[{expect}] the rejected call logged");
}

/// A static view: `Ok(return bytes)` or `Err(reason)`; always the 5_000 scalar-getter tier.
fn view(ctx: &mut TestCtx, input: &[u8]) -> Result<primitives::Bytes, String> {
    let out = call(ctx, STRANGER, input, true);
    assert_eq!(out.gas_used, 5_000, "the scalar-getter tier");
    if out.reverted {
        return Err(revert_reason(&out));
    }
    Ok(out.bytes)
}

fn evs<E: SolEvent>(logs: &[primitives::Log]) -> Vec<E> {
    logs.iter()
        .filter(|log| log.data.topics().first() == Some(&E::SIGNATURE_HASH))
        .map(|log| E::decode_raw_log(log.data.topics(), &log.data.data).unwrap())
        .collect()
}

fn place(side: u8, price: u64, qty: u64, order_type: u8) -> Vec<u8> {
    placeOrderCall {
        marketId: MARKET_ID,
        side,
        price,
        quantity: qty,
        orderType: order_type,
        tif: GTC,
        clientOrderId: FixedBytes::default(),
        flags: 0,
    }
    .abi_encode()
}

/// A resting GTC that crossed nothing.
fn rest(ctx: &mut TestCtx, user: Address, side: u8, price: u64, qty: u64) {
    let (_, logs) = ok(ctx, user, &place(side, price, qty, LIMIT));
    assert!(evs::<Trade>(&logs).is_empty(), "{user} {side}@{price} traded while resting");
}

/// A market order; returns its `Trade` rows.
fn take(ctx: &mut TestCtx, user: Address, side: u8, qty: u64) -> Vec<Trade> {
    let (_, logs) = ok(ctx, user, &place(side, 0, qty, MKT));
    evs::<Trade>(&logs)
}

/// `(taker, maker, takerFee, makerFee)` of each `Trade`.
fn fees(trades: &[Trade]) -> Vec<(Address, Address, u64, i64)> {
    trades.iter().map(|t| (t.taker, t.maker, t.takerFee, t.makerFee)).collect()
}

fn market_input(market_id: u64, maker: u64, taker: u64) -> Vec<u8> {
    setMarketFeeRatesCall { marketId: market_id, makerFeePpm: maker, takerFeePpm: taker }
        .abi_encode()
}

/// `setMarketFeeRates(1, maker, taker)` by the market manager.
fn set_market(ctx: &mut TestCtx, maker: u64, taker: u64) {
    ok(ctx, MANAGER, &market_input(MARKET_ID, maker, taker));
}

/// `setUserFeeRates` by the admin, raising `R` first when the maker rate is a rebate.
fn set_fees(ctx: &mut TestCtx, user: Address, maker: i64, taker: u64) {
    if maker < 0 {
        ok(ctx, ADMIN, &setMaxMakerRebateCall { maxMakerRebatePpm: maker.unsigned_abs() }.abi_encode());
    }
    ok(ctx, ADMIN, &setUserFeeRatesCall { user, makerFeePpm: maker, takerFeePpm: taker }.abi_encode());
}

fn market_rates(ctx: &mut TestCtx, market_id: u64) -> Result<(u64, u64), String> {
    view(ctx, &getMarketFeeRatesCall { marketId: market_id }.abi_encode()).map(|b| {
        let r = getMarketFeeRatesCall::abi_decode_returns(&b).unwrap();
        (r.makerFeePpm, r.takerFeePpm)
    })
}

fn effective(ctx: &mut TestCtx, user: Address, market_id: u64) -> Result<(i64, u64), String> {
    view(ctx, &getEffectiveFeeRatesCall { user, marketId: market_id }.abi_encode()).map(|b| {
        let r = getEffectiveFeeRatesCall::abi_decode_returns(&b).unwrap();
        (r.makerFeePpm, r.takerFeePpm)
    })
}

fn own_rates(ctx: &mut TestCtx, user: Address) -> (i64, u64) {
    let b = view(ctx, &getUserFeeRatesCall { user }.abi_encode()).unwrap();
    let r = getUserFeeRatesCall::abi_decode_returns(&b).unwrap();
    (r.makerFeePpm, r.takerFeePpm)
}

/// `getFeeRecipient()` as `(stored, effective)`.
fn recipient(ctx: &mut TestCtx) -> (Address, Address) {
    let b = view(ctx, &getFeeRecipientCall {}.abi_encode()).unwrap();
    let r = getFeeRecipientCall::abi_decode_returns(&b).unwrap();
    (r.stored, r.effective)
}

/// `setFeeRecipient(r)` by the admin; returns the one `FeeRecipientUpdated` as `(previous, new)`.
fn set_recipient(ctx: &mut TestCtx, r: Address) -> (Address, Address) {
    let (out, logs) = ok(ctx, ADMIN, &setFeeRecipientCall { recipient: r }.abi_encode());
    assert_eq!(out.gas_used, 30_000, "the flat setFeeRecipient price");
    assert!(out.bytes.is_empty());
    assert_eq!(logs.len(), 1, "exactly the FeeRecipientUpdated row");
    let e = &evs::<FeeRecipientUpdated>(&logs)[0];
    (e.previousRecipient, e.newRecipient)
}

/// The oracle tick, through the shell, at `ts = 31`. It must SUCCEED.
fn tick(ctx: &mut TestCtx, index: u64) -> Vec<primitives::Log> {
    let input =
        updateIndexPriceCall { marketId: MARKET_ID, indexPrice: index, timestamp: 31 }.abi_encode();
    ok(ctx, ADMIN, &input).1
}

fn notional(p: u64, q: u64) -> u64 {
    p * q
}

/// `floor(n · ppm / 1e6)`.
fn fee(n: u64, ppm: u64) -> u64 {
    (n as u128 * ppm as u128 / 1_000_000) as u64
}

/// Three maker levels a `taker_side` order crosses, touch first, each `5_000` off a round price.
fn levels(taker_side: u8) -> [u64; 3] {
    if taker_side == BUY {
        [MARK + 5_000, MARK + 15_000, MARK + 25_000]
    } else {
        [MARK - 5_000, MARK - 15_000, MARK - 25_000]
    }
}

fn wallet(ctx: &mut TestCtx, user: Address) -> i128 {
    storage::load_account(ctx, user).unwrap().perp_wallet_balance
}

fn position(ctx: &mut TestCtx, user: Address) -> PerpPosition {
    storage::load_position(ctx, user, MARKET_ID).unwrap()
}

/// The gross perp wallet `wb = wallet + this market's silo` — what a fee moves and an opening
/// margin draw does not.
fn wb(ctx: &mut TestCtx, user: Address) -> i128 {
    wallet(ctx, user) + i128::from(position(ctx, user).margin)
}

fn fee_total(ctx: &mut TestCtx) -> u128 {
    storage::load_market_fee_total(ctx, MARKET_ID).unwrap()
}

const PARTIES: [Address; 7] = [ALICE, BOB, CAROL, DAVE, ADMIN, SINK, NEXT_ADMIN];

/// `Σ wb` over every party plus the insurance fund — constant across a match that only opens.
fn money(ctx: &mut TestCtx) -> i128 {
    PARTIES.map(|u| wb(ctx, u)).into_iter().sum::<i128>() + storage::load_insurance_fund(ctx).unwrap()
}

/// Every party's `wb`, the fee total and [`money`] before an act.
struct Before {
    wb: [i128; 7],
    fee_total: u128,
    money: i128,
}

fn before(ctx: &mut TestCtx) -> Before {
    Before { wb: PARTIES.map(|u| wb(ctx, u)), fee_total: fee_total(ctx), money: money(ctx) }
}

impl Before {
    /// `Δwb` of `user`.
    fn delta(&self, ctx: &mut TestCtx, user: Address) -> i128 {
        let i = PARTIES.iter().position(|p| *p == user).unwrap();
        wb(ctx, user) - self.wb[i]
    }

    /// `Δwb` per party, in [`PARTIES`] order.
    fn deltas(&self, ctx: &mut TestCtx) -> [i128; 7] {
        let now = PARTIES.map(|u| wb(ctx, u));
        core::array::from_fn(|i| now[i] - self.wb[i])
    }

    /// The fee total grew by `by`, and no unit was created or destroyed.
    fn conserved_with_fees(&self, ctx: &mut TestCtx, by: u64) {
        assert_eq!(fee_total(ctx) - self.fee_total, u128::from(by), "Δ fee total");
        assert_eq!(money(ctx), self.money, "conservation");
    }
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// D1 — the setter and the getters
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// Q4 / Q7: `addMarket` writes 0 / 0 and no rate of its own; `setMarketFeeRates` stores them in the
/// `Market` blob; `updateMarket` and an oracle tick (both read-modify-write the blob) keep them.
#[test]
fn a_new_market_starts_at_zero_rates_and_its_other_writers_keep_them() {
    let mut ctx = fresh();
    let add = addMarketCall {
        marketId: 2,
        baseDecimals: 0,
        priceDecimals: 6,
        tickSize: 1,
        stepSize: 1,
        minQuantity: 1,
        maxQuantity: 1_000_000,
        maxPrice: 1_000_000_000_000,
        priceUpdateInterval: 15,
        fundingInterval: 0,
        interestRate: 0,
        liquidationFeeRateBps: 0,
        initialMarkPrice: MARK,
        priceBandBps: 0,
    };
    let (_, logs) = ok(&mut ctx, MANAGER, &add.abi_encode());
    assert!(evs::<MarketFeeRatesUpdated>(&logs).is_empty(), "addMarket sets no rate");
    assert_eq!(market_rates(&mut ctx, 2), Ok((0, 0)));
    let m = storage::load_market(&mut ctx, 2).unwrap().unwrap();
    assert_eq!((m.maker_fee_ppm, m.taker_fee_ppm), (0, 0));

    ok(&mut ctx, MANAGER, &market_input(2, M_MAKER, M_TAKER));
    let update = updateMarketCall {
        marketId: 2,
        tickSize: 1,
        stepSize: 1,
        minQuantity: 1,
        maxQuantity: 1_000_000,
        maxPrice: 1_000_000_000_000,
        priceUpdateInterval: 30,
        fundingInterval: 0,
        interestRate: 0,
        liquidationFeeRateBps: 0,
        priceBandBps: 0,
    };
    ok(&mut ctx, MANAGER, &update.abi_encode());
    let input = updateIndexPriceCall { marketId: 2, indexPrice: MARK + 1, timestamp: 31 };
    ok(&mut ctx, ADMIN, &input.abi_encode());
    let m = storage::load_market(&mut ctx, 2).unwrap().unwrap();
    assert_eq!(m.price_update_interval, 30, "updateMarket applied");
    assert_eq!((m.maker_fee_ppm, m.taker_fee_ppm), (200, 500), "and kept the rates");
    assert_eq!(market_rates(&mut ctx, 2), Ok((M_MAKER, M_TAKER)));
}

/// §3: calldata → the role (admin or market manager, Q2) → the taker rate → the maker rate (each
/// `≤ 5_000`, Q3) → the market; every refusal write-free and silent. Both ends inclusive; every
/// success emits `MarketFeeRatesUpdated(id, maker, taker, caller)`, an unchanged value included
/// (Q8), at the flat 50_000 (Q9).
#[test]
fn set_market_fee_rates_is_role_gated_bounded_and_refuses_in_the_spec_order() {
    let mut ctx = fresh();
    let sel = setMarketFeeRatesCall::SELECTOR;
    for caller in [ADMIN, STRANGER] {
        rejected(&mut ctx, caller, &sel, "setMarketFeeRates: invalid calldata");
    }
    for caller in [STRANGER, ALICE, SINK, Address::ZERO] {
        rejected(&mut ctx, caller, &market_input(MARKET_ID, 200, 500), E_NOT_ROLE);
        rejected(&mut ctx, caller, &market_input(99, 9_999, 9_999), E_NOT_ROLE);
    }
    // The taker bound first, then the maker bound, both before the market.
    rejected(&mut ctx, ADMIN, &market_input(99, 5_001, 5_001), E_TAKER_MAX);
    rejected(&mut ctx, MANAGER, &market_input(MARKET_ID, 5_001, 5_001), E_TAKER_MAX);
    rejected(&mut ctx, ADMIN, &market_input(MARKET_ID, 0, u64::MAX), E_TAKER_MAX);
    rejected(&mut ctx, ADMIN, &market_input(99, 5_001, 5_000), E_MAKER_MAX);
    rejected(&mut ctx, MANAGER, &market_input(MARKET_ID, u64::MAX, 0), E_MAKER_MAX);
    rejected(&mut ctx, ADMIN, &market_input(99, 5_000, 5_000), E_SET_UNKNOWN);
    rejected(&mut ctx, MANAGER, &market_input(0, 0, 0), E_SET_UNKNOWN);
    assert_eq!(market_rates(&mut ctx, MARKET_ID), Ok((0, 0)), "nothing landed");

    for (caller, maker, taker) in [
        (ADMIN, 5_000, 5_000),
        (MANAGER, 0, 0),
        (MANAGER, 0, 0),
        (MANAGER, M_MAKER, M_TAKER),
        (ADMIN, M_MAKER, M_TAKER),
    ] {
        let (out, logs) = ok(&mut ctx, caller, &market_input(MARKET_ID, maker, taker));
        assert_eq!(out.gas_used, 50_000);
        assert!(out.bytes.is_empty());
        assert_eq!(logs.len(), 1, "exactly the MarketFeeRatesUpdated row");
        let e = &evs::<MarketFeeRatesUpdated>(&logs)[0];
        assert_eq!((e.marketId, e.makerFeePpm, e.takerFeePpm, e.by), (MARKET_ID, maker, taker, caller));
        assert_eq!(market_rates(&mut ctx, MARKET_ID), Ok((maker, taker)));
    }
    // Revoking the manager revokes its power over the rates.
    storage::save_market_manager(&mut ctx, Address::ZERO).unwrap();
    rejected(&mut ctx, MANAGER, &market_input(MARKET_ID, 1, 1), E_NOT_ROLE);
    // With no admin at all.
    let mut bare = make_ctx();
    rejected(&mut bare, ADMIN, &market_input(MARKET_ID, 1, 1), E_NO_ADMIN);
}

/// `getMarketFeeRates` (0 / 0 until set; an unknown market refused) and `getEffectiveFeeRates`: the
/// PER-FIELD merge (F3 / Q5) for every combination — both fields fall back, either one alone, both
/// the account's own, a negative maker rate, 1 ppm — while `getUserFeeRates` keeps returning the
/// account's own stored pair.
#[test]
fn the_getters_report_the_market_rates_and_the_per_field_merge() {
    let mut ctx = fresh();
    for (input, name) in [
        (getMarketFeeRatesCall::SELECTOR.to_vec(), "getMarketFeeRates"),
        (getEffectiveFeeRatesCall::SELECTOR.to_vec(), "getEffectiveFeeRates"),
    ] {
        assert_eq!(view(&mut ctx, &input), Err(format!("{name}: invalid calldata")));
    }
    assert_eq!(market_rates(&mut ctx, MARKET_ID), Ok((0, 0)));
    assert_eq!(effective(&mut ctx, ALICE, MARKET_ID), Ok((0, 0)), "no rates anywhere: free");
    assert_eq!(market_rates(&mut ctx, 99), Err("getMarketFeeRates: unknown market".into()));
    assert_eq!(effective(&mut ctx, ALICE, 99), Err("getEffectiveFeeRates: unknown market".into()));

    set_market(&mut ctx, M_MAKER, M_TAKER);
    for (own, want) in [
        ((0, 0), (200, 500)),
        ((300, 0), (300, 500)),
        ((0, 700), (200, 700)),
        ((300, 700), (300, 700)),
        ((-50, 0), (-50, 500)),
        ((1, 1), (1, 1)),
        ((0, 0), (200, 500)),
    ] {
        set_fees(&mut ctx, ALICE, own.0, own.1);
        assert_eq!(own_rates(&mut ctx, ALICE), own, "getUserFeeRates is the stored pair");
        assert_eq!(effective(&mut ctx, ALICE, MARKET_ID), Ok(want), "own {own:?}");
    }
    // An account nobody ever touched reads the market's rates.
    assert_eq!(effective(&mut ctx, STRANGER, MARKET_ID), Ok((200, 500)));
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// D1 — the fills
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// An account with no rates of its own pays the MARKET's rate on both sides: the taker 500, the
/// maker 200, the fee recipient (the admin) takes both, the fee total grows by both.
#[test]
fn an_account_without_rates_pays_the_market_rates_on_both_sides() {
    for side in [BUY, SELL] {
        let mut ctx = fresh_priced();
        let p = levels(side)[0];
        rest(&mut ctx, BOB, 1 - side, p, 1);
        let b = before(&mut ctx);
        let trades = take(&mut ctx, ALICE, side, 1);
        let (t, m) = (fee(notional(p, 1), M_TAKER), fee(notional(p, 1), M_MAKER));
        assert!(t > 0 && m > 0);
        assert_eq!(fees(&trades), vec![(ALICE, BOB, t, m as i64)], "side {side}");
        assert_eq!(b.delta(&mut ctx, ALICE), -i128::from(t), "side {side}");
        assert_eq!(b.delta(&mut ctx, BOB), -i128::from(m), "side {side}");
        assert_eq!(b.delta(&mut ctx, ADMIN), i128::from(t + m), "side {side}");
        b.conserved_with_fees(&mut ctx, t + m);
    }
}

/// Per field: an account's own NON-ZERO rate wins on that field only. ALICE `(100, 0)` takes at
/// the market's 500 while BOB `(0, 700)` makes at the market's 200; then ALICE `(0, 700)` takes at
/// her own 700 while BOB `(300, 0)` makes at his own 300.
#[test]
fn each_field_falls_back_to_the_market_on_its_own() {
    let p = levels(BUY)[0];
    let n = notional(p, 1);
    for (alice, bob, want) in [
        ((100, 0), (0, 700), (fee(n, M_TAKER), fee(n, M_MAKER))),
        ((0, 700), (300, 0), (fee(n, 700), fee(n, 300))),
    ] {
        let mut ctx = fresh_priced();
        set_fees(&mut ctx, ALICE, alice.0, alice.1);
        set_fees(&mut ctx, BOB, bob.0, bob.1);
        rest(&mut ctx, BOB, SELL, p, 1);
        let trades = take(&mut ctx, ALICE, BUY, 1);
        assert_eq!(fees(&trades), vec![(ALICE, BOB, want.0, want.1 as i64)], "{alice:?} / {bob:?}");
    }
}

/// A negative maker rate against a taker at the MARKET rate: the rebate is paid in full when the
/// taker's share covers it (500 ≥ 100), and capped at that share when it does not (a 50 ppm market
/// taker rate) — the cap, not the rates, is the solvency guarantee (§6.1). The fee recipient nets
/// `takerFee − rebate ≥ 0`.
#[test]
fn a_rebate_against_a_market_rate_taker_is_still_capped_by_its_share() {
    let p = levels(BUY)[0];
    let n = notional(p, 1);
    for (market_taker, rebate) in [(M_TAKER, fee(n, 100)), (50, fee(n, 50))] {
        let mut ctx = fresh();
        set_market(&mut ctx, M_MAKER, market_taker);
        set_fees(&mut ctx, BOB, -100, 0);
        rest(&mut ctx, BOB, SELL, p, 1);
        let b = before(&mut ctx);
        let trades = take(&mut ctx, ALICE, BUY, 1);
        let t = fee(n, market_taker);
        assert_eq!(fees(&trades), vec![(ALICE, BOB, t, -(rebate as i64))], "taker {market_taker}");
        assert_eq!(b.delta(&mut ctx, BOB), i128::from(rebate));
        assert_eq!(b.delta(&mut ctx, ADMIN), i128::from(t - rebate));
        b.conserved_with_fees(&mut ctx, t - rebate);
    }
}

/// A 1 ppm account pays 1 ppm — the closest to 0% the per-field rule allows (F3) — and not the
/// market's rate, on either side.
#[test]
fn a_one_ppm_account_pays_one_ppm_not_the_market_rate() {
    let mut ctx = fresh_priced();
    set_fees(&mut ctx, ALICE, 1, 1);
    set_fees(&mut ctx, BOB, 1, 1);
    let p = levels(BUY)[0];
    rest(&mut ctx, BOB, SELL, p, 1);
    let trades = take(&mut ctx, ALICE, BUY, 1);
    let one = fee(notional(p, 1), 1);
    assert_eq!(one, 100);
    assert_eq!(fees(&trades), vec![(ALICE, BOB, one, one as i64)]);
}

/// A liquidation close still pays NO taker fee when the market has a taker rate: the waiver beats
/// the market default. Its makers pay theirs — BOB the market's 200, CAROL her own 300.
#[test]
fn a_liquidation_close_waives_the_market_taker_rate_too() {
    let mut ctx = fresh_priced();
    // DAVE long 2 at $100, 5x ($40 margin): under maintenance at an $85 mark.
    seed_pos(&mut ctx, DAVE, 2, 5);
    set_fees(&mut ctx, CAROL, 300, 0);
    let (p1, p2) = (85_005_000, 84_995_000);
    rest(&mut ctx, BOB, BUY, p1, 1);
    rest(&mut ctx, CAROL, BUY, p2, 1);

    let logs = tick(&mut ctx, 85_000_000);

    assert_eq!(evs::<Liquidation>(&logs).iter().map(|e| e.user).collect::<Vec<_>>(), vec![DAVE]);
    assert_eq!(
        fees(&evs::<Trade>(&logs)),
        vec![
            (DAVE, BOB, 0, fee(notional(p1, 1), M_MAKER) as i64),
            (DAVE, CAROL, 0, fee(notional(p2, 1), 300) as i64),
        ],
        "no taker fee on the close; the makers pay their merged rates"
    );
    assert_eq!(position(&mut ctx, DAVE).amount, 0);
}

/// Q6: a new market TAKER rate applies from the very next match, while a resting order keeps the
/// maker rate it SNAPSHOTTED when it started resting; the owner's next order rests at the new one.
#[test]
fn a_market_rate_change_applies_to_the_next_match_and_resting_orders_keep_their_snapshot() {
    let mut ctx = fresh_priced();
    let lv = levels(BUY);
    rest(&mut ctx, BOB, SELL, lv[0], 1);
    set_market(&mut ctx, 300, 100);
    rest(&mut ctx, BOB, SELL, lv[1], 1);
    let trades = take(&mut ctx, ALICE, BUY, 2);
    let (n0, n1) = (notional(lv[0], 1), notional(lv[1], 1));
    assert_eq!(
        trades.iter().map(|t| t.makerFee).collect::<Vec<_>>(),
        vec![fee(n0, M_MAKER) as i64, fee(n1, 300) as i64],
        "the first order kept 200, the second rested at 300"
    );
    assert_eq!(trades.iter().map(|t| t.takerFee).sum::<u64>(), fee(n0 + n1, 100), "taker at 100");
    let entries = storage::load_sell_orders(&mut ctx, BOB, MARKET_ID).unwrap();
    assert!(entries.is_empty());
}

/// A sub-account inherits its master's rates at creation — here 0 / 0 — and so pays the MARKET's
/// rates on both sides, like any account without rates of its own.
#[test]
fn a_sub_account_with_inherited_zero_rates_pays_the_market_rates() {
    let mut ctx = fresh_priced();
    ok(&mut ctx, BOB, &createSubAccountCall { name: "mm".into() }.abi_encode());
    let sub = derive_sub_account(BOB, 0);
    set_wallet(&mut ctx, sub, WALLET);
    assert_eq!(own_rates(&mut ctx, sub), (0, 0));
    assert_eq!(effective(&mut ctx, sub, MARKET_ID), Ok((200, 500)));
    let lv = levels(BUY);
    let as_sub = |inner: Vec<u8>| asSubAccountCall { subAccount: sub, data: inner.into() }.abi_encode();
    ok(&mut ctx, BOB, &as_sub(place(SELL, lv[0], 1, LIMIT)));
    let trades = take(&mut ctx, ALICE, BUY, 1);
    let n = notional(lv[0], 1);
    assert_eq!(fees(&trades), vec![(ALICE, sub, fee(n, M_TAKER), fee(n, M_MAKER) as i64)]);
    // And as a taker.
    rest(&mut ctx, CAROL, BUY, levels(SELL)[0], 1);
    let (_, logs) = ok(&mut ctx, BOB, &as_sub(place(SELL, 0, 1, MKT)));
    let n = notional(levels(SELL)[0], 1);
    assert_eq!(fees(&evs::<Trade>(&logs)), vec![(sub, CAROL, fee(n, M_TAKER), fee(n, M_MAKER) as i64)]);
}

// ── every path that takes or rests resolves the same two rates ──────────────────────────────────

/// A batch item takes at the market's taker rate against a maker at the market's maker rate.
#[test]
fn a_batch_item_pays_the_market_rates() {
    let mut ctx = fresh_priced();
    let p = levels(BUY)[0];
    rest(&mut ctx, BOB, SELL, p, 1);
    let item = PlaceItem {
        marketId: MARKET_ID,
        side: BUY,
        price: 0,
        quantity: 1,
        orderType: MKT,
        tif: GTC,
        clientOrderId: FixedBytes::default(),
        flags: 0,
    };
    let (_, logs) = ok(&mut ctx, ALICE, &batchPlaceOrdersCall { orders: vec![item] }.abi_encode());
    let n = notional(p, 1);
    assert_eq!(fees(&evs::<Trade>(&logs)), vec![(ALICE, BOB, fee(n, M_TAKER), fee(n, M_MAKER) as i64)]);
}

/// A crossing GTC's REMAINDER rests through the deferred path (`rest_in_book` with the unwritten
/// match): its snapshot is the market's maker rate, and a later taker is charged at it.
#[test]
fn a_crossing_gtc_remainder_rests_at_the_market_maker_rate() {
    let mut ctx = fresh_priced();
    let p = levels(BUY)[0];
    rest(&mut ctx, BOB, SELL, p, 1);
    let (_, logs) = ok(&mut ctx, ALICE, &place(BUY, p, 3, LIMIT));
    let n1 = notional(p, 1);
    assert_eq!(fees(&evs::<Trade>(&logs)), vec![(ALICE, BOB, fee(n1, M_TAKER), fee(n1, M_MAKER) as i64)]);
    let entries = storage::load_buy_orders(&mut ctx, ALICE, MARKET_ID).unwrap();
    assert_eq!(
        entries.iter().map(|e| (e.price, e.amount, e.maker_fee_ppm)).collect::<Vec<_>>(),
        vec![(p, 2, M_MAKER as i64)],
        "the remainder snapshotted the market's maker rate"
    );
    let trades = take(&mut ctx, CAROL, SELL, 2);
    let n2 = notional(p, 2);
    assert_eq!(fees(&trades), vec![(CAROL, ALICE, fee(n2, M_TAKER), fee(n2, M_MAKER) as i64)]);
}

/// A fired conditional (ALICE's reduce-only STOP_MARKET buy closing her short) takes at the
/// market's taker rate.
#[test]
fn a_fired_conditional_pays_the_market_rates() {
    let mut ctx = fresh_priced();
    seed_pos(&mut ctx, ALICE, -1, 1);
    let p = 107_005_000;
    rest(&mut ctx, BOB, SELL, p, 1);
    ok(
        &mut ctx,
        ALICE,
        &placeAlgoOrderCall {
            algoType: 0,
            marketId: MARKET_ID,
            side: BUY,
            orderType: 1, // STOP_MARKET
            triggerPrice: 105_000_000,
            price: 0,
            quantity: 1,
            tif: 0,
            workingType: 0,
            clientAlgoId: FixedBytes::default(),
            flags: 0b0001, // reduceOnly
        }
        .abi_encode(),
    );
    let logs = tick(&mut ctx, 106_000_000);
    let n = notional(p, 1);
    assert_eq!(fees(&evs::<Trade>(&logs)), vec![(ALICE, BOB, fee(n, M_TAKER), fee(n, M_MAKER) as i64)]);
    assert_eq!(position(&mut ctx, ALICE).amount, 0, "the conditional closed ALICE's short");
}

/// A fired TRAILING stop (ALICE's reduce-only sell, 1% callback, active at once) takes at the
/// market's taker rate when the mark retraces 1%.
#[test]
fn a_fired_trailing_stop_pays_the_market_rates() {
    let mut ctx = fresh_priced();
    seed_pos(&mut ctx, ALICE, 1, 1);
    let p = 98_995_000;
    rest(&mut ctx, BOB, BUY, p, 1);
    ok(
        &mut ctx,
        ALICE,
        &placeAlgoOrderCall {
            algoType: 0,
            marketId: MARKET_ID,
            side: SELL,
            orderType: 4, // TRAILING_STOP_MARKET
            triggerPrice: 0, // active at once
            price: 100,      // callback 100 bps
            quantity: 1,
            tif: 0,
            workingType: 0,
            clientAlgoId: FixedBytes::default(),
            flags: 0b0001, // reduceOnly
        }
        .abi_encode(),
    );
    let logs = tick(&mut ctx, 99_000_000);
    let n = notional(p, 1);
    assert_eq!(fees(&evs::<Trade>(&logs)), vec![(ALICE, BOB, fee(n, M_TAKER), fee(n, M_MAKER) as i64)]);
    assert_eq!(position(&mut ctx, ALICE).amount, 0, "the trailing stop closed ALICE's long");
}

// ═════════════════════════════════════════════════════════════════════════════════════════════
// D5 — the fee recipient
// ═════════════════════════════════════════════════════════════════════════════════════════════

/// One trade of ALICE (taker, market rates) against BOB's resting ask; returns `(takerFee,
/// makerFee)`.
fn one_trade(ctx: &mut TestCtx) -> (u64, u64) {
    let p = levels(BUY)[0];
    rest(ctx, BOB, SELL, p, 1);
    let t = take(ctx, ALICE, BUY, 1);
    assert_eq!(t.len(), 1);
    (t[0].takerFee, u64::try_from(t[0].makerFee).unwrap())
}

/// Q29 / Q30 / Q32: unset, the fees go to the admin and `getFeeRecipient` is `(0, admin)`; set,
/// every fee from the next match on — the maker fee (registry read-through) and the taker's net fee
/// (`finalize_apply`) — goes to SINK, and the admin keeps what it already had; cleared (0), they
/// follow the admin again. Each call emits `FeeRecipientUpdated(stored before, stored after)`.
#[test]
fn fees_follow_the_admin_until_a_recipient_is_set_and_again_once_cleared() {
    let mut ctx = fresh_priced();
    assert_eq!(recipient(&mut ctx), (Address::ZERO, ADMIN), "unset: stored 0, the admin in effect");
    let b = before(&mut ctx);
    let (t, m) = one_trade(&mut ctx);
    assert_eq!((b.delta(&mut ctx, ADMIN), b.delta(&mut ctx, SINK)), (i128::from(t + m), 0));

    assert_eq!(set_recipient(&mut ctx, SINK), (Address::ZERO, SINK));
    assert_eq!(recipient(&mut ctx), (SINK, SINK));
    assert_eq!(storage::load_fee_recipient_raw(&mut ctx).unwrap(), SINK);
    let b = before(&mut ctx);
    let (t, m) = one_trade(&mut ctx);
    assert_eq!(
        (b.delta(&mut ctx, ADMIN), b.delta(&mut ctx, SINK)),
        (0, i128::from(t + m)),
        "every fee to SINK; the admin keeps its earlier fees"
    );
    b.conserved_with_fees(&mut ctx, t + m);

    // Setting the same value again still writes and emits.
    assert_eq!(set_recipient(&mut ctx, SINK), (SINK, SINK));
    assert_eq!(set_recipient(&mut ctx, Address::ZERO), (SINK, Address::ZERO));
    assert_eq!(recipient(&mut ctx), (Address::ZERO, ADMIN));
    assert!(
        storage::load_blob(&mut ctx, perp_core::keys::fee_recipient_key()).unwrap().is_empty(),
        "cleared is the absent key"
    );
    let b = before(&mut ctx);
    let (t, m) = one_trade(&mut ctx);
    assert_eq!((b.delta(&mut ctx, ADMIN), b.delta(&mut ctx, SINK)), (i128::from(t + m), 0));
    assert!(!perp_core::keys::is_replay_guard_key(&perp_core::keys::fee_recipient_key()));
}

/// Q28 / §3: calldata → admin only (not the market manager, not the guardian) → the address: this
/// precompile, the CURRENT vault and the vault of a PENDING change (an expired one included) are
/// refused, write-free; zero, a sub-account, an EOA, any other contract are accepted.
#[test]
fn set_fee_recipient_is_admin_only_and_refuses_a_vault_or_this_precompile() {
    let mut ctx = fresh();
    let input = |recipient| setFeeRecipientCall { recipient }.abi_encode();
    for caller in [ADMIN, STRANGER] {
        rejected(&mut ctx, caller, &setFeeRecipientCall::SELECTOR, "setFeeRecipient: invalid calldata");
    }
    for caller in [MANAGER, STRANGER, SINK, Address::ZERO] {
        rejected(&mut ctx, caller, &input(SINK), E_NOT_ADMIN);
        rejected(&mut ctx, caller, &input(PERP_DEX_ADDRESS), E_NOT_ADMIN);
    }
    rejected(&mut ctx, ADMIN, &input(PERP_DEX_ADDRESS), E_BAD_RECIPIENT);

    // The current vault, then a pending one.
    deploy_test_vault_code(&mut ctx);
    deploy(&mut ctx, NEW_VAULT);
    ok(&mut ctx, ADMIN, &initVaultCall { vault: TEST_VAULT }.abi_encode());
    rejected(&mut ctx, ADMIN, &input(TEST_VAULT), E_BAD_RECIPIENT);
    ok(&mut ctx, ADMIN, &proposeVaultChangeCall { newVault: NEW_VAULT }.abi_encode());
    rejected(&mut ctx, ADMIN, &input(NEW_VAULT), E_BAD_RECIPIENT);
    // Expired and never cleared, it is still refused.
    ctx.block.timestamp = U256::from(ADMIN_DELAY_SECS + ADMIN_DELAY_EXPIRY_SECS + 1_000);
    assert!(storage::load_pending_vault_change(&mut ctx).unwrap().is_some());
    rejected(&mut ctx, ADMIN, &input(NEW_VAULT), E_BAD_RECIPIENT);
    assert_eq!(recipient(&mut ctx), (Address::ZERO, ADMIN), "nothing landed");

    // Accepted: a sub-account, an EOA, a contract that is not a vault, and zero.
    ok(&mut ctx, BOB, &createSubAccountCall { name: "fees".into() }.abi_encode());
    let sub = derive_sub_account(BOB, 0);
    let other_contract = address!("c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0");
    deploy(&mut ctx, other_contract);
    for r in [sub, SINK, other_contract, Address::ZERO] {
        set_recipient(&mut ctx, r);
        assert_eq!(recipient(&mut ctx), (r, if r == Address::ZERO { ADMIN } else { r }));
    }
    // With no admin at all.
    let mut bare = make_ctx();
    rejected(&mut bare, ADMIN, &input(SINK), E_NO_ADMIN);
    assert_eq!(recipient(&mut bare), (Address::ZERO, Address::ZERO), "no admin, no recipient");
}

/// Q28, the reverse direction: `initVault` / `proposeVaultChange` refuse the SET recipient's
/// address (once a vault, its balance could never move again); the admin as the implicit recipient
/// is not compared, and a cleared recipient frees the address.
#[test]
fn the_vault_calls_refuse_the_fee_recipient() {
    let mut ctx = fresh();
    deploy_test_vault_code(&mut ctx);
    deploy(&mut ctx, NEW_VAULT);
    set_recipient(&mut ctx, TEST_VAULT);
    rejected(
        &mut ctx,
        ADMIN,
        &initVaultCall { vault: TEST_VAULT }.abi_encode(),
        "initVault: vault is the fee recipient",
    );
    set_recipient(&mut ctx, NEW_VAULT);
    ok(&mut ctx, ADMIN, &initVaultCall { vault: TEST_VAULT }.abi_encode());
    // With a vault set, `initVault` stops at "already set" before the recipient is compared: the
    // refusal above is for the fresh-chain order only; from here on `proposeVaultChange` guards.
    rejected(
        &mut ctx,
        ADMIN,
        &initVaultCall { vault: NEW_VAULT }.abi_encode(),
        "initVault: vault already set",
    );
    rejected(
        &mut ctx,
        ADMIN,
        &proposeVaultChangeCall { newVault: NEW_VAULT }.abi_encode(),
        "proposeVaultChange: new vault is the fee recipient",
    );
    set_recipient(&mut ctx, Address::ZERO);
    ok(&mut ctx, ADMIN, &proposeVaultChangeCall { newVault: NEW_VAULT }.abi_encode());
}

/// Q29 / Q31: an admin handover moves the fees only while no recipient is set (they follow whoever
/// is admin), and emits no `FeeRecipientUpdated`; a set recipient stays through it — the current
/// admin's own address too, when it was set explicitly. Before the handover "unset" and "set to the
/// admin" credit the same account; only `getFeeRecipient().stored` (0 vs the admin) tells them
/// apart, and it is what says which one moves.
#[test]
fn an_admin_handover_moves_only_an_unset_recipient() {
    for set in [Address::ZERO, SINK, ADMIN] {
        let mut ctx = fresh_priced();
        if set != Address::ZERO {
            set_recipient(&mut ctx, set);
        }
        let in_effect = if set == Address::ZERO { ADMIN } else { set };
        assert_eq!(recipient(&mut ctx), (set, in_effect), "set {set}: before");
        ok(&mut ctx, ADMIN, &transferAdminCall { newAdmin: NEXT_ADMIN }.abi_encode());
        // Nominated, not accepted: the admin is still ADMIN, so nothing moves yet.
        assert_eq!(recipient(&mut ctx), (set, in_effect), "set {set}: nominated, not accepted");
        let (_, logs) = ok(&mut ctx, NEXT_ADMIN, &acceptAdminCall {}.abi_encode());
        assert_eq!(evs::<AdminTransferred>(&logs).len(), 1);
        assert!(evs::<FeeRecipientUpdated>(&logs).is_empty(), "set {set}: no recipient row");
        let want = if set == Address::ZERO { NEXT_ADMIN } else { set };
        assert_eq!(recipient(&mut ctx), (set, want), "set {set}: after");
        let b = before(&mut ctx);
        let (t, m) = one_trade(&mut ctx);
        assert_eq!(b.delta(&mut ctx, want), i128::from(t + m), "set {set}");
        for other in [ADMIN, NEXT_ADMIN, SINK] {
            if other != want {
                assert_eq!(b.delta(&mut ctx, other), 0, "set {set}: {other} gets nothing");
            }
        }
    }
}

/// Q32: two transactions of ONE block (same block clock) each credit the recipient in force when
/// they run; what the first credited stays where it is.
#[test]
fn a_recipient_change_inside_a_block_applies_from_the_next_transaction() {
    let mut ctx = fresh_priced();
    let b = before(&mut ctx);
    let (t1, m1) = one_trade(&mut ctx);
    set_recipient(&mut ctx, SINK);
    let (t2, m2) = one_trade(&mut ctx);
    assert_eq!(
        (b.delta(&mut ctx, ADMIN), b.delta(&mut ctx, SINK)),
        (i128::from(t1 + m1), i128::from(t2 + m2))
    );
    b.conserved_with_fees(&mut ctx, t1 + m1 + t2 + m2);
}

/// Q33: the insurance fund stays the ADMIN's — `depositInsuranceFund` draws on the admin's wallet,
/// never on a separately set recipient's.
#[test]
fn the_insurance_fund_deposit_stays_the_admins() {
    let mut ctx = fresh();
    set_wallet(&mut ctx, ADMIN, 1_000_000);
    set_wallet(&mut ctx, SINK, 1_000_000);
    set_recipient(&mut ctx, SINK);
    let fund = storage::load_insurance_fund(&mut ctx).unwrap();
    ok(&mut ctx, ADMIN, &depositInsuranceFundCall { amount: 400_000 }.abi_encode());
    assert_eq!(storage::load_insurance_fund(&mut ctx).unwrap(), fund + 400_000);
    assert_eq!((wallet(&mut ctx, ADMIN), wallet(&mut ctx, SINK)), (600_000, 1_000_000));
}

/// Q34 / Q35: with no recipient at all (no admin, none set — only before `initAdmin`), a fee is
/// refused with the UNCHANGED text, now PRE-WRITE on both paths — a maker fee during the walk, the
/// taker's net fee in `finalize_compute` (it used to fire after the flush) — so the call is a
/// clean, write-free reject, and a batch item is rejected on its own with reason 31.
#[test]
fn with_no_recipient_at_all_both_fee_paths_refuse_pre_write_with_the_old_text() {
    let p = levels(BUY)[0];
    for (maker, taker, path) in [(M_MAKER, 0, "maker fee"), (0, M_TAKER, "taker fee")] {
        let mut ctx = fresh();
        let mut m = storage::load_market(&mut ctx, MARKET_ID).unwrap().unwrap();
        m.maker_fee_ppm = u32::try_from(maker).unwrap();
        m.taker_fee_ppm = u32::try_from(taker).unwrap();
        storage::save_market(&mut ctx, &m).unwrap();
        rest(&mut ctx, BOB, SELL, p, 1);
        storage::save_admin(&mut ctx, Address::ZERO).unwrap();
        let _ = take_logs(&mut ctx);
        assert_eq!(recipient(&mut ctx), (Address::ZERO, Address::ZERO), "{path}");

        rejected(&mut ctx, ALICE, &place(BUY, 0, 1, MKT), E_NO_RECIPIENT);

        let item = PlaceItem {
            marketId: MARKET_ID,
            side: BUY,
            price: 0,
            quantity: 1,
            orderType: MKT,
            tif: GTC,
            clientOrderId: FixedBytes::default(),
            flags: 0,
        };
        let (out, logs) = ok(&mut ctx, ALICE, &batchPlaceOrdersCall { orders: vec![item] }.abi_encode());
        assert!(evs::<Trade>(&logs).is_empty(), "{path}: nothing traded");
        let statuses = batchPlaceOrdersCall::abi_decode_returns(&out.bytes).unwrap();
        assert_eq!(statuses.len(), BATCH_STATUS_RECORD_LEN);
        assert_eq!(
            (statuses[0], statuses[33]),
            (0, PerpBatchReason::FeeRecipientNotSet as u8),
            "{path}: rejected on its own with reason 31"
        );
        assert_eq!(PerpBatchReason::FeeRecipientNotSet as u8, 31);
        assert_eq!(position(&mut ctx, ALICE).amount, 0, "{path}");
        assert_eq!(position(&mut ctx, BOB).amount, 0, "{path}");
    }
}

/// §6.2 / Q35: a SEPARATE recipient who also trades is credited exactly, on every route a match can
/// credit it by — as the TAKER (its taker fee is charged and credited back; the makers' fees are
/// folded into its working copy as it joins), as the level-1 MAKER (in the registry from the first
/// fee: later fees land on its working copy), as the level-2 maker (it joins AFTER BOB's fee was
/// credited: that pending credit is folded in), and as a bystander. The admin gets nothing, the fee
/// total grows by every fee charged, and nothing is created or destroyed.
#[test]
fn a_separate_recipient_who_trades_is_credited_exactly_on_every_route() {
    for side in [BUY, SELL] {
        let lv = levels(side);
        let n = [notional(lv[0], 1), notional(lv[1], 1)];
        let f = fee(n[0] + n[1], M_TAKER);
        let (c0, c1) = (fee(n[0], M_MAKER), fee(n[1], M_MAKER));
        // (route, taker, level-1 maker, level-2 maker, what SINK nets)
        for (route, taker, maker0, maker1, net) in [
            ("bystander", ALICE, BOB, CAROL, f + c0 + c1),
            ("taker", SINK, BOB, CAROL, c0 + c1),
            ("level-1 maker", ALICE, SINK, CAROL, f + c1),
            ("level-2 maker", ALICE, BOB, SINK, f + c0),
        ] {
            let mut ctx = fresh_priced();
            set_wallet(&mut ctx, SINK, WALLET);
            set_recipient(&mut ctx, SINK);
            rest(&mut ctx, maker0, 1 - side, lv[0], 1);
            rest(&mut ctx, maker1, 1 - side, lv[1], 1);
            let b = before(&mut ctx);
            let trades = take(&mut ctx, taker, side, 2);
            assert_eq!(
                fees(&trades).iter().map(|r| (r.0, r.1, r.3)).collect::<Vec<_>>(),
                vec![(taker, maker0, c0 as i64), (taker, maker1, c1 as i64)],
                "side {side}, {route}"
            );
            assert_eq!(trades.iter().map(|t| t.takerFee).sum::<u64>(), f, "side {side}, {route}");
            assert_eq!(b.delta(&mut ctx, SINK), i128::from(net), "side {side}, {route}: SINK nets");
            assert_eq!(b.delta(&mut ctx, ADMIN), 0, "side {side}, {route}: the admin gets nothing");
            b.conserved_with_fees(&mut ctx, f + c0 + c1);
            let d = b.deltas(&mut ctx);
            assert_eq!(d.iter().sum::<i128>(), 0, "side {side}, {route}: Σ Δwb");
        }
    }
}
