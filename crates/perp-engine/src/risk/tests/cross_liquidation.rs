//! Cross margin P3a — cross LIQUIDATION: account-level detection and the episode
//! (`risk::cross_liquidation`), under the custody identity.
//!
//! * the episode: partial (stops at `E ≥ Σ MM`, Q6) and full closes, the IOC at the MM-share
//!   bankruptcy price clamped into the band (Q4/Q5), ADL of the rest at the mark (`E ≥ 0`) or at
//!   the bankruptcy price (`E < 0`, R5), the deficit split by MM across markets (D4), the stale-mark
//!   skip (Q10), the clearance fee — a share of what each phase leaves, capped at the same
//!   share of the headroom above maintenance (O17, Q33 / Q34);
//! * cancel-all across every market of the account, isolated markets and conditional orders
//!   included, the isolated position untouched (Q2, R3);
//! * detection completeness (the account is caught on the tick of the market that moved, which
//!   closes first) and the close order;
//! * budget and continuation (`deferred_work`, resumed by the drain — or by the tick of ANY market
//!   the account holds), the `-2023` freeze in between (reduce-only orders accepted and filled, R1;
//!   everything else refused or cancelled), a deposit curing the account (the next tick ends the
//!   episode with one write), a market whose oracle stopped (skipped until it publishes again);
//! * the flag never outlives the last cross position, whatever route closes it (a reduce-only
//!   close, a maker fill, a fired stop, ADL against the flagged account);
//! * manual `liquidate()`: healthy refused write-clean, a recovered flag cleared through any
//!   market, the start market;
//! * cross ADL (R5): a losing winner ranks `uPnL · E / N²` — `E` its account's when CROSSED, its
//!   position equity when ISOLATED — the clean tier is judged per fill
//!   (`E − take · |fill − mark| ≥ 0`), a fill the account cannot carry re-queues it behind the
//!   clean tier, and there the fund carries what its equity cannot;
//! * negative-balance clearance (Q8, R4): a negative wallet is cleared by the insurance fund at the
//!   end of the call that closed the account's LAST position — by a user close, a maker fill, a
//!   fired stop, a cross episode (sweep or drain), an ADL fill on the winning side — never while a
//!   position (an isolated silo included) is open, and with a short fund the signed fund goes below
//!   zero by what it cannot cover (O15; `InsuranceFundDepleted` reports it, nothing socialised);
//! * J4: a mark of 0 and a leg the fold cannot price are skipped, never an `Err`;
//! * the distinct-maker cap (Q6 of the test review): a capped close is not ADL'd and the episode
//!   stops at its market, the drain finishing it against the book — ADL only once the book is out;
//! * a randomised multi-market run: never a panic, custody after every step, and after every tick
//!   no account holding a cross position in the ticked market is left below maintenance unflagged.
//!
//! Every scripted scenario re-checks the custody identity after each step ([`Ledger::check`]).
//! Fees are 0 here so every number is exact; the clearance-fee tests set a rate explicitly.
use alloy_sol_types::{SolCall, SolError, SolEvent};
use context::{BlockEnv, CfgEnv, Context, ContextTr, Journal, JournalTr, TxEnv};
use database::InMemoryDB;
use primitives::{address, hardfork::SpecId, Address, FixedBytes, Log, U256};

use crate::host::PerpHost;
use crate::{
    interface::IPerpDex::{
        drainDeferredWorkCall, liquidateCall, placeAlgoOrderCall, placeOrderCall, setLeverageCall,
        setMarginTypeCall, transferFromPerpCall, transferToPerpCall, updateIndexPriceCall,
        AccountBalanceChanged, Adl,
        AlgoOrderCancelled, CrossLiquidationEnded, CrossLiquidationStarted, InsuranceFundChanged,
        InsuranceFundDepleted, Liquidation, OrderCancelled, OrderPlaced, Trade,
    },
    risk::cross_liquidation::{
        check_cross_account, liquidate_cross_account, CrossLiquidationOutcome, EpisodeCaller,
    },
    run_perp_dex_call, storage,
    types::{
        AccountUpdateReason, FundingState, IndexPriceState, MarginTiers, MarginType, Market,
        UserAccount,
    },
    PerpOutput, PERP_DEX_ADDRESS,
};

// ── Fixture ───────────────────────────────────────────────────────────────────

type TestCtx = Context<BlockEnv, TxEnv, CfgEnv, InMemoryDB, Journal<InMemoryDB>, ()>;

const ALICE: Address = address!("1111111111111111111111111111111111111111");
const BOB: Address = address!("2222222222222222222222222222222222222222");
const CAROL: Address = address!("3333333333333333333333333333333333333333");
const MAKER: Address = address!("4444444444444444444444444444444444444444");
const KEEPER: Address = address!("5555555555555555555555555555555555555555");
const ADMIN: Address = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
/// Every account that can hold value here.
const USERS: [Address; 6] = [ALICE, BOB, CAROL, MAKER, KEEPER, ADMIN];

/// Three markets on one grid: base 0 decimals, price 2 decimals, so one contract at `P` cents is
/// worth `P · 10^4` quote units. Default tier table: one bracket at 3x, `MM = |N| / 6`.
const M1: u64 = 1;
const M2: u64 = 2;
const M3: u64 = 3;
const MARKETS: [u64; 3] = [M1, M2, M3];
const USD: i64 = 1_000_000;
const WALLET: i64 = 1_000_000 * USD;

const BUY: u8 = 0;
const SELL: u8 = 1;
const GTC: u8 = 0;
const IOC: u8 = 1;
const RO: u8 = 1;
const CROSSED: u8 = 0;
const ISOLATED: u8 = 1;
/// `OrderCancelled.reason` / `AlgoOrderCancelled.reason` 3 = Liquidation.
const CANCEL_LIQUIDATION: u8 = 3;

const fn px(dollars: u64) -> u64 {
    dollars * 100
}

/// `$d` in quote units.
const fn usd(d: i64) -> i64 {
    d * USD
}

fn market(id: u64) -> Market {
    Market {
        market_id: id,
        base_decimals: 0,
        price_decimals: 2,
        tick_size: 1,
        step_size: 1,
        min_quantity: 1,
        max_quantity: 1_000_000,
        max_price: 100_000_000,
        price_update_interval: 15,
        status: 0,
        funding_interval: 0,
        interest_rate: 0,
        liquidation_fee_rate_bps: 0,
        // ≥ 100%: the fill-time band is off unless a test sets one.
        price_band_bps: 10_000,
        mark_price: px(100),
        tiers: MarginTiers::default(),
        basis_mode: 0,
        deferred_work: 0,
        cumulative_funding_index: 0,
        maker_fee_ppm: 0,
        taker_fee_ppm: 0,
        min_notional: 0,
        mark_ts: 0,
    }
}

/// Cross margin as it ships (the real gate); every account but ALICE switched to ISOLATED
/// everywhere, so ALICE — at the default — is the only CROSSED account unless a test says
/// otherwise.
fn make_ctx() -> TestCtx {
    let mut ctx: TestCtx = Context::new(InMemoryDB::default(), SpecId::CANCUN);
    for a in [PERP_DEX_ADDRESS].into_iter().chain(USERS) {
        JournalTr::load_account(ctx.journal_mut(), a).unwrap();
    }
    storage::save_admin(&mut ctx, ADMIN).unwrap();
    // Oracle-only price pushes (v44 V2b): the admin is this fixture's oracle too.
    storage::save_oracle(&mut ctx, ADMIN).unwrap();
    for id in MARKETS {
        crate::tests::save_live_market(&mut ctx, &market(id)).unwrap();
    }
    for u in [ALICE, BOB, CAROL, MAKER, KEEPER] {
        let a = UserAccount { perp_wallet_balance: i128::from(WALLET), ..UserAccount::default() };
        storage::save_account(&mut ctx, u, a, AccountUpdateReason::Adjustment).unwrap();
    }
    storage::flush_account_snapshots(&mut ctx).unwrap();
    let _ = JournalTr::take_logs(ctx.journal_mut());
    for u in [BOB, CAROL, MAKER, KEEPER] {
        for m in MARKETS {
            set_type(&mut ctx, u, m, ISOLATED);
        }
    }
    for m in MARKETS {
        set_leverage(&mut ctx, ALICE, m, 3);
    }
    ctx
}

fn call(ctx: &mut TestCtx, caller: Address, input: &[u8]) -> PerpOutput {
    run_perp_dex_call(input, 30_000_000, caller, U256::ZERO, false, ctx)
        .expect("a perp call must not hard-fail")
}

fn revert_reason(out: &PerpOutput) -> String {
    alloy_sol_types::Revert::abi_decode(&out.bytes).map(|r| r.reason).unwrap_or_default()
}

fn ok(ctx: &mut TestCtx, caller: Address, input: &[u8]) -> Vec<Log> {
    let out = call(ctx, caller, input);
    assert!(!out.reverted, "call reverted: {}", revert_reason(&out));
    JournalTr::take_logs(ctx.journal_mut())
}

/// Runs `input` and asserts it reverted with exactly `reason`, writing nothing.
fn rejects(ctx: &mut TestCtx, caller: Address, input: &[u8], reason: &str) {
    let before = world(ctx);
    let writes = ctx.perp_write_count();
    let out = call(ctx, caller, input);
    assert!(out.reverted, "expected a revert with {reason:?}");
    assert_eq!(revert_reason(&out), reason);
    assert!(JournalTr::take_logs(ctx.journal_mut()).is_empty(), "a refused call logged");
    assert_eq!(ctx.perp_write_count(), writes, "a refused call wrote");
    assert_eq!(world(ctx), before, "a refused call moved state");
}

fn world(ctx: &mut TestCtx) -> Vec<String> {
    let mut out = Vec::new();
    for u in USERS {
        out.push(format!("{:?}", storage::load_account(ctx, u).unwrap()));
        for m in MARKETS {
            out.push(format!("{:?}", pos(ctx, u, m)));
            out.push(format!("{:?}", storage::load_buy_orders(ctx, u, m).unwrap()));
            out.push(format!("{:?}", storage::load_sell_orders(ctx, u, m).unwrap()));
            out.push(format!("{:?}", storage::load_user_algo_orders(ctx, u, m).unwrap()));
        }
    }
    out.push(format!("IF {}", storage::load_insurance_fund(ctx).unwrap()));
    out
}

fn order_flags(market: u64, side: u8, price: u64, qty: u64, tif: u8, flags: u8) -> Vec<u8> {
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

fn order(market: u64, side: u8, price: u64, qty: u64, tif: u8) -> Vec<u8> {
    order_flags(market, side, price, qty, tif, 0)
}

/// `maker` rests a GTC at `price`, `taker` crosses it with an IOC of the same size.
fn trade(ctx: &mut TestCtx, m: u64, taker: Address, maker: Address, side: u8, price: u64, qty: u64) {
    ok(ctx, maker, &order(m, 1 - side, price, qty, GTC));
    ok(ctx, taker, &order(m, side, price, qty, IOC));
}

fn rest(ctx: &mut TestCtx, user: Address, m: u64, side: u8, price: u64, qty: u64) -> [u8; 32] {
    let logs = ok(ctx, user, &order(m, side, price, qty, GTC));
    assert!(evs::<Trade>(&logs).is_empty(), "the resting order traded");
    placed_id(&logs, user)
}

/// [`rest`] with order flags (`RO`).
fn rest_flags(ctx: &mut TestCtx, user: Address, m: u64, side: u8, price: u64, qty: u64, flags: u8) {
    let logs = ok(ctx, user, &order_flags(m, side, price, qty, GTC, flags));
    assert!(evs::<Trade>(&logs).is_empty(), "the resting order traded");
}

fn placed_id(logs: &[Log], user: Address) -> [u8; 32] {
    evs::<OrderPlaced>(logs).iter().find(|o| o.user == user).expect("an OrderPlaced").orderId.0
}

fn set_type(ctx: &mut TestCtx, user: Address, m: u64, t: u8) {
    ok(ctx, user, &setMarginTypeCall { marketId: m, marginType: t }.abi_encode());
}

fn set_leverage(ctx: &mut TestCtx, user: Address, m: u64, leverage: u64) {
    ok(ctx, user, &setLeverageCall { marketId: m, leverage }.abi_encode());
}

/// Fixture only: moves a mark WITHOUT a tick, so no sweep runs.
fn set_mark(ctx: &mut TestCtx, m: u64, mark: u64) {
    storage::save_mark_price(ctx, m, mark).unwrap();
}

fn set_wallet(ctx: &mut TestCtx, user: Address, w: i64) {
    storage::mutate_account(ctx, user, |a| a.perp_wallet_balance = i128::from(w)).unwrap();
}

fn set_fee_rate(ctx: &mut TestCtx, m: u64, bps: u32) {
    let mut mk = storage::load_market(ctx, m).unwrap().unwrap();
    mk.liquidation_fee_rate_bps = bps;
    storage::save_market(ctx, &mk).unwrap();
}

fn wallet(ctx: &mut TestCtx, user: Address) -> i64 {
    i64::try_from(storage::load_account(ctx, user).unwrap().perp_wallet_balance).unwrap()
}

fn flagged(ctx: &mut TestCtx, user: Address) -> bool {
    storage::load_account(ctx, user).unwrap().in_liquidation()
}

fn pos(ctx: &mut TestCtx, user: Address, m: u64) -> crate::types::PerpPosition {
    storage::load_position(ctx, user, m).unwrap()
}

/// The insurance fund — signed (O15): it goes below zero by what it cannot cover.
fn insurance_fund(ctx: &mut TestCtx) -> i128 {
    storage::load_insurance_fund(ctx).unwrap()
}

/// Fixture only: sets the insurance fund to `amount` — new money for the identity, so BEFORE
/// [`Ledger::open`]. Returns the fund.
fn insurance_fund_seeded(ctx: &mut TestCtx, amount: i64) -> i128 {
    storage::save_insurance_fund(ctx, i128::from(amount)).unwrap();
    i128::from(amount)
}

fn fold(ctx: &mut TestCtx, user: Address) -> crate::margin::view::CrossFold {
    crate::margin::view::cross_fold(ctx, user, None, None, None).unwrap()
}

fn evs<E: SolEvent>(logs: &[Log]) -> Vec<E> {
    logs.iter()
        .filter(|l| l.data.topics().first() == Some(&E::SIGNATURE_HASH))
        .map(|l| E::decode_raw_log(l.data.topics(), &l.data.data).unwrap())
        .collect()
}

/// `(liquidatedUser, adlUser, marketId, qty, price)` of every ADL fill.
fn adls(logs: &[Log]) -> Vec<(Address, Address, u64, u64, u64)> {
    evs::<Adl>(logs)
        .into_iter()
        .map(|a| (a.liquidatedUser, a.adlUser, a.marketId, a.qty, a.price))
        .collect()
}

/// An oracle tick at an explicit timestamp. The last traded price is reset first, so the mark is
/// exactly the index (`median(price1 = index, price2, contract = index)` with funding off). The
/// block clock is moved up to `ts` first (never back), so the stamp is inside
/// `MAX_ORACLE_FUTURE_SKEW_SECS` of the block, as a live feed's is.
fn tick_at(ctx: &mut TestCtx, m: u64, index: u64, ts: u64) -> Vec<Log> {
    if U256::from(ts) > ctx.block.timestamp {
        ctx.block.timestamp = U256::from(ts);
    }
    storage::save_last_traded_price(ctx, m, 0).unwrap();
    let logs = ok(
        ctx,
        ADMIN,
        &updateIndexPriceCall { marketId: m, indexPrice: index, timestamp: ts }.abi_encode(),
    );
    assert_eq!(storage::load_mark_price(ctx, m).unwrap(), index, "the tick set the mark");
    logs
}

/// An oracle tick one interval after the market's last one.
fn tick(ctx: &mut TestCtx, m: u64, index: u64) -> Vec<Log> {
    let ts = storage::load_index_price_state(ctx, m).unwrap().timestamp + 15;
    tick_at(ctx, m, index, ts)
}

fn liquidate(user: Address, m: u64) -> Vec<u8> {
    liquidateCall { user, marketId: m }.abi_encode()
}

/// v46 C: MAKER's fresh quote `input` on `m` for the randomised runs, its logs into `logs`. Their
/// markets tick independently, so one can fall `5 × 15 s` behind the clock: then the quote is
/// refused, write-free, with the own-market stale text (batch reason 38) — a market maker backs off
/// until the next tick — and this returns `false`. Any other refusal fails the run.
fn maker_quote(ctx: &mut TestCtx, m: u64, input: &[u8], logs: &mut Vec<Log>) -> bool {
    let market = storage::load_market_ref(ctx, m).unwrap().unwrap();
    let stale = crate::risk::price_is_stale(&market, crate::host::PerpHost::timestamp(ctx));
    let writes = ctx.perp_write_count();
    let out = call(ctx, MAKER, input);
    let l = JournalTr::take_logs(ctx.journal_mut());
    if stale {
        assert!(out.reverted, "a quote on stale market {m} was accepted");
        assert_eq!(revert_reason(&out), crate::trading::MARKET_PRICE_STALE_REJECT);
        assert_eq!(ctx.perp_write_count(), writes, "a refused quote wrote");
        assert!(l.is_empty(), "a refused quote logged");
        return false;
    }
    assert!(!out.reverted, "call reverted: {}", revert_reason(&out));
    logs.extend(l);
    true
}

// ── The custody identity ────────────────────────────────────────────────────────

/// `Σ_users (spot + W + Σ_markets (margin + vQuote + PF)) + IF` — every term a liquidation,
/// a fee or an ADL fill moves value between — must never move; `Σ amount == 0` per market; a
/// position CROSSED in force holds no silo.
struct Ledger {
    total: i128,
}

impl Ledger {
    fn system_value(ctx: &mut TestCtx) -> i128 {
        let mut v = insurance_fund(ctx);
        for u in USERS {
            let a = storage::load_account(ctx, u).unwrap();
            let spot: U256 = a.usdc_balance.clone().into();
            v += spot.to::<u128>() as i128 + a.perp_wallet_balance as i128;
            for m in MARKETS {
                let p = pos(ctx, u, m);
                let mk = storage::load_market(ctx, m).unwrap().unwrap();
                let index = storage::load_funding_state(ctx, m).unwrap().cumulative_funding_index;
                let pf = crate::risk::funding::pending_funding_payment(index, &p, &mk).unwrap();
                v += p.margin as i128 + p.v_quote_balance as i128 + pf as i128;
            }
        }
        v
    }

    fn open(ctx: &mut TestCtx) -> Self {
        Self { total: Self::system_value(ctx) }
    }

    fn check(&self, ctx: &mut TestCtx, at: &str) {
        for m in MARKETS {
            let net: i128 = USERS.iter().map(|&u| pos(ctx, u, m).amount as i128).sum();
            assert_eq!(net, 0, "{at}: market {m} is not zero-sum (Σ amount = {net})");
            // Open interest (freeze-round spec D3): the long side = the short side, over the
            // registry and every user here — cross and isolated, through every episode and ADL.
            crate::tests::oi_check::assert_open_interest_exact(ctx, m, &USERS, at);
            for u in USERS {
                let p = pos(ctx, u, m);
                if crate::margin::margin_type::effective_margin_type(&p) == MarginType::Crossed {
                    assert_eq!(p.margin, 0, "{at}: {u} is CROSSED in market {m} but holds a silo");
                }
            }
        }
        assert_eq!(Self::system_value(ctx), self.total, "{at}: CUSTODY BROKEN");
    }
}

/// ALICE: a CROSSED 3x long of 10 on M1 at $100 against BOB (ISOLATED short), with the wallet `w`
/// left after it. At a $80 mark her `E = w − $200` against `Σ MM = $133.33`.
fn long_10_on_m1(ctx: &mut TestCtx, w: i64) {
    trade(ctx, M1, ALICE, BOB, BUY, px(100), 10);
    set_wallet(ctx, ALICE, w);
}

// ── The episode: one market ─────────────────────────────────────────────────────

/// **Q6 — a PARTIAL liquidation stops as soon as the account is back at maintenance.** At $80:
/// `E = $100 < Σ MM = $133.33`. The IOC sells all 10 at the bankruptcy price — the whole share is
/// M1's, `$800 − $100` of notional, i.e. a $70 limit (band off) — and the book has 4 at $80: they
/// fill, realize −$80, and leave `E = $100` against `Σ MM = $80`: healthy, so it STOPS — no ADL,
/// the other 6 stay ALICE's, the flag is cleared. Events: `Started(E, ΣMM)` at detection, one
/// `Liquidation` (marginType 0), `Ended` with the values that ended it.
#[test]
fn a_partial_cross_liquidation_stops_once_the_account_is_back_at_maintenance() {
    let mut ctx = make_ctx();
    long_10_on_m1(&mut ctx, usd(300));
    rest(&mut ctx, MAKER, M1, BUY, px(80), 4);
    let ledger = Ledger::open(&mut ctx);

    let logs = tick(&mut ctx, M1, px(80));
    ledger.check(&mut ctx, "after the tick");
    let close = evs::<OrderPlaced>(&logs);
    let close: Vec<&OrderPlaced> = close.iter().filter(|o| o.user == ALICE).collect();
    assert_eq!(close.len(), 1);
    assert_eq!(
        (close[0].side, close[0].price, close[0].quantity, close[0].orderType, close[0].tif),
        (SELL, px(70), 10, 0, IOC),
        "a LIMIT IOC for the whole position at the bankruptcy price"
    );
    let t = evs::<Trade>(&logs);
    assert_eq!((t.len(), t[0].quantity, t[0].price, t[0].taker), (1, 4, px(80), ALICE));
    assert!(adls(&logs).is_empty(), "stopped before ADL");
    assert_eq!(pos(&mut ctx, ALICE, M1).amount, 6);
    assert_eq!(wallet(&mut ctx, ALICE), usd(220));
    let liq = evs::<Liquidation>(&logs);
    assert_eq!(liq.len(), 1);
    assert_eq!(
        (liq[0].user, liq[0].marketId, liq[0].amount, liq[0].reward, liq[0].marginType),
        (ALICE, M1, 10, 0, CROSSED)
    );
    let started = evs::<CrossLiquidationStarted>(&logs);
    assert_eq!(started.len(), 1);
    assert_eq!((started[0].user, started[0].triggerMarketId), (ALICE, M1));
    assert_eq!(started[0].crossMarginBalance, i128::from(usd(100)));
    assert!((133_333_333..=133_333_334).contains(&started[0].totalCrossMaintMargin));
    let ended = evs::<CrossLiquidationEnded>(&logs);
    assert_eq!(ended.len(), 1);
    assert_eq!(
        (ended[0].user, ended[0].marketId, ended[0].crossMarginBalance),
        (ALICE, M1, i128::from(usd(100)))
    );
    assert_eq!(ended[0].totalCrossMaintMargin, usd(80) as u128);
    assert!(!flagged(&mut ctx, ALICE));
    let f = fold(&mut ctx, ALICE);
    assert!(!f.below_cross_maintenance() && f.has_cross, "healthy, still holding the rest");

    // The next tick at the same mark leaves her alone.
    let logs = tick(&mut ctx, M1, px(80));
    assert!(evs::<Liquidation>(&logs).is_empty());
}

/// **Q34 — the same partial liquidation at the testnet rate (vault spec §13.4, "IOC 平 4/10").**
/// The IOC phase closes 4 of 10: `E_after = $100`, `Σ MM` $133.33 → $80. The phase's share of the
/// equity left is `due = ⌊100M × 53.33M × 5000 / (133.33M × 10_000)⌋ = 19_999_999`, but the fee is
/// capped at HALF the headroom above maintenance, `⌊(100M − 80M) / 2⌋ = 10_000_000`. So the account
/// pays $10, ends at `E = $90` with a $10 buffer (at least ⌊headroom / 2⌋), and the episode closes
/// EXACTLY what it closes at rate 0 (P1): the same single trade, no ADL, 6 left open.
#[test]
fn a_partial_cross_liquidation_pays_at_most_half_its_headroom_and_closes_what_rate_0_closes() {
    let run = |bps: u32| {
        let mut ctx = make_ctx();
        set_fee_rate(&mut ctx, M1, bps);
        long_10_on_m1(&mut ctx, usd(300));
        rest(&mut ctx, MAKER, M1, BUY, px(80), 4);
        let ledger = Ledger::open(&mut ctx);
        let if0 = insurance_fund(&mut ctx);
        let logs = tick(&mut ctx, M1, px(80));
        ledger.check(&mut ctx, "after the tick");
        let trades: Vec<_> =
            evs::<Trade>(&logs).iter().map(|t| (t.taker, t.maker, t.quantity, t.price)).collect();
        let fee = insurance_fund(&mut ctx) - if0;
        let f = fold(&mut ctx, ALICE);
        (trades, adls(&logs), pos(&mut ctx, ALICE, M1).amount, fee, f, logs)
    };
    let (t0, a0, left0, fee0, f0, _) = run(0);
    let (t5, a5, left5, fee5, f5, logs) = run(5_000);
    assert_eq!((t5, a5, left5), (t0, a0, left0), "the fee changed what the episode closed");
    assert_eq!(left5, 6);
    assert_eq!(fee0, 0);
    assert_eq!(fee5, 10_000_000, "half the $20 headroom, under the 19_999_999 due");
    assert_eq!(evs::<Liquidation>(&logs)[0].reward, 10_000_000);
    assert_eq!((f0.e, f5.e), (100_000_000, 90_000_000));
    assert_eq!(f5.cross_mm, 80_000_000);
    assert!(f5.e - f5.cross_mm >= (f0.e - f0.cross_mm) / 2, "a buffer of at least half");
    let ended = evs::<CrossLiquidationEnded>(&logs);
    assert_eq!(ended[0].crossMarginBalance, 90_000_000);
}

/// **Q34 — the 3/10 variant (vault spec §13.4, new): the uncapped fee would cascade.** The book has
/// only 3: after the IOC `E = $100` against `Σ MM = $93.33` — just restored. The phase's due is
/// `⌊100M × 40M × 5000 / (133.33M × 10_000)⌋ = 15_000_000`; uncapped it would take `E` to $85, back
/// under maintenance, and the other 7 would go to BOB by ADL at the mark. Capped at half the
/// $6.67 headroom the fee is 3_333_333: `E = 96_666_667 ≥ 93_333_333`, the episode stops, no
/// `Adl`, 7 stay ALICE's, the buffer 3_333_334.
#[test]
fn a_partial_cross_liquidation_whose_uncapped_fee_would_cascade_stops_with_seven_left() {
    let mut ctx = make_ctx();
    set_fee_rate(&mut ctx, M1, 5_000);
    long_10_on_m1(&mut ctx, usd(300));
    rest(&mut ctx, MAKER, M1, BUY, px(80), 3);
    let ledger = Ledger::open(&mut ctx);
    let if0 = insurance_fund(&mut ctx);

    let logs = tick(&mut ctx, M1, px(80));
    ledger.check(&mut ctx, "after the tick");
    assert!(adls(&logs).is_empty(), "the fee did not push the account back under: no ADL");
    assert_eq!(pos(&mut ctx, ALICE, M1).amount, 7);
    assert_eq!(pos(&mut ctx, BOB, M1).amount, -10, "BOB untouched");
    assert_eq!(insurance_fund(&mut ctx) - if0, 3_333_333);
    assert_eq!(evs::<Liquidation>(&logs)[0].reward, 3_333_333);
    let f = fold(&mut ctx, ALICE);
    assert_eq!((f.e, f.cross_mm), (96_666_667, 93_333_333));
    assert_eq!(f.e - f.cross_mm, 3_333_334, "the buffer left");
    assert!(!flagged(&mut ctx, ALICE));
}

/// When the book absorbs the whole IOC the position is closed in one step, and the clearance fee is
/// half of what the close left (O17, testnet 5000 bps): `E_after = $100`, the one leg's share is
/// all of it (`ΔMM = Σ MM_before`) and the headroom is all of it (nothing left to maintain), so the
/// fee is $50 — wallet → insurance fund. (Under the former notional rule it was 1.25% of the $800
/// closed, $10.)
#[test]
fn a_cross_liquidation_the_book_absorbs_closes_the_position_and_charges_the_notional_fee() {
    let mut ctx = make_ctx();
    set_fee_rate(&mut ctx, M1, 5_000);
    long_10_on_m1(&mut ctx, usd(300));
    rest(&mut ctx, MAKER, M1, BUY, px(80), 10);
    let ledger = Ledger::open(&mut ctx);
    let if0 = insurance_fund(&mut ctx);

    let logs = tick(&mut ctx, M1, px(80));
    ledger.check(&mut ctx, "after the tick");
    assert_eq!(pos(&mut ctx, ALICE, M1).amount, 0);
    assert_eq!(wallet(&mut ctx, ALICE), usd(300 - 200 - 50));
    assert_eq!(insurance_fund(&mut ctx) - if0, i128::from(usd(50)));
    assert_eq!(evs::<Liquidation>(&logs)[0].reward, usd(50) as u64);
    let ended = evs::<CrossLiquidationEnded>(&logs);
    assert_eq!((ended.len(), ended[0].totalCrossMaintMargin), (1, 0), "no cross position left");
    assert!(!flagged(&mut ctx, ALICE));
}

/// **P3 — the cross fee is a share of `max(0, E_after)`, so it never makes `E` negative.** The
/// same close with $205 in the wallet: `E_after = $5`, so the fee is $2.50 and the wallet keeps the
/// other $2.50. (Under the former rule the $10 notional fee was cut to the $5 and the wallet ended
/// at 0.)
#[test]
fn a_cross_clearance_fee_is_capped_at_the_post_close_equity() {
    let mut ctx = make_ctx();
    set_fee_rate(&mut ctx, M1, 5_000);
    long_10_on_m1(&mut ctx, usd(205));
    rest(&mut ctx, MAKER, M1, BUY, px(80), 10);
    let ledger = Ledger::open(&mut ctx);
    let if0 = insurance_fund(&mut ctx);

    let logs = tick(&mut ctx, M1, px(80));
    ledger.check(&mut ctx, "after the tick");
    assert_eq!(evs::<Liquidation>(&logs)[0].reward, 2_500_000);
    assert_eq!(wallet(&mut ctx, ALICE), 2_500_000);
    assert_eq!(insurance_fund(&mut ctx) - if0, 2_500_000);
}

/// **`Σ MM_before = 0` is reachable, and charges `⌊E_after × bps / 10_000⌋`** (vault spec §13.2,
/// §13.6 v0.4) — through the engine, not only on the pure formula
/// (`phase_fee_tests::a_zero_sigma_mm_before_charges_the_whole_equity_left`). On a market of 8
/// base decimals a contract at $100 is worth ONE quote unit, so ALICE's CROSSED long of 5 bought
/// at $120 (6 units of notional) is worth 5 at the $100 mark: `MM = ⌊5 / 6⌋ = 0`. With her wallet
/// at 0 her `E = −1 < Σ MM = 0`: below maintenance with a maintenance margin of zero. The share
/// of the deficit is all of it (`Σ MM = 0`), so the IOC sells the 5 at the $120 bankruptcy price —
/// and MAKER's $180 bid fills it better than its limit: 9 units of proceeds, `E_after = 3`, the
/// account closed out. The phase pays `⌊3 × 5000 / 10_000⌋ = 1` — neither 0 (a dead branch) nor
/// the whole 3.
#[test]
fn a_dust_leg_whose_maintenance_floors_to_zero_pays_half_of_what_its_close_leaves() {
    let mut ctx = make_ctx();
    let mut mk = storage::load_market(&mut ctx, M1).unwrap().unwrap();
    mk.base_decimals = 8;
    storage::save_market(&mut ctx, &mk).unwrap();
    set_fee_rate(&mut ctx, M1, 5_000);
    trade(&mut ctx, M1, ALICE, BOB, BUY, px(120), 5);
    set_wallet(&mut ctx, ALICE, 0);
    rest(&mut ctx, MAKER, M1, BUY, px(180), 5);
    let f = fold(&mut ctx, ALICE);
    assert_eq!((f.e, f.cross_mm, f.has_cross), (-1, 0, true));
    assert!(f.below_cross_maintenance(), "E = −1 < Σ MM = 0");
    let ledger = Ledger::open(&mut ctx);
    let if0 = insurance_fund(&mut ctx);

    let logs = tick(&mut ctx, M1, px(100));
    ledger.check(&mut ctx, "after the tick");
    let close: Vec<(u8, u64, u64)> = evs::<OrderPlaced>(&logs)
        .iter()
        .filter(|o| o.user == ALICE)
        .map(|o| (o.side, o.price, o.quantity))
        .collect();
    assert_eq!(close, [(SELL, px(120), 5)], "the IOC at the bankruptcy price of the whole deficit");
    let t: Vec<(Address, u64, u64)> =
        evs::<Trade>(&logs).iter().map(|t| (t.maker, t.quantity, t.price)).collect();
    assert_eq!(t, [(MAKER, 5, px(180))], "filled better than its limit");
    assert!(adls(&logs).is_empty());
    assert_eq!(pos(&mut ctx, ALICE, M1).amount, 0);
    let liq = evs::<Liquidation>(&logs);
    assert_eq!((liq.len(), liq[0].reward), (1, 1), "⌊E_after 3 × 5000 / 10_000⌋");
    assert_eq!(insurance_fund(&mut ctx) - if0, 1);
    assert_eq!(wallet(&mut ctx, ALICE), 2, "0 + the 3 her close realized (9 − 6) − the fee of 1");
    assert!(!flagged(&mut ctx, ALICE));
}

/// **R5, solvent — the book-unfillable rest goes to ADL at the MARK** while the account has
/// equity: no bids at all, `E = $100 ≥ 0`, so BOB (the only opposite holder) takes the 10 at $80 —
/// economically neutral for him — and ALICE keeps her `E`.
#[test]
fn the_unfilled_rest_is_adld_at_the_mark_while_the_account_has_equity() {
    let mut ctx = make_ctx();
    long_10_on_m1(&mut ctx, usd(300));
    let ledger = Ledger::open(&mut ctx);

    let logs = tick(&mut ctx, M1, px(80));
    ledger.check(&mut ctx, "after the tick");
    assert!(evs::<Trade>(&logs).is_empty(), "nothing in the book");
    assert_eq!(adls(&logs), vec![(ALICE, BOB, M1, 10, px(80))]);
    assert_eq!(pos(&mut ctx, ALICE, M1).amount, 0);
    assert_eq!(pos(&mut ctx, BOB, M1).amount, 0);
    assert_eq!(wallet(&mut ctx, ALICE), usd(100), "she keeps her equity");
    assert!(!flagged(&mut ctx, ALICE));
}

/// **R5, bankrupt — ADL at the MM-share bankruptcy price, and no fee.** `E = −$100` at $80: the
/// bankruptcy price is the one at which the close realizes `uPnL − E`, i.e. $90 — ABOVE the mark
/// for an insolvent long — so BOB, the winner, absorbs the $100 deficit (he books +$100 where the
/// mark would have given him +$200) and ALICE's wallet ends at exactly 0: not negative, nothing for
/// the insurance fund. The IOC's limit is that same $90 (band off), above every bid, so the book
/// leg fills nothing. The fee is a share of `E_after = 0`: nothing. (0 because $90 is exact: a
/// price that rounds leaves dust for the fee — the next test.)
#[test]
fn a_bankrupt_account_is_adld_at_its_bankruptcy_price_and_pays_no_fee() {
    let mut ctx = make_ctx();
    set_fee_rate(&mut ctx, M1, 5_000);
    long_10_on_m1(&mut ctx, usd(100));
    rest(&mut ctx, MAKER, M1, BUY, px(80), 10);
    let ledger = Ledger::open(&mut ctx);
    let (if0, bob_w0) = (insurance_fund(&mut ctx), wallet(&mut ctx, BOB));
    let bob_silo = pos(&mut ctx, BOB, M1).margin;

    let logs = tick(&mut ctx, M1, px(80));
    ledger.check(&mut ctx, "after the tick");
    let close: Vec<OrderPlaced> =
        evs::<OrderPlaced>(&logs).into_iter().filter(|o| o.user == ALICE).collect();
    assert_eq!(close[0].price, px(90));
    assert!(evs::<Trade>(&logs).is_empty(), "the $80 bids are under the limit");
    assert_eq!(adls(&logs), vec![(ALICE, BOB, M1, 10, px(90))]);
    assert_eq!(wallet(&mut ctx, ALICE), 0, "the deficit went to the winner, not below zero");
    assert_eq!(wallet(&mut ctx, BOB) - bob_w0, bob_silo + usd(100));
    assert_eq!(evs::<Liquidation>(&logs)[0].reward, 0);
    assert_eq!(insurance_fund(&mut ctx), if0);
    assert_eq!(evs::<CrossLiquidationStarted>(&logs)[0].crossMarginBalance, i128::from(usd(-100)));
    assert!(!flagged(&mut ctx, ALICE));
}

/// **…but a non-round deficit pays a share of the bankruptcy price's ROUNDING DUST.** The devnet
/// liquidation gate's `cross-bankrupt` case on its own numbers (2026-10-27), where the harness had
/// asserted 0 and the engine charged 99 (all of it, under the former 50 bps of the notional); at
/// the testnet 5000 bps of what the close left it is 49 (vault spec §13.4). (The test above pays 0
/// only because its $90 is exact.)
///
/// M2 re-gridded as BTC-PERP — base 3 / price 2 decimals, tick 10, so `calc_value(P, q) = 10·P·q`
/// exactly — at 5000 bps, band off. ALICE: CROSSED long 0.01 (`amount` 10) @ $100,000 at 3x against
/// BOB, cross wallet 341_039_999 after it (the gate's 342_039_999 less its 1_000_000 taker fee).
/// The tick to $63,260.10 leaves `E = 341_039_999 − 367_399_000 = −26_359_001` against
/// `Σ MM = 105_433_500`: bankrupt, the one leg's share is all of `E`, so the close targets a
/// notional of `632_601_000 + 26_359_001 = 658_960_001`, and the MM-share bankruptcy price rounds
/// UP to 6_589_601 — 99 over the target, the most a 10-lot can overshoot here
/// (`calc_value(1, 10) − 1`). The empty book fills nothing, BOB takes the 10 by ADL at that price,
/// `E_after = 99`, and the account is closed out, so the fee is `⌊99 / 2⌋ = 49`: that much of the
/// dust goes to the insurance fund, the wallet keeps 50.
#[test]
fn a_bankrupt_cross_account_pays_its_bankruptcy_price_rounding_dust_as_the_clearance_fee() {
    const P_B: u64 = 6_589_601;
    let mut ctx = make_ctx();
    let mut mk = storage::load_market(&mut ctx, M2).unwrap().unwrap();
    mk.base_decimals = 3;
    mk.tick_size = 10;
    mk.mark_price = 10_000_000;
    mk.liquidation_fee_rate_bps = 5_000;
    storage::save_market(&mut ctx, &mk).unwrap();
    trade(&mut ctx, M2, ALICE, BOB, BUY, 10_000_000, 10);
    set_wallet(&mut ctx, ALICE, 341_039_999);
    let ledger = Ledger::open(&mut ctx);
    let (if0, bob_w0) = (insurance_fund(&mut ctx), wallet(&mut ctx, BOB));
    let bob_silo = pos(&mut ctx, BOB, M2).margin;

    let logs = tick(&mut ctx, M2, 6_326_010);
    ledger.check(&mut ctx, "after the tick");
    let started = evs::<CrossLiquidationStarted>(&logs);
    assert_eq!(
        (started.len(), started[0].crossMarginBalance, started[0].totalCrossMaintMargin),
        (1, -26_359_001, 105_433_500),
        "the gate's plan: E and Σ MM at the trigger mark"
    );
    let close: Vec<OrderPlaced> =
        evs::<OrderPlaced>(&logs).into_iter().filter(|o| o.user == ALICE).collect();
    assert_eq!((close.len(), close[0].price), (1, P_B), "the IOC at the bankruptcy price");
    assert!(evs::<Trade>(&logs).is_empty(), "nothing in the book");
    assert_eq!(adls(&logs), vec![(ALICE, BOB, M2, 10, P_B)]);
    let overshoot = crate::math::calc_value(P_B, 10, 3, 2).unwrap() - 658_960_001;
    assert_eq!(overshoot, 99, "the rounding overshoot over the target notional");
    assert_eq!(overshoot, crate::math::calc_value(1, 10, 3, 2).unwrap() - 1, "the tight bound");

    let liq = evs::<Liquidation>(&logs);
    assert_eq!(liq.len(), 1);
    assert_eq!(
        (liq[0].user, liq[0].marketId, liq[0].amount, liq[0].reward, liq[0].marginType),
        (ALICE, M2, 10, overshoot / 2, CROSSED),
        "the fee is half of E_after = the overshoot, floored"
    );
    assert_eq!(liq[0].reward, 49);
    assert_eq!(insurance_fund(&mut ctx) - if0, 49, "half the dust went to the fund");
    assert_eq!(wallet(&mut ctx, ALICE), 50, "+99 left by the close, −49 clearance fee");
    assert_eq!(
        wallet(&mut ctx, BOB) - bob_w0,
        bob_silo + 1_000_000_000 - 658_960_100,
        "BOB: his silo plus the short's gain to the bankruptcy price"
    );
    let ended = evs::<CrossLiquidationEnded>(&logs);
    assert_eq!((ended.len(), ended[0].crossMarginBalance), (1, 50));
    assert!(!flagged(&mut ctx, ALICE));
}

/// **`Σ MM == 0`: the whole deficit is the one market's (`share_k = E`).** Maintenance margin
/// truncates, so a dust position owes none, and `E < Σ MM = 0` is then any negative `E`
/// (`cross-margin.md` f2: "`share_k = E·MM_k/ΣMM` (or `E` if `ΣMM == 0`)"). M2 re-gridded with
/// base 6 decimals, so `calc_value(P, q) = ⌊P·q / 100⌋` quote units. ALICE: CROSSED long 5 units at
/// $1.00 (`N = 5`, `MM = ⌊5 / 6⌋ = 0`), wallet set to 1 quote unit. The tick to $0.60 leaves
/// `N = 3`, `uPnL = 3 − 5 = −2`, `E = −1 < Σ MM = 0`. The share is all of `E`, so the close
/// targets a notional of `N − E = 4`: the smallest price with `⌊5·P / 100⌋ ≥ 4`, $0.80 — exactly
/// the price at which closing 5 from a $1.00 entry loses the 1-unit wallet. The IOC goes out at
/// $0.80 (inside the 100% band), the empty book fills nothing, BOB takes the 5 by ADL at $0.80, and
/// ALICE's wallet ends at exactly 0. No division by `Σ MM` anywhere.
#[test]
fn a_bankrupt_account_whose_maintenance_rounds_to_zero_clears_its_deficit_in_its_one_market() {
    let mut ctx = make_ctx();
    let mut mk = storage::load_market(&mut ctx, M2).unwrap().unwrap();
    mk.base_decimals = 6;
    mk.mark_price = 100;
    storage::save_market(&mut ctx, &mk).unwrap();
    trade(&mut ctx, M2, ALICE, BOB, BUY, 100, 5);
    set_wallet(&mut ctx, ALICE, 1);
    let ledger = Ledger::open(&mut ctx);
    let (if0, bob_w0) = (insurance_fund(&mut ctx), wallet(&mut ctx, BOB));
    let bob_silo = pos(&mut ctx, BOB, M2).margin;

    let logs = tick(&mut ctx, M2, 60);
    ledger.check(&mut ctx, "after the tick");
    let started = evs::<CrossLiquidationStarted>(&logs);
    assert_eq!(
        (started.len(), started[0].crossMarginBalance, started[0].totalCrossMaintMargin),
        (1, -1, 0),
        "below maintenance with Σ MM == 0"
    );
    let close: Vec<OrderPlaced> =
        evs::<OrderPlaced>(&logs).into_iter().filter(|o| o.user == ALICE).collect();
    assert_eq!((close.len(), close[0].price), (1, 80), "the IOC at the share = E price");
    assert!(evs::<Trade>(&logs).is_empty(), "nothing in the book");
    assert_eq!(adls(&logs), vec![(ALICE, BOB, M2, 5, 80)]);
    assert_eq!(pos(&mut ctx, ALICE, M2).amount, 0);
    assert_eq!(wallet(&mut ctx, ALICE), 0, "the deficit went to the winner, not below zero");
    // BOB's short 5 from $1.00 closed at $0.80: `⌊500/100⌋ − ⌊400/100⌋ = 1` quote unit of gain.
    assert_eq!(wallet(&mut ctx, BOB) - bob_w0, bob_silo + 1);
    assert_eq!(insurance_fund(&mut ctx), if0);
    assert!(!flagged(&mut ctx, ALICE));
}

/// **Q4 — the IOC limit is the bankruptcy price CLAMPED into the band.** M1's band is 5%; at $80
/// the bankruptcy price ($70) is below the band's lower edge ($76), so the IOC goes out at $76: it
/// takes the 4 bid at $77 and stops there (the $75 bid is outside both the limit and the band),
/// which already restores the account — a partial liquidation.
#[test]
fn the_ioc_limit_is_clamped_into_the_price_band() {
    let mut ctx = make_ctx();
    let mut mk = storage::load_market(&mut ctx, M1).unwrap().unwrap();
    mk.price_band_bps = 500;
    storage::save_market(&mut ctx, &mk).unwrap();
    long_10_on_m1(&mut ctx, usd(300));
    rest(&mut ctx, MAKER, M1, BUY, px(77), 4);
    rest(&mut ctx, MAKER, M1, BUY, px(75), 10);
    let ledger = Ledger::open(&mut ctx);

    let logs = tick(&mut ctx, M1, px(80));
    ledger.check(&mut ctx, "after the tick");
    let close: Vec<OrderPlaced> =
        evs::<OrderPlaced>(&logs).into_iter().filter(|o| o.user == ALICE).collect();
    assert_eq!(close[0].price, px(76), "clamped up from $70 to mark − 5%");
    let t = evs::<Trade>(&logs);
    assert_eq!((t.len(), t[0].quantity, t[0].price), (1, 4, px(77)));
    assert_eq!(pos(&mut ctx, ALICE, M1).amount, 6);
    assert!(!flagged(&mut ctx, ALICE));
}

// ── The episode: several markets ────────────────────────────────────────────────

/// ALICE: CROSSED 3x longs of 10 on M1 (against BOB) and M2 (against CAROL) at $100, the wallet `w`
/// left after both.
fn longs_on_m1_and_m2(ctx: &mut TestCtx, w: i64) {
    trade(ctx, M1, ALICE, BOB, BUY, px(100), 10);
    trade(ctx, M2, ALICE, CAROL, BUY, px(100), 10);
    set_wallet(ctx, ALICE, w);
}

/// **Q5 / D4 — a bankrupt account's deficit is split by maintenance margin.** M2's mark sits at
/// $90 (stored, no tick) and M1 ticks to $70: `E = $200 − $300 − $100 = −$200` against
/// `MM_1 = $116.67`, `MM_2 = $150`. The episode closes M1 first (the trigger), then M2, each by ADL
/// at its MM-share bankruptcy price: M1's share is `−$87.50` ($78.75, above its $70 mark), and with
/// the ratio `E / Σ MM` preserved by that close, M2's is `−$112.50` ($101.25, above its $90 mark).
/// The winners absorb the deficit in proportion to the markets' MM — BOB $87.50, CAROL $112.50 —
/// and ALICE's wallet ends at zero, not below.
#[test]
fn a_bankrupt_multi_market_account_splits_its_deficit_by_maintenance_margin() {
    let mut ctx = make_ctx();
    longs_on_m1_and_m2(&mut ctx, usd(200));
    set_mark(&mut ctx, M2, px(90));
    let ledger = Ledger::open(&mut ctx);

    let logs = tick(&mut ctx, M1, px(70));
    ledger.check(&mut ctx, "after the tick");
    let liq: Vec<u64> = evs::<Liquidation>(&logs).iter().map(|l| l.marketId).collect();
    assert_eq!(liq, vec![M1, M2], "the trigger market first");
    let a = adls(&logs);
    assert_eq!(a.len(), 2);
    let near = |p: u64, want: u64| p.abs_diff(want) <= 1;
    assert_eq!((a[0].0, a[0].1, a[0].2, a[0].3), (ALICE, BOB, M1, 10));
    assert!(near(a[0].4, 7_875), "M1 at its MM-share price: {}", a[0].4);
    assert_eq!((a[1].0, a[1].1, a[1].2, a[1].3), (ALICE, CAROL, M2, 10));
    assert!(near(a[1].4, 10_125), "M2 at its MM-share price: {}", a[1].4);
    let w = wallet(&mut ctx, ALICE);
    assert!((0..usd(1)).contains(&w), "ends at zero (rounded in the account's favour): {w}");
    assert!(!flagged(&mut ctx, ALICE));
}

/// **Q10 — a STALE market is skipped, and its own tick resumes the episode.** The block clock is at
/// 10,000 and M2's mark was never published by its oracle (index timestamp 0 — far older than
/// `3 × 15 s`). M1's tick runs the episode: M1 closes, M2 is skipped, the account is still below
/// maintenance, so the flag STAYS — the account may only reduce (`-2023`) — and no `Ended` is
/// emitted. M2's own tick (fresh: its mark is this transaction's) finds the flagged account in its
/// registry and finishes the job.
#[test]
fn a_stale_market_is_skipped_and_its_own_tick_resumes_the_episode() {
    let mut ctx = make_ctx();
    longs_on_m1_and_m2(&mut ctx, usd(200));
    set_mark(&mut ctx, M2, px(90));
    ctx.block.timestamp = U256::from(10_000);
    let ledger = Ledger::open(&mut ctx);

    let logs = tick_at(&mut ctx, M1, px(70), 10_000);
    ledger.check(&mut ctx, "after M1's tick");
    let liq: Vec<u64> = evs::<Liquidation>(&logs).iter().map(|l| l.marketId).collect();
    assert_eq!(liq, vec![M1], "M2's mark is stale: skipped");
    assert_eq!(pos(&mut ctx, ALICE, M1).amount, 0);
    assert_eq!(pos(&mut ctx, ALICE, M2).amount, 10);
    assert!(evs::<CrossLiquidationEnded>(&logs).is_empty());
    assert!(flagged(&mut ctx, ALICE));
    assert!(fold(&mut ctx, ALICE).below_cross_maintenance());
    // In between: only reducing orders. (M3 re-stamped fresh at the new clock — v46 C — so the
    // order meets `-2023`, not the own-market stale check that comes first.)
    set_mark(&mut ctx, M3, px(100));
    rejects(
        &mut ctx,
        ALICE,
        &order(M3, BUY, px(100), 1, GTC),
        crate::trading::IN_LIQUIDATION_REJECT,
    );

    let logs = tick_at(&mut ctx, M2, px(90), 10_005);
    ledger.check(&mut ctx, "after M2's tick");
    let liq: Vec<u64> = evs::<Liquidation>(&logs).iter().map(|l| l.marketId).collect();
    assert_eq!(liq, vec![M2]);
    assert!(evs::<CrossLiquidationStarted>(&logs).is_empty(), "the same episode, resumed");
    assert_eq!(evs::<CrossLiquidationEnded>(&logs).len(), 1);
    assert_eq!(pos(&mut ctx, ALICE, M2).amount, 0);
    assert!(!flagged(&mut ctx, ALICE));
    let w = wallet(&mut ctx, ALICE);
    assert!((0..usd(1)).contains(&w), "{w}");
}

/// **A stale leg sets no ADL price** (P3 review). ALICE: cross longs of 20 on M1 and 2 on M2 at
/// $100, $700 in the wallet. M2 ticks a wick to $50 — she is still healthy (`E = $600 ≥ $350`) —
/// and its oracle then goes silent. 46 s later M1 ticks to $67: `E = −$60` (the wick's −$100
/// included) `< Σ MM`, and M2 is skipped as stale. M1's rest used to go to ADL at its MM-share
/// bankruptcy price ≈ $69.79: BOB, the winner, paid ≈ $55.83 of a deficit that existed only at
/// M2's stale price, and when M2 printed $100 again ALICE was healthy holding the difference. Now
/// it goes at the MARK, BOB neutral, the deficit waits on the account: ALICE keeps exactly what
/// the same close with no wick leaves her ($40), and M2's next print ends the episode.
#[test]
fn a_stale_leg_sets_no_adl_price_the_rest_goes_at_the_mark() {
    let mut ctx = make_ctx();
    trade(&mut ctx, M1, ALICE, BOB, BUY, px(100), 20);
    trade(&mut ctx, M2, ALICE, CAROL, BUY, px(100), 2);
    set_wallet(&mut ctx, ALICE, usd(700));
    ctx.block.timestamp = U256::from(1_000);
    let logs = tick_at(&mut ctx, M2, px(50), 1_000);
    assert!(evs::<Liquidation>(&logs).is_empty(), "healthy after the wick");
    let ledger = Ledger::open(&mut ctx);
    let bob_w0 = wallet(&mut ctx, BOB) + pos(&mut ctx, BOB, M1).margin;

    ctx.block.timestamp = U256::from(1_046);
    let logs = tick_at(&mut ctx, M1, px(67), 1_046);
    ledger.check(&mut ctx, "after M1's tick");
    assert_eq!(evs::<CrossLiquidationStarted>(&logs)[0].crossMarginBalance, i128::from(usd(-60)));
    assert_eq!(adls(&logs), vec![(ALICE, BOB, M1, 20, px(67))], "at the mark");
    assert_eq!(
        wallet(&mut ctx, BOB) - bob_w0,
        usd(20 * 33),
        "BOB books exactly his gain at the mark"
    );
    assert_eq!(wallet(&mut ctx, ALICE), usd(40));
    assert_eq!(pos(&mut ctx, ALICE, M2).amount, 2, "the stale leg is not closed");
    assert!(flagged(&mut ctx, ALICE), "still below maintenance at M2's stale mark");

    ctx.block.timestamp = U256::from(1_050);
    let logs = tick_at(&mut ctx, M2, px(100), 1_050);
    ledger.check(&mut ctx, "after M2's tick");
    assert!(evs::<Liquidation>(&logs).is_empty());
    assert_eq!(evs::<CrossLiquidationEnded>(&logs).len(), 1);
    assert!(!flagged(&mut ctx, ALICE));
    assert_eq!((wallet(&mut ctx, ALICE), pos(&mut ctx, ALICE, M2).amount), (usd(40), 2));
}

/// **Detection completeness and the close order.** ALICE holds a long of 20 on M1 (the larger MM)
/// and 5 on M2. A tick of M1 that leaves her healthy does nothing. M2's tick to $60 takes her ACCOUNT
/// under maintenance (`E = $350 < $383.33`) — it is caught on M2's tick, and M2, the trigger, closes
/// FIRST although M1's MM is larger: the 5 at $60 restore her (`E = $350 ≥ $333.33`), so M1 is never
/// touched.
#[test]
fn the_account_is_caught_on_the_tick_of_the_market_that_moved_which_closes_first() {
    let mut ctx = make_ctx();
    trade(&mut ctx, M1, ALICE, BOB, BUY, px(100), 20);
    trade(&mut ctx, M2, ALICE, CAROL, BUY, px(100), 5);
    set_wallet(&mut ctx, ALICE, usd(550));
    rest(&mut ctx, MAKER, M2, BUY, px(60), 5);
    let ledger = Ledger::open(&mut ctx);

    let logs = tick(&mut ctx, M1, px(100));
    assert!(evs::<CrossLiquidationStarted>(&logs).is_empty(), "healthy: nothing");

    let logs = tick(&mut ctx, M2, px(60));
    ledger.check(&mut ctx, "after M2's tick");
    let started = evs::<CrossLiquidationStarted>(&logs);
    assert_eq!((started.len(), started[0].triggerMarketId), (1, M2));
    let liq: Vec<u64> = evs::<Liquidation>(&logs).iter().map(|l| l.marketId).collect();
    assert_eq!(liq, vec![M2]);
    assert_eq!(pos(&mut ctx, ALICE, M2).amount, 0);
    assert_eq!(pos(&mut ctx, ALICE, M1).amount, 20, "the stop condition held before M1");
    assert!(!flagged(&mut ctx, ALICE));
}

// ── Cancel-all, isolated markets included ──────────────────────────────────────

/// **Q2 / R3 — every open order of the account goes, in every market of its index:** a conditional
/// stop on the liquidated market, a book order on her ISOLATED market and one on a market where she
/// holds nothing — each with reason 3. Her ISOLATED position is left exactly as it was: the episode
/// closes CROSS positions only.
#[test]
fn a_mixed_account_has_every_order_cancelled_and_its_isolated_position_untouched() {
    let mut ctx = make_ctx();
    set_type(&mut ctx, ALICE, M2, ISOLATED);
    set_leverage(&mut ctx, ALICE, M2, 1);
    trade(&mut ctx, M1, ALICE, BOB, BUY, px(100), 10);
    trade(&mut ctx, M2, ALICE, CAROL, SELL, px(100), 5);
    ok(
        &mut ctx,
        ALICE,
        &placeAlgoOrderCall {
            algoType: 0,
            marketId: M1,
            side: SELL,
            orderType: 1,
            triggerPrice: px(50),
            price: 0,
            quantity: 10,
            tif: 0,
            workingType: 0,
            clientAlgoId: FixedBytes::default(),
            flags: RO,
        }
        .abi_encode(),
    );
    let stop = storage::load_user_algo_orders(&mut ctx, ALICE, M1).unwrap()[0];
    let iso_bid = rest(&mut ctx, ALICE, M2, BUY, px(90), 1);
    let m3_bid = rest(&mut ctx, ALICE, M3, BUY, px(50), 1);
    set_wallet(&mut ctx, ALICE, usd(300));
    let iso_before = pos(&mut ctx, ALICE, M2);
    let ledger = Ledger::open(&mut ctx);

    let logs = tick(&mut ctx, M1, px(80));
    ledger.check(&mut ctx, "after the tick");
    let mut cancels: Vec<([u8; 32], u64, u8)> = evs::<OrderCancelled>(&logs)
        .iter()
        .filter(|c| c.user == ALICE)
        .map(|c| (c.orderId.0, c.marketId, c.reason))
        .collect();
    cancels.sort();
    let mut want = vec![(iso_bid, M2, CANCEL_LIQUIDATION), (m3_bid, M3, CANCEL_LIQUIDATION)];
    want.sort();
    assert_eq!(cancels, want);
    let algo: Vec<([u8; 32], u8)> = evs::<AlgoOrderCancelled>(&logs)
        .iter()
        .filter(|c| c.user == ALICE)
        .map(|c| (c.algoId.0, c.reason))
        .collect();
    assert_eq!(algo, vec![(stop, CANCEL_LIQUIDATION)]);
    for m in MARKETS {
        assert_eq!(storage::book_order_count(&mut ctx, ALICE, m).unwrap(), 0);
        assert!(storage::load_user_algo_orders(&mut ctx, ALICE, m).unwrap().is_empty());
    }
    assert_eq!(pos(&mut ctx, ALICE, M1).amount, 0, "the cross position closed (ADL at mark)");
    let iso = pos(&mut ctx, ALICE, M2);
    assert_eq!(
        (iso.amount, iso.v_quote_balance, iso.margin),
        (iso_before.amount, iso_before.v_quote_balance, iso_before.margin),
        "the isolated position is untouched"
    );
    assert!(!flagged(&mut ctx, ALICE));
}

/// A reduce-only STOP_MARKET SELL of `qty` on `m`, triggered at `trigger` — NOT position-bound, so
/// it may be placed with no position in `m` at all.
fn stop_sell(m: u64, trigger: u64, qty: u64) -> Vec<u8> {
    placeAlgoOrderCall {
        algoType: 0,
        marketId: m,
        side: SELL,
        orderType: 1,
        triggerPrice: trigger,
        price: 0,
        quantity: qty,
        tif: 0,
        workingType: 0,
        clientAlgoId: FixedBytes::default(),
        flags: RO,
    }
    .abi_encode()
}

/// **R3 — the cancel-all reaches a conditional order in a market where the account holds NOTHING
/// else** (P3 review). ALICE's reduce-only stop on M3, with no position and no book order there:
/// the per-user market index used to count only positions and book orders, so M3 was not in it,
/// the episode never visited M3, and the stop outlived the liquidation — later reducing a position
/// she opened after it, at a trigger set before she was liquidated (and `setMarginType(M3)` stayed
/// `-4047`). A conditional order now makes its market a member of the index like a book order
/// does: it is cancelled with the rest (reason 3), and the index forgets M3 once nothing is left.
#[test]
fn the_cancel_all_reaches_a_conditional_order_in_a_market_with_nothing_else() {
    let mut ctx = make_ctx();
    trade(&mut ctx, M1, ALICE, BOB, BUY, px(100), 10);
    ok(&mut ctx, ALICE, &stop_sell(M3, px(50), 1));
    let stop = storage::load_user_algo_orders(&mut ctx, ALICE, M3).unwrap()[0];
    assert_eq!(storage::load_user_markets(&mut ctx, ALICE).unwrap(), vec![M1, M3]);
    set_wallet(&mut ctx, ALICE, usd(300));
    let ledger = Ledger::open(&mut ctx);

    let logs = tick(&mut ctx, M1, px(80));
    ledger.check(&mut ctx, "after the tick");
    assert_eq!(evs::<CrossLiquidationStarted>(&logs).len(), 1);
    let algo: Vec<([u8; 32], u64, u8)> = evs::<AlgoOrderCancelled>(&logs)
        .iter()
        .filter(|c| c.user == ALICE)
        .map(|c| (c.algoId.0, c.marketId, c.reason))
        .collect();
    assert_eq!(algo, vec![(stop, M3, CANCEL_LIQUIDATION)]);
    assert!(storage::load_user_algo_orders(&mut ctx, ALICE, M3).unwrap().is_empty());
    assert!(storage::load_user_markets(&mut ctx, ALICE).unwrap().is_empty(), "flat, order-free");
}

/// A conditional order counts toward `MAX_USER_MARKETS` like a book order: with conditionals in
/// 16 markets, one in a 17th is refused before any write — and so is a book order there. A
/// conditional in a market already in the index is admitted.
#[test]
fn a_conditional_order_counts_toward_the_user_market_cap() {
    let mut ctx = make_ctx();
    for id in 4..=17 {
        crate::tests::save_live_market(&mut ctx, &market(id)).unwrap();
    }
    for id in 1..=16 {
        ok(&mut ctx, ALICE, &stop_sell(id, px(50), 1));
    }
    assert_eq!(storage::load_user_markets(&mut ctx, ALICE).unwrap().len(), 16);
    rejects(
        &mut ctx,
        ALICE,
        &stop_sell(17, px(50), 1),
        "placeAlgoOrder: user market limit reached (16 markets)",
    );
    rejects(
        &mut ctx,
        ALICE,
        &order(17, BUY, px(50), 1, GTC),
        "placeOrder: user market limit reached (16 markets)",
    );
    ok(&mut ctx, ALICE, &stop_sell(16, px(40), 1));
}

// ── Budget and continuation ─────────────────────────────────────────────────────

/// **Out of budget, the episode records a CONTINUATION, and the drain resumes it.** ALICE is under
/// maintenance (marks stored, no tick) with orders in all three markets and cross longs on M1/M2.
/// An episode run with a budget of 2 cancels M1's and M2's orders and stops: the flag is set, M3's
/// order is still resting, nothing is closed, and the continuation is on M1 (the first market of the
/// close order still holding a cross position) — its `deferred_work` bit. In between the account
/// may only reduce. `drainDeferredWork(M1)` resumes the episode from M1's registry: M3's order is
/// cancelled, both markets close, the flag clears and the bit is cleared with nothing left.
#[test]
fn an_episode_out_of_budget_records_a_continuation_the_drain_resumes() {
    let mut ctx = make_ctx();
    trade(&mut ctx, M1, ALICE, BOB, BUY, px(100), 10);
    trade(&mut ctx, M2, ALICE, CAROL, BUY, px(100), 10);
    for m in MARKETS {
        rest(&mut ctx, ALICE, m, BUY, px(50), 1);
    }
    set_wallet(&mut ctx, ALICE, usd(300));
    set_mark(&mut ctx, M1, px(80));
    let ledger = Ledger::open(&mut ctx);
    assert!(fold(&mut ctx, ALICE).below_cross_maintenance());

    let caller = EpisodeCaller { sweep_market: None, fresh_markets: &[], liquidator: KEEPER };
    let (mut budget, mut adl_budget, mut deferred) = (2, 128, false);
    let check = check_cross_account(&mut ctx, ALICE).unwrap();
    let out = liquidate_cross_account(
        &mut ctx,
        ALICE,
        M1,
        caller,
        check,
        &mut budget,
        &mut adl_budget,
        &mut deferred,
        &mut false,
    )
    .unwrap();
    let logs = JournalTr::take_logs(ctx.journal_mut());
    ledger.check(&mut ctx, "after the budgeted episode");
    assert_eq!(out, CrossLiquidationOutcome::Liquidated { ended: false });
    assert_eq!((budget, deferred), (0, false));
    assert_eq!(evs::<CrossLiquidationStarted>(&logs).len(), 1);
    assert!(evs::<Liquidation>(&logs).is_empty());
    assert!(flagged(&mut ctx, ALICE));
    assert_eq!(storage::book_order_count(&mut ctx, ALICE, M1).unwrap(), 0);
    assert_eq!(storage::book_order_count(&mut ctx, ALICE, M2).unwrap(), 0);
    assert_eq!(storage::book_order_count(&mut ctx, ALICE, M3).unwrap(), 1);
    let deferred_of = |ctx: &mut TestCtx, m: u64| {
        storage::load_market(ctx, m).unwrap().unwrap().deferred_work
    };
    assert_eq!(
        (deferred_of(&mut ctx, M1), deferred_of(&mut ctx, M2), deferred_of(&mut ctx, M3)),
        (1, 0, 0)
    );
    rejects(
        &mut ctx,
        ALICE,
        &order(M2, BUY, px(100), 1, GTC),
        crate::trading::IN_LIQUIDATION_REJECT,
    );

    let out = call(&mut ctx, KEEPER, &drainDeferredWorkCall { marketId: M1 }.abi_encode());
    assert!(!out.reverted, "{}", revert_reason(&out));
    let logs = JournalTr::take_logs(ctx.journal_mut());
    ledger.check(&mut ctx, "after the drain");
    assert!(!drainDeferredWorkCall::abi_decode_returns(&out.bytes).unwrap(), "nothing left");
    assert_eq!(storage::book_order_count(&mut ctx, ALICE, M3).unwrap(), 0);
    let liq: Vec<u64> = evs::<Liquidation>(&logs).iter().map(|l| l.marketId).collect();
    assert!(liq.contains(&M1), "the drain closed M1: {liq:?}");
    assert!(!fold(&mut ctx, ALICE).below_cross_maintenance());
    assert!(!flagged(&mut ctx, ALICE));
    assert_eq!(evs::<CrossLiquidationEnded>(&logs).len(), 1);
    assert_eq!(deferred_of(&mut ctx, M1), 0);
}

/// `deferred_work` of market `m`.
fn deferred_of(ctx: &mut TestCtx, m: u64) -> u8 {
    storage::load_market(ctx, m).unwrap().unwrap().deferred_work
}

/// An episode run directly with `budget` steps and no sweep owning it (a continuation is written to
/// its market's `deferred_work`), its logs drained.
fn budgeted_episode(
    ctx: &mut TestCtx,
    user: Address,
    start: u64,
    budget: u32,
) -> CrossLiquidationOutcome {
    let caller = EpisodeCaller { sweep_market: None, fresh_markets: &[], liquidator: KEEPER };
    let (mut budget, mut adl_budget, mut deferred) = (budget, 128, false);
    let check = check_cross_account(ctx, user).unwrap();
    let out = liquidate_cross_account(
        ctx,
        user,
        start,
        caller,
        check,
        &mut budget,
        &mut adl_budget,
        &mut deferred,
        &mut false,
    )
    .unwrap();
    storage::flush_account_snapshots(ctx).unwrap();
    let _ = JournalTr::take_logs(ctx.journal_mut());
    out
}

/// New money from outside the system into `user`'s perp wallet, through `transferToPerp`; the
/// identity's total grows by exactly it.
fn deposit(ctx: &mut TestCtx, ledger: &mut Ledger, user: Address, amount: i64) -> Vec<Log> {
    let a = storage::load_account(ctx, user).unwrap();
    let spot: U256 = a.usdc_balance.clone().into();
    storage::mutate_account(ctx, user, |a| {
        a.usdc_balance = (spot + U256::from(amount as u64)).into();
    })
    .unwrap();
    ledger.total += amount as i128;
    ok(ctx, user, &transferToPerpCall { amount: amount as u64 }.abi_encode())
}

/// **A continuation is resumed by the tick of ANY market the account holds.** ALICE (cross longs on
/// M1 and M2, an order in each of M1–M3) is caught below maintenance and her episode runs out of
/// budget after two cancels: flagged, M3's order still resting, nothing closed, the continuation on
/// M1. It is M2's tick — not M1's — that comes next: its sweep finds the flagged account in M2's
/// registry and resumes the SAME episode from M2 (no second `Started`): M3's order goes, M2 (the
/// market that ticked) closes first, then M1, and the episode ends. M1's bit is still set; M1's
/// drain finds nothing left and clears it.
#[test]
fn an_interrupted_episode_resumes_on_the_tick_of_another_market() {
    let mut ctx = make_ctx();
    longs_on_m1_and_m2(&mut ctx, WALLET);
    for m in MARKETS {
        rest(&mut ctx, ALICE, m, BUY, px(50), 1);
    }
    set_wallet(&mut ctx, ALICE, usd(300));
    set_mark(&mut ctx, M1, px(80));
    let ledger = Ledger::open(&mut ctx);
    assert!(fold(&mut ctx, ALICE).below_cross_maintenance());

    let out = budgeted_episode(&mut ctx, ALICE, M1, 2);
    ledger.check(&mut ctx, "after the budgeted episode");
    assert_eq!(out, CrossLiquidationOutcome::Liquidated { ended: false });
    assert!(flagged(&mut ctx, ALICE));
    assert_eq!(storage::book_order_count(&mut ctx, ALICE, M3).unwrap(), 1);
    assert_eq!((deferred_of(&mut ctx, M1), deferred_of(&mut ctx, M2)), (1, 0));

    let logs = tick(&mut ctx, M2, px(100));
    ledger.check(&mut ctx, "after M2's tick");
    assert!(evs::<CrossLiquidationStarted>(&logs).is_empty(), "the same episode, resumed");
    assert_eq!(storage::book_order_count(&mut ctx, ALICE, M3).unwrap(), 0);
    let liq: Vec<u64> = evs::<Liquidation>(&logs).iter().map(|l| l.marketId).collect();
    assert_eq!(liq, vec![M2, M1], "the market that ticked first");
    assert_eq!(evs::<CrossLiquidationEnded>(&logs).len(), 1);
    assert!(!flagged(&mut ctx, ALICE));
    assert_eq!(deferred_of(&mut ctx, M1), 1, "M2's sweep does not own M1's bit");

    let out = call(&mut ctx, KEEPER, &drainDeferredWorkCall { marketId: M1 }.abi_encode());
    assert!(!drainDeferredWorkCall::abi_decode_returns(&out.bytes).unwrap(), "nothing left");
    let logs = JournalTr::take_logs(ctx.journal_mut());
    assert!(evs::<Liquidation>(&logs).is_empty());
    assert_eq!(deferred_of(&mut ctx, M1), 0);
}

/// **A deposit cures a flagged account; the next tick ends the episode with one write.** ALICE's
/// episode runs out of budget on its one cancel (M3), flagged with nothing closed. In between she
/// is in liquidation mode — an opening order is `-2023`, so is a margin-type switch, while a
/// reduce-only order is accepted and rests — and she deposits enough to be back above maintenance.
/// The flag stays until a tick looks: M2's tick finds her healthy and ENDS the episode (`Ended`,
/// nothing closed, nothing cancelled — her reduce-only order keeps resting), and she may open
/// again.
#[test]
fn a_deposit_cures_a_flagged_account_and_the_next_tick_ends_the_episode() {
    let mut ctx = make_ctx();
    longs_on_m1_and_m2(&mut ctx, WALLET);
    rest(&mut ctx, ALICE, M3, BUY, px(50), 1);
    set_wallet(&mut ctx, ALICE, usd(300));
    set_mark(&mut ctx, M1, px(80));
    let mut ledger = Ledger::open(&mut ctx);

    assert_eq!(
        budgeted_episode(&mut ctx, ALICE, M1, 1),
        CrossLiquidationOutcome::Liquidated { ended: false }
    );
    ledger.check(&mut ctx, "after the budgeted episode");
    assert!(flagged(&mut ctx, ALICE));
    assert_eq!((pos(&mut ctx, ALICE, M1).amount, pos(&mut ctx, ALICE, M2).amount), (10, 10));
    assert_eq!(deferred_of(&mut ctx, M1), 1);

    // Liquidation mode.
    let open = order(M2, BUY, px(90), 1, GTC);
    rejects(&mut ctx, ALICE, &open, crate::trading::IN_LIQUIDATION_REJECT);
    rejects(
        &mut ctx,
        ALICE,
        &setMarginTypeCall { marketId: M3, marginType: ISOLATED }.abi_encode(),
        "setMarginType: -2023 User in liquidation mode now.",
    );
    rest_flags(&mut ctx, ALICE, M2, SELL, px(120), 5, RO);

    // The cure: $1,000 in, E = $1,100 ≥ Σ MM = $300 (and above initial margin, A = $500).
    deposit(&mut ctx, &mut ledger, ALICE, usd(1_000));
    ledger.check(&mut ctx, "after the deposit");
    assert!(!fold(&mut ctx, ALICE).below_cross_maintenance());
    assert!(flagged(&mut ctx, ALICE), "nothing has looked yet");
    rejects(&mut ctx, ALICE, &open, crate::trading::IN_LIQUIDATION_REJECT);

    let logs = tick(&mut ctx, M2, px(100));
    ledger.check(&mut ctx, "after M2's tick");
    assert!(evs::<Liquidation>(&logs).is_empty(), "nothing closed");
    assert!(evs::<OrderCancelled>(&logs).is_empty(), "nothing cancelled");
    let ended = evs::<CrossLiquidationEnded>(&logs);
    assert_eq!((ended.len(), ended[0].marketId), (1, M2));
    assert!(!flagged(&mut ctx, ALICE));
    assert_eq!(storage::book_order_count(&mut ctx, ALICE, M2).unwrap(), 1, "the RO order rests on");
    ok(&mut ctx, ALICE, &order(M2, BUY, px(90), 1, GTC));
}

/// **R1 while flagged: her reduce-only order fills, everything else of hers is frozen.** ALICE
/// (cross long 10 on M1, orders on M2 and M3) is flagged with the continuation on M1 after one
/// cancel. She rests a reduce-only sell of 5 at $80 (Q11 accepts it) and a taker lifts it — a
/// flagged account's reduce-only maker order FILLS (R1) — which takes her back above maintenance.
/// Her opening bid on M3, reached by a seller, is CANCELLED instead of filled (reason 3). M1's
/// drain then finds her healthy and ends the episode with one write.
#[test]
fn a_reduce_only_fill_while_flagged_restores_the_account_and_the_drain_ends_it() {
    let mut ctx = make_ctx();
    long_10_on_m1(&mut ctx, WALLET);
    rest(&mut ctx, ALICE, M2, BUY, px(50), 1);
    let m3_bid = rest(&mut ctx, ALICE, M3, BUY, px(50), 1);
    set_wallet(&mut ctx, ALICE, usd(300));
    set_mark(&mut ctx, M1, px(80));
    let ledger = Ledger::open(&mut ctx);

    budgeted_episode(&mut ctx, ALICE, M1, 1);
    ledger.check(&mut ctx, "after the budgeted episode");
    assert!(flagged(&mut ctx, ALICE));
    assert_eq!(storage::book_order_count(&mut ctx, ALICE, M3).unwrap(), 1);
    assert_eq!(deferred_of(&mut ctx, M1), 1);

    rest_flags(&mut ctx, ALICE, M1, SELL, px(80), 5, RO);
    let logs = ok(&mut ctx, BOB, &order(M1, BUY, px(80), 5, IOC));
    ledger.check(&mut ctx, "after the reduce-only fill");
    let t = evs::<Trade>(&logs);
    assert_eq!((t.len(), t[0].maker, t[0].quantity), (1, ALICE, 5), "R1: it filled");
    assert_eq!(pos(&mut ctx, ALICE, M1).amount, 5);
    assert!(!fold(&mut ctx, ALICE).below_cross_maintenance(), "E = $100 ≥ Σ MM = $66.67");
    assert!(flagged(&mut ctx, ALICE));

    let logs = ok(&mut ctx, CAROL, &order(M3, SELL, px(50), 1, IOC));
    ledger.check(&mut ctx, "after the frozen bid was reached");
    assert!(evs::<Trade>(&logs).is_empty(), "a flagged account's opening order does not fill");
    let c = evs::<OrderCancelled>(&logs);
    assert_eq!((c.len(), c[0].orderId.0, c[0].reason), (1, m3_bid, CANCEL_LIQUIDATION));

    let out = call(&mut ctx, KEEPER, &drainDeferredWorkCall { marketId: M1 }.abi_encode());
    assert!(!out.reverted);
    let logs = JournalTr::take_logs(ctx.journal_mut());
    ledger.check(&mut ctx, "after the drain");
    assert!(evs::<Liquidation>(&logs).is_empty());
    assert_eq!(evs::<CrossLiquidationEnded>(&logs).len(), 1);
    assert!(!flagged(&mut ctx, ALICE));
    assert_eq!(pos(&mut ctx, ALICE, M1).amount, 5, "the rest is hers");
    assert_eq!(deferred_of(&mut ctx, M1), 0);
}

/// **A market whose oracle STOPPED.** As in the stale-skip test, M1's tick closes M1 and skips M2
/// (its mark is older than `3 × 15 s`): flagged, below maintenance, and NO continuation recorded —
/// a same-block retry could not close at a price the oracle no longer publishes. A keeper's
/// `liquidate(ALICE, M2)` meanwhile is no way around the guard: it skips M2 too, writes nothing and
/// fails nothing. Once M2's oracle publishes again (its mark's window fresh — here the fixture
/// stands in for a tick whose own sweep did not reach her), the same `liquidate()` closes M2 and
/// ends the episode.
#[test]
fn a_stopped_oracle_holds_the_market_until_it_publishes_again() {
    let mut ctx = make_ctx();
    longs_on_m1_and_m2(&mut ctx, usd(200));
    set_mark(&mut ctx, M2, px(90));
    ctx.block.timestamp = U256::from(10_000);
    let ledger = Ledger::open(&mut ctx);

    let logs = tick_at(&mut ctx, M1, px(70), 10_000);
    ledger.check(&mut ctx, "after M1's tick");
    let liq: Vec<u64> = evs::<Liquidation>(&logs).iter().map(|l| l.marketId).collect();
    assert_eq!(liq, vec![M1]);
    assert!(flagged(&mut ctx, ALICE));
    assert_eq!((deferred_of(&mut ctx, M1), deferred_of(&mut ctx, M2)), (0, 0), "no continuation");

    let writes = ctx.perp_write_count();
    let logs = ok(&mut ctx, KEEPER, &liquidate(ALICE, M2));
    assert!(logs.is_empty(), "skipped: nothing to log");
    assert_eq!(ctx.perp_write_count(), writes, "and nothing written");
    assert_eq!(pos(&mut ctx, ALICE, M2).amount, 10);
    assert!(flagged(&mut ctx, ALICE));

    storage::save_index_price_state(
        &mut ctx,
        M2,
        &IndexPriceState { index_price: px(90), timestamp: 10_000, ..Default::default() },
    )
    .unwrap();
    // …and the mark with its window, as the push writes them (v46 C: the stale test reads the
    // `Market` mirror, `Market::mark_ts`).
    storage::save_mark(&mut ctx, M2, px(90), 10_000).unwrap();
    let logs = ok(&mut ctx, KEEPER, &liquidate(ALICE, M2));
    ledger.check(&mut ctx, "after liquidate()");
    let liq = evs::<Liquidation>(&logs);
    assert_eq!((liq.len(), liq[0].marketId, liq[0].liquidator), (1, M2, KEEPER));
    assert_eq!(pos(&mut ctx, ALICE, M2).amount, 0);
    assert_eq!(evs::<CrossLiquidationEnded>(&logs).len(), 1);
    assert!(!flagged(&mut ctx, ALICE));
}

// ── Manual liquidate() ──────────────────────────────────────────────────────────

/// `liquidate()` of a CROSSED position judges the ACCOUNT: healthy, refused write-clean; below
/// maintenance, the episode runs from the GIVEN market (M2 here, with the larger MM elsewhere) with
/// the caller as liquidator.
#[test]
fn liquidate_judges_the_account_and_starts_the_episode_at_the_given_market() {
    let mut ctx = make_ctx();
    longs_on_m1_and_m2(&mut ctx, usd(400));
    rejects(
        &mut ctx,
        KEEPER,
        &liquidate(ALICE, M1),
        crate::risk::LIQUIDATE_CROSS_HEALTHY_REJECT,
    );
    set_mark(&mut ctx, M1, px(70));
    let ledger = Ledger::open(&mut ctx);

    let logs = ok(&mut ctx, KEEPER, &liquidate(ALICE, M2));
    ledger.check(&mut ctx, "after liquidate()");
    let started = evs::<CrossLiquidationStarted>(&logs);
    assert_eq!((started.len(), started[0].triggerMarketId), (1, M2));
    let liq = evs::<Liquidation>(&logs);
    assert_eq!((liq[0].marketId, liq[0].liquidator, liq[0].marginType), (M2, KEEPER, CROSSED));
    assert!(!flagged(&mut ctx, ALICE));
    assert!(!fold(&mut ctx, ALICE).below_cross_maintenance());
}

/// The boundary `E == Σ MM` is HEALTHY — the condition is strict, `E < Σ_C MM`
/// (`engineering/account-field-derivation.md` §2.0; `cross-margin.md`) — on the health check the
/// episode itself judges by (`cross_health`, not the fold): `liquidate()` is refused write-clean
/// there, and one quote unit less in the wallet starts the episode. ALICE's long 10 at a $80 mark:
/// `E = W − $200` against `Σ MM = ⌊$800 / 6⌋ = 133_333_333`.
#[test]
fn liquidate_refuses_an_account_exactly_at_cross_maintenance() {
    let mm: i64 = 800 * USD / 6;
    assert_eq!(mm, 133_333_333);
    let mut ctx = make_ctx();
    long_10_on_m1(&mut ctx, usd(200) + mm);
    set_mark(&mut ctx, M1, px(80));
    let h = crate::margin::view::cross_health(&mut ctx, ALICE, None).unwrap();
    assert_eq!((h.e, h.cross_mm, h.has_cross), (mm as i128, mm as i128, true));
    assert!(!h.below_cross_maintenance(), "E == Σ MM is healthy");
    rejects(&mut ctx, KEEPER, &liquidate(ALICE, M1), crate::risk::LIQUIDATE_CROSS_HEALTHY_REJECT);
    assert!(!flagged(&mut ctx, ALICE));

    set_wallet(&mut ctx, ALICE, usd(200) + mm - 1);
    let ledger = Ledger::open(&mut ctx);
    let logs = ok(&mut ctx, KEEPER, &liquidate(ALICE, M1));
    ledger.check(&mut ctx, "after liquidate() one unit under");
    let started = evs::<CrossLiquidationStarted>(&logs);
    assert_eq!(
        (started.len(), started[0].crossMarginBalance, started[0].totalCrossMaintMargin),
        (1, i128::from(mm - 1), u128::try_from(mm).unwrap())
    );
}

/// `liquidate()` for a FLAGGED account goes to the episode through ANY market — one where it holds
/// nothing included — so a keeper need not know where the account trades: a flag on an account
/// that has recovered (here a fixture flag on a flat account, the one way to get a flag without a
/// cross position now) is ended (`Ended`, no `Liquidation`); an unflagged account with nothing
/// there is still "no open position".
#[test]
fn liquidate_ends_a_recovered_flag_through_any_market() {
    let mut ctx = make_ctx();
    storage::set_in_liquidation_for_test(&mut ctx, ALICE, true).unwrap();
    rejects(
        &mut ctx,
        ALICE,
        &order(M1, BUY, px(100), 1, GTC),
        crate::trading::IN_LIQUIDATION_REJECT,
    );

    let logs = ok(&mut ctx, KEEPER, &liquidate(ALICE, M3));
    let ended = evs::<CrossLiquidationEnded>(&logs);
    assert_eq!((ended.len(), ended[0].marketId), (1, M3));
    assert!(evs::<Liquidation>(&logs).is_empty());
    assert!(!flagged(&mut ctx, ALICE));
    rejects(&mut ctx, KEEPER, &liquidate(ALICE, M3), "liquidate: no open position");
    ok(&mut ctx, ALICE, &order(M1, BUY, px(90), 1, GTC));
}

/// **…a market where it holds an ISOLATED position included** (P3 review). ALICE: cross longs on
/// M1 and M2 and an ISOLATED long on M3; M1's tick takes her account under maintenance while M2's
/// mark is stale, so the episode closes M1, skips M2 and leaves her flagged. She then recovers (a
/// deposit). `liquidate(ALICE, M3)` — the market of her healthy isolated position — used to take
/// the per-position isolated path, refuse "position is above maintenance margin" and leave the
/// flag; now, the isolated position not being liquidatable, the call falls through to the episode,
/// which finds the account healthy and ends it. An isolated position that IS below its own
/// maintenance is still liquidated by that call, and an unflagged account's healthy one is still
/// refused.
#[test]
fn liquidate_resumes_a_flagged_account_through_its_isolated_market() {
    let mut ctx = make_ctx();
    set_type(&mut ctx, ALICE, M3, ISOLATED);
    set_leverage(&mut ctx, ALICE, M3, 1);
    trade(&mut ctx, M3, ALICE, CAROL, BUY, px(100), 1);
    longs_on_m1_and_m2(&mut ctx, usd(200));
    set_mark(&mut ctx, M2, px(90));
    ctx.block.timestamp = U256::from(10_000);
    let mut ledger = Ledger::open(&mut ctx);
    tick_at(&mut ctx, M1, px(70), 10_000);
    assert!(flagged(&mut ctx, ALICE), "M2 is stale: the episode could not finish");
    assert_eq!(pos(&mut ctx, ALICE, M2).amount, 10);
    deposit(&mut ctx, &mut ledger, ALICE, usd(10_000));
    assert!(!fold(&mut ctx, ALICE).below_cross_maintenance(), "recovered");

    let logs = ok(&mut ctx, KEEPER, &liquidate(ALICE, M3));
    ledger.check(&mut ctx, "after liquidate(M3)");
    let ended = evs::<CrossLiquidationEnded>(&logs);
    assert_eq!((ended.len(), ended[0].marketId), (1, M3));
    assert!(evs::<Liquidation>(&logs).is_empty(), "nothing closed");
    assert!(!flagged(&mut ctx, ALICE));
    assert_eq!((pos(&mut ctx, ALICE, M2).amount, pos(&mut ctx, ALICE, M3).amount), (10, 1));
    // Unflagged now: the healthy isolated position is refused as ever.
    rejects(
        &mut ctx,
        KEEPER,
        &liquidate(ALICE, M3),
        "liquidate: position is above maintenance margin",
    );
}

// ── The flag never outlives the last cross position ─────────────────────────────

/// **The flag ends with the account's last cross position, whatever closed it.** ALICE is flagged
/// (an episode left unfinished — the fixture flag stands in for it) and holds cross longs on M1 and
/// M2 plus an ISOLATED long on M3. Her own reduce-only close of M1 (Q11) leaves the flag: M2 is
/// still a cross position, and its ticks will resume the episode. Her reduce-only RESTING order on
/// M2, filled as a maker (R1), closes the LAST cross position — and the end of that call ends the
/// episode (`Ended` at M2, `Σ MM` 0) although her isolated position is still open: the flag is
/// about cross exposure. She may open again at once.
#[test]
fn the_flag_ends_with_the_last_cross_position_closed_by_any_route() {
    let mut ctx = make_ctx();
    set_type(&mut ctx, ALICE, M3, ISOLATED);
    set_leverage(&mut ctx, ALICE, M3, 1);
    trade(&mut ctx, M1, ALICE, BOB, BUY, px(100), 10);
    trade(&mut ctx, M2, ALICE, CAROL, BUY, px(100), 10);
    trade(&mut ctx, M3, ALICE, CAROL, BUY, px(100), 1);
    storage::set_in_liquidation_for_test(&mut ctx, ALICE, true).unwrap();
    let ledger = Ledger::open(&mut ctx);

    rest(&mut ctx, MAKER, M1, BUY, px(100), 10);
    let logs = ok(&mut ctx, ALICE, &order_flags(M1, SELL, px(100), 10, IOC, RO));
    ledger.check(&mut ctx, "after the M1 close");
    assert_eq!(pos(&mut ctx, ALICE, M1).amount, 0);
    assert!(evs::<CrossLiquidationEnded>(&logs).is_empty(), "M2 is still a cross position");
    assert!(flagged(&mut ctx, ALICE));

    rest_flags(&mut ctx, ALICE, M2, SELL, px(100), 10, RO);
    let logs = ok(&mut ctx, BOB, &order(M2, BUY, px(100), 10, IOC));
    ledger.check(&mut ctx, "after the M2 maker close");
    assert_eq!(pos(&mut ctx, ALICE, M2).amount, 0);
    assert_eq!(pos(&mut ctx, ALICE, M3).amount, 1, "the isolated position is untouched");
    let ended = evs::<CrossLiquidationEnded>(&logs);
    assert_eq!(ended.len(), 1);
    assert_eq!((ended[0].user, ended[0].marketId, ended[0].totalCrossMaintMargin), (ALICE, M2, 0));
    assert_eq!(
        ended[0].crossMarginBalance,
        i128::from(wallet(&mut ctx, ALICE)),
        "E is the wallet now"
    );
    assert!(!flagged(&mut ctx, ALICE));
    ok(&mut ctx, ALICE, &order(M1, BUY, px(90), 1, GTC));
}

/// **`crossMarginBalance` is exact past `int64` (T1).** The episode events used to saturate `E` at
/// the `int64` bounds — a silent clamp of a number derived from the `i128` wallet. ALICE, flagged
/// (the fixture flag stands in for an unfinished episode), holds one cross long on M1 and a cross
/// wallet past `i64::MAX` (fixture: the fee sink, PnL and funding credit it uncapped). Her resting
/// reduce-only close, filled as a maker, closes her last cross position and ends the episode:
/// `Ended` carries her wallet to the unit, past `i64::MAX`.
#[test]
fn the_episode_end_carries_a_cross_margin_balance_past_i64_exactly() {
    let mut ctx = make_ctx();
    trade(&mut ctx, M1, ALICE, BOB, BUY, px(100), 10);
    storage::set_in_liquidation_for_test(&mut ctx, ALICE, true).unwrap();
    let past = i128::from(i64::MAX) + i128::from(usd(5));
    storage::mutate_account(&mut ctx, ALICE, |a| a.perp_wallet_balance = past).unwrap();

    rest_flags(&mut ctx, ALICE, M1, SELL, px(100), 10, RO);
    let logs = ok(&mut ctx, BOB, &order(M1, BUY, px(100), 10, IOC));
    assert_eq!(pos(&mut ctx, ALICE, M1).amount, 0);
    let ended = evs::<CrossLiquidationEnded>(&logs);
    assert_eq!(ended.len(), 1);
    assert_eq!((ended[0].user, ended[0].marketId, ended[0].totalCrossMaintMargin), (ALICE, M1, 0));
    let w = storage::load_account(&mut ctx, ALICE).unwrap().perp_wallet_balance;
    assert!(w > i128::from(i64::MAX), "the fixture really is past int64: {w}");
    assert_eq!(ended[0].crossMarginBalance, w, "E is the wallet, unclamped");
    assert!(!flagged(&mut ctx, ALICE));
}

/// The same for a last cross position closed by a FIRED STOP (on M1's tick, before the sweep) and
/// for one closed by ADL with the flagged account on the WINNING side (CAROL's isolated long
/// liquidated by `liquidate()` against ALICE's cross short): each ends the episode in its own call.
#[test]
fn a_fired_stop_or_an_adl_fill_closing_the_last_cross_position_ends_the_episode() {
    // A fired stop.
    let mut ctx = make_ctx();
    long_10_on_m1(&mut ctx, usd(400));
    ok(
        &mut ctx,
        ALICE,
        &placeAlgoOrderCall {
            algoType: 0,
            marketId: M1,
            side: SELL,
            orderType: 1,
            triggerPrice: px(95),
            price: 0,
            quantity: 10,
            tif: 0,
            workingType: 0,
            clientAlgoId: FixedBytes::default(),
            flags: RO,
        }
        .abi_encode(),
    );
    storage::set_in_liquidation_for_test(&mut ctx, ALICE, true).unwrap();
    rest(&mut ctx, MAKER, M1, BUY, px(90), 10);
    let logs = tick(&mut ctx, M1, px(90));
    assert_eq!(pos(&mut ctx, ALICE, M1).amount, 0);
    assert_eq!(evs::<CrossLiquidationEnded>(&logs).len(), 1);
    assert!(!flagged(&mut ctx, ALICE));
    drop(ctx);

    // An ADL fill against the flagged account.
    let mut ctx = make_ctx();
    set_leverage(&mut ctx, CAROL, M1, 3);
    trade(&mut ctx, M1, CAROL, ALICE, BUY, px(100), 4);
    storage::set_in_liquidation_for_test(&mut ctx, ALICE, true).unwrap();
    set_mark(&mut ctx, M1, px(60));
    let ledger = Ledger::open(&mut ctx);
    let logs = ok(&mut ctx, KEEPER, &liquidate(CAROL, M1));
    ledger.check(&mut ctx, "after the ADL");
    assert_eq!(adls(&logs).iter().map(|a| a.1).collect::<Vec<_>>(), vec![ALICE]);
    assert_eq!(pos(&mut ctx, ALICE, M1).amount, 0);
    let ended = evs::<CrossLiquidationEnded>(&logs);
    assert_eq!((ended.len(), ended[0].user, ended[0].marketId), (1, ALICE, M1));
    assert!(!flagged(&mut ctx, ALICE));
}

// ── Cross ADL: ranking and the per-fill clean tier (R5) ─────────────────────────

/// `maker` rests `qty` at `price` on `m` with the mark moved there first (fixture), `taker` takes
/// it.
fn trade_at(
    ctx: &mut TestCtx,
    m: u64,
    taker: Address,
    maker: Address,
    side: u8,
    price: u64,
    qty: u64,
) {
    set_mark(ctx, m, price);
    trade(ctx, m, taker, maker, side, price, qty);
}

/// **R5 — a CROSSED winner with a LOSS ranks `uPnL · E / N²` (Binance's `PnL% / EffLev`), mixed
/// with an isolated winner on its ROE.** CAROL's ISOLATED 3x long of 5 (entry $100) is liquidated
/// by `liquidate()` at a $60 mark on an empty book: insolvent, so ADL fills at her bankruptcy price
/// ≈ $66.67. The shorts: KEEPER (ISOLATED, entered at $100, +$40) and ALICE and BOB (CROSSED, short
/// 2 each, entered at $50 — both at −$20). KEEPER's positive rank goes first. Among the two losing
/// cross accounts the one with the SMALLER equity goes next — ALICE, `E = $80`, rank
/// `−20 · 80 / 120²` against BOB's `−20 · 9,980 / 120²` — where `uPnL / E` would have picked BOB
/// (`−20 / 9,980` is the larger). Both are clean for their 2 at $6.67 a unit over the mark.
#[test]
fn adl_ranks_a_losing_cross_winner_by_upnl_times_e_over_n_squared() {
    let mut ctx = make_ctx();
    set_type(&mut ctx, BOB, M1, CROSSED);
    set_leverage(&mut ctx, BOB, M1, 3);
    set_leverage(&mut ctx, CAROL, M1, 3);
    set_leverage(&mut ctx, KEEPER, M1, 1);
    trade(&mut ctx, M1, CAROL, MAKER, BUY, px(100), 4);
    trade(&mut ctx, M1, CAROL, KEEPER, BUY, px(100), 1);
    // MAKER buys its short back from ALICE and BOB at $50: they are short 2 each from there.
    trade_at(&mut ctx, M1, MAKER, ALICE, BUY, px(50), 2);
    trade_at(&mut ctx, M1, MAKER, BOB, BUY, px(50), 2);
    assert_eq!(pos(&mut ctx, MAKER, M1).amount, 0);
    set_wallet(&mut ctx, ALICE, usd(100));
    set_wallet(&mut ctx, BOB, usd(10_000));
    set_mark(&mut ctx, M1, px(60));
    let ledger = Ledger::open(&mut ctx);
    assert_eq!(
        (fold(&mut ctx, ALICE).e, fold(&mut ctx, BOB).e),
        (usd(80) as i128, usd(9_980) as i128)
    );

    let logs = ok(&mut ctx, ADMIN, &liquidate(CAROL, M1));
    ledger.check(&mut ctx, "after the liquidation + ADL");
    let order: Vec<(Address, u64)> = adls(&logs).iter().map(|a| (a.1, a.3)).collect();
    assert_eq!(order, vec![(KEEPER, 1), (ALICE, 2), (BOB, 2)]);
    assert!(adls(&logs).iter().all(|a| a.4 > px(66) && a.4 <= px(67)));
}

/// **An ISOLATED winner at a loss ranks by the same sign split** (P3 review; Binance's
/// `PnL% / EffLev`, F25, with its position equity as the denominator F26 leaves open). CAROL's
/// ISOLATED 3x long of 1 from $160 is liquidated at $100 on an empty book and ADL-ed at her
/// bankruptcy price ≈ $106.67. Two shorts from $99, both at a LOSS at the $100 mark: KEEPER,
/// ISOLATED short 5 (uPnL −$5, notional $500, position equity $160) — `−5 · 160 / 500² ≈
/// −0.0032`; ALICE, CROSSED short 10 (uPnL −$10, notional $1,000, `E = $1,000`) — `−10 · 1,000 /
/// 1,000² = −0.01`. KEEPER ranks first and takes it. The old isolated `uPnL / equity` put KEEPER
/// at −0.031, BELOW ALICE: a loss was ranked by one formula for an isolated holder and the
/// inverse one for a cross holder, in one sort.
#[test]
fn adl_ranks_an_isolated_loss_by_the_same_sign_split_as_a_cross_one() {
    let mut ctx = make_ctx();
    set_leverage(&mut ctx, CAROL, M1, 3);
    set_leverage(&mut ctx, KEEPER, M1, 3);
    trade_at(&mut ctx, M1, CAROL, MAKER, BUY, px(160), 1);
    trade_at(&mut ctx, M1, MAKER, KEEPER, BUY, px(99), 5);
    trade_at(&mut ctx, M1, MAKER, ALICE, BUY, px(99), 10);
    set_wallet(&mut ctx, ALICE, usd(1_010));
    set_mark(&mut ctx, M1, px(100));
    let ledger = Ledger::open(&mut ctx);
    assert_eq!(fold(&mut ctx, ALICE).e, usd(1_000) as i128);
    let keeper = pos(&mut ctx, KEEPER, M1);
    assert_eq!((keeper.amount, keeper.margin - usd(5)), (-5, usd(160)), "equity $160");

    let logs = ok(&mut ctx, ADMIN, &liquidate(CAROL, M1));
    ledger.check(&mut ctx, "after the liquidation + ADL");
    let order: Vec<(Address, u64)> = adls(&logs).iter().map(|a| (a.1, a.3)).collect();
    assert_eq!(order, vec![(KEEPER, 1)]);
    assert_eq!(pos(&mut ctx, ALICE, M1).amount, -10, "not reached");
}

/// **R5 — the clean tier is decided PER FILL, on the `take`.** CAROL's ISOLATED 3x long of 2 is
/// liquidated at $60 (bankruptcy ≈ $66.67, $6.67 a unit over the mark). ALICE (CROSSED) is short 10
/// with `E = $40` and the higher rank (`+$10 / $40`): closing her WHOLE short at the fill price
/// would take $66.7 off an equity of $40 — the P2 interim's whole-position test put her in the
/// fallback tier — but this fill closes only the 2 CAROL has, $13.3 of it, which she carries. So
/// she is ADL'd first; KEEPER (ISOLATED, short 2 from $62, ROE `+$4 / $128`) is not reached.
#[test]
fn adl_clean_tier_is_judged_on_the_fill_not_the_whole_position() {
    let mut ctx = make_ctx();
    set_leverage(&mut ctx, CAROL, M1, 3);
    set_leverage(&mut ctx, KEEPER, M1, 1);
    trade(&mut ctx, M1, CAROL, MAKER, BUY, px(100), 2);
    trade_at(&mut ctx, M1, MAKER, ALICE, BUY, px(61), 10);
    trade_at(&mut ctx, M1, MAKER, KEEPER, BUY, px(62), 2);
    assert_eq!(pos(&mut ctx, MAKER, M1).amount, 10);
    set_wallet(&mut ctx, ALICE, usd(30));
    set_mark(&mut ctx, M1, px(60));
    let ledger = Ledger::open(&mut ctx);
    assert_eq!(fold(&mut ctx, ALICE).e, usd(40) as i128);

    let logs = ok(&mut ctx, ADMIN, &liquidate(CAROL, M1));
    ledger.check(&mut ctx, "after the liquidation + ADL");
    let order: Vec<(Address, u64)> = adls(&logs).iter().map(|a| (a.1, a.3)).collect();
    assert_eq!(order, vec![(ALICE, 2)]);
    assert_eq!(pos(&mut ctx, KEEPER, M1).amount, -2, "not reached");
    assert!(wallet(&mut ctx, ALICE) > 0);
}

/// **R5 — a fill the account cannot carry goes behind the fallback tier.** The same scene with
/// CAROL long 8 (bankruptcy ≈ $66.67 again): ALICE's fill would now be 8 — $53.3 against `E = $40`
/// — so she is re-queued behind the fallback tier and KEEPER's clean 2 go first; the rest (6) can
/// only come from ALICE, who takes it as fallback tier. (6 × ≈ $6.67 is a cent over her $40: the
/// fund pays that cent — see the next test — so it is seeded.)
#[test]
fn adl_a_cross_fill_the_account_cannot_carry_goes_behind_the_clean_tier() {
    let mut ctx = make_ctx();
    insurance_fund_seeded(&mut ctx, usd(1_000));
    set_leverage(&mut ctx, CAROL, M1, 3);
    set_leverage(&mut ctx, KEEPER, M1, 1);
    trade(&mut ctx, M1, CAROL, MAKER, BUY, px(100), 8);
    trade_at(&mut ctx, M1, MAKER, ALICE, BUY, px(61), 10);
    trade_at(&mut ctx, M1, MAKER, KEEPER, BUY, px(62), 2);
    assert_eq!(pos(&mut ctx, MAKER, M1).amount, 4);
    set_wallet(&mut ctx, ALICE, usd(30));
    set_mark(&mut ctx, M1, px(60));
    let ledger = Ledger::open(&mut ctx);

    let logs = ok(&mut ctx, ADMIN, &liquidate(CAROL, M1));
    ledger.check(&mut ctx, "after the liquidation + ADL");
    let order: Vec<(Address, u64)> = adls(&logs).iter().map(|a| (a.1, a.3)).collect();
    assert_eq!(order, vec![(KEEPER, 2), (ALICE, 6)]);
}

/// **A CROSSED winner in the fallback tier pays at most its own equity, the fund the rest** (P3
/// review) — the bound an ISOLATED fallback winner always had (its silo). The scene above: CAROL's
/// isolated long of 8 is liquidated at $60 (bankruptcy ≈ $66.67), KEEPER takes a clean 2, and the
/// last 6 can only come from ALICE, cross short 10 from $61, as fallback tier — 6 × ≈ $6.67 ≈ $40
/// off the mark:
/// * `E = $10` (re-queued: the fill does not fit her equity) — her `E` ends at exactly 0, and the
///   fund pays the ≈ $30 her equity could not;
/// * `E = −$5` (under water already, fallback outright) — her `E` ends at −$5, not one unit lower,
///   and the fund pays the whole ≈ $40.
///
/// A cross fill used to report no bad debt at all: her wallet took everything, ending at ≈ −$30 /
/// ≈ −$45 — a deficit her own next liquidation would have passed on to HER counterparties.
#[test]
fn adl_a_crossed_fallback_winner_pays_at_most_its_equity_and_the_fund_the_rest() {
    for (w, e) in [(usd(0), usd(10)), (usd(-15), usd(-5))] {
        let mut ctx = make_ctx();
        set_leverage(&mut ctx, CAROL, M1, 3);
        set_leverage(&mut ctx, KEEPER, M1, 1);
        trade(&mut ctx, M1, CAROL, MAKER, BUY, px(100), 8);
        trade_at(&mut ctx, M1, MAKER, ALICE, BUY, px(61), 10);
        trade_at(&mut ctx, M1, MAKER, KEEPER, BUY, px(62), 2);
        set_wallet(&mut ctx, ALICE, w);
        set_mark(&mut ctx, M1, px(60));
        let if0 = insurance_fund_seeded(&mut ctx, usd(1_000));
        let ledger = Ledger::open(&mut ctx);
        assert_eq!(fold(&mut ctx, ALICE).e, e as i128);

        let logs = ok(&mut ctx, ADMIN, &liquidate(CAROL, M1));
        ledger.check(&mut ctx, "after the liquidation + ADL");
        let a = adls(&logs);
        let order: Vec<(Address, u64)> = a.iter().map(|a| (a.1, a.3)).collect();
        assert_eq!(order, vec![(KEEPER, 2), (ALICE, 6)], "E {e}");
        // ALICE's fill: 6 contracts `p − $60` over the mark (base 0 dp, price 2 dp).
        let slip = 6 * (a[1].4 - px(60)) as i64 * 10_000;
        assert!(slip > usd(39) && slip < usd(41), "{slip}");
        assert_eq!(fold(&mut ctx, ALICE).e, e.min(0) as i128, "E {e}: no deeper than min(E, 0)");
        let cover = slip - e.max(0);
        assert_eq!(if0 - insurance_fund(&mut ctx), i128::from(cover), "E {e}: the fund's part");
        assert_eq!(evs::<InsuranceFundChanged>(&logs).last().unwrap().delta, -cover);
    }
}

// ── Negative-balance clearance (Q8, R4) ─────────────────────────────────────────

/// `AccountBalanceChanged` reason 7, Binance's `INSURANCE_CLEAR`.
const INSURANCE_CLEAR: u8 = 7;

/// `user`'s `AccountBalanceChanged` rows in `logs`, in order.
fn rows(logs: &[Log], user: Address) -> Vec<AccountBalanceChanged> {
    evs::<AccountBalanceChanged>(logs).into_iter().filter(|r| r.user == user).collect()
}

/// **Q8 — the clearance, and its shape.** `user` closed its LAST position in the call that logged
/// `logs`, leaving the wallet at `-deficit`: the insurance fund paid it (`InsuranceFundChanged`,
/// `−deficit`), the wallet is exactly 0, and the account's LAST row of the call is its own
/// `INSURANCE_CLEAR` at 0 — preceded by a row that published the deficit itself, unclamped.
fn assert_cleared(ctx: &mut TestCtx, logs: &[Log], user: Address, deficit: i64, if_before: i128) {
    assert!(deficit > 0);
    assert_eq!(storage::load_account(ctx, user).unwrap().open_position_count, 0, "flat");
    assert_eq!(wallet(ctx, user), 0, "the negative wallet was cleared to exactly 0");
    assert_eq!(if_before - insurance_fund(ctx), i128::from(deficit), "the fund paid the deficit");
    let changed = evs::<InsuranceFundChanged>(logs);
    assert_eq!(
        changed.last().map(|c| (c.delta, c.newBalance)),
        Some((-deficit, insurance_fund(ctx)))
    );
    assert!(evs::<InsuranceFundDepleted>(logs).is_empty(), "the fund covered it all");
    let r = rows(logs, user);
    let clears: Vec<&AccountBalanceChanged> =
        r.iter().filter(|r| r.reason == INSURANCE_CLEAR).collect();
    assert_eq!(clears.len(), 1, "one INSURANCE_CLEAR row");
    let last = r.last().unwrap();
    assert_eq!(
        (last.reason, last.totalCrossWalletBalance, last.totalWalletBalance),
        (INSURANCE_CLEAR, 0, 0),
        "the clearance is the account's last row of the call"
    );
    let published: Vec<i128> = r.iter().map(|r| r.totalCrossWalletBalance).collect();
    assert!(
        published.contains(&-i128::from(deficit)),
        "the deficit itself was published before it was cleared: {published:?}"
    );
}

/// ALICE: a CROSSED 3x long of 10 on M1 at $100 with $200 left in the wallet — her only position.
/// At a $70 mark she is $100 under water.
fn underwater_long(ctx: &mut TestCtx) {
    long_10_on_m1(ctx, usd(200));
    set_mark(ctx, M1, px(70));
}

/// **Route: the user's own close.** ALICE sells her last position herself (reduce-only, a pure
/// reduce on a cross wallet is never margin-gated) at $70 — through her bankruptcy price: the $300
/// loss settles into the cross wallet (no per-fill bad debt, G2), which goes to −$100, and the end
/// of the call clears it.
#[test]
fn a_user_close_of_the_last_position_clears_the_negative_wallet() {
    let mut ctx = make_ctx();
    underwater_long(&mut ctx);
    rest(&mut ctx, MAKER, M1, BUY, px(70), 10);
    let if0 = insurance_fund_seeded(&mut ctx, usd(1_000));
    let ledger = Ledger::open(&mut ctx);

    let logs = ok(&mut ctx, ALICE, &order_flags(M1, SELL, px(70), 10, IOC, RO));
    ledger.check(&mut ctx, "after the close");
    assert_eq!(pos(&mut ctx, ALICE, M1).amount, 0);
    assert_cleared(&mut ctx, &logs, ALICE, usd(100), if0);
}

/// **Route: a maker fill.** ALICE's last position is closed by her own resting reduce-only order,
/// filled by a taker at $70.
#[test]
fn a_maker_close_of_the_last_position_clears_the_negative_wallet() {
    let mut ctx = make_ctx();
    long_10_on_m1(&mut ctx, usd(200));
    rest_flags(&mut ctx, ALICE, M1, SELL, px(70), 10, RO);
    set_mark(&mut ctx, M1, px(70));
    let if0 = insurance_fund_seeded(&mut ctx, usd(1_000));
    let ledger = Ledger::open(&mut ctx);

    let logs = ok(&mut ctx, BOB, &order(M1, BUY, px(70), 10, IOC));
    ledger.check(&mut ctx, "after the fill");
    assert_eq!(pos(&mut ctx, ALICE, M1).amount, 0);
    assert_cleared(&mut ctx, &logs, ALICE, usd(100), if0);
}

/// **Route: a fired conditional.** ALICE's stop-market (reduce-only) at $75 fires on M1's tick to
/// $70 — BEFORE the liquidation sweep, which then finds no position — and sells into the $70 bid.
#[test]
fn a_fired_stop_closing_the_last_position_clears_the_negative_wallet() {
    let mut ctx = make_ctx();
    long_10_on_m1(&mut ctx, usd(200));
    ok(
        &mut ctx,
        ALICE,
        &placeAlgoOrderCall {
            algoType: 0,
            marketId: M1,
            side: SELL,
            orderType: 1,
            triggerPrice: px(75),
            price: 0,
            quantity: 10,
            tif: 0,
            workingType: 0,
            clientAlgoId: FixedBytes::default(),
            flags: RO,
        }
        .abi_encode(),
    );
    rest(&mut ctx, MAKER, M1, BUY, px(70), 10);
    let if0 = insurance_fund_seeded(&mut ctx, usd(1_000));
    let ledger = Ledger::open(&mut ctx);

    let logs = tick(&mut ctx, M1, px(70));
    ledger.check(&mut ctx, "after the tick");
    assert!(evs::<Liquidation>(&logs).is_empty(), "the stop closed it first");
    assert!(evs::<CrossLiquidationStarted>(&logs).is_empty());
    assert_eq!(pos(&mut ctx, ALICE, M1).amount, 0);
    assert_cleared(&mut ctx, &logs, ALICE, usd(100), if0);
}

/// **Route: a cross liquidation episode (the sweep).** M1's band is 10%: at a $70 mark ALICE's
/// bankruptcy price ($80: `E = −$100`, all of the share on M1) is above the band, so the IOC's
/// limit is clamped DOWN to the band's edge, $77, and fills the $77 bid — below her bankruptcy
/// price. The close realizes −$230, the wallet ends at −$30, the episode ends (no cross position
/// left), and the end of the call clears the rest. (Closed below its bankruptcy price, the account
/// is left with `E_after < 0`: no clearance fee.)
#[test]
fn a_cross_episode_closing_through_the_band_clears_the_negative_wallet() {
    let mut ctx = make_ctx();
    set_fee_rate(&mut ctx, M1, 5_000);
    let mut mk = storage::load_market(&mut ctx, M1).unwrap().unwrap();
    mk.price_band_bps = 1_000;
    storage::save_market(&mut ctx, &mk).unwrap();
    long_10_on_m1(&mut ctx, usd(200));
    rest(&mut ctx, MAKER, M1, BUY, px(77), 10);
    let if0 = insurance_fund_seeded(&mut ctx, usd(1_000));
    let ledger = Ledger::open(&mut ctx);

    let logs = tick(&mut ctx, M1, px(70));
    ledger.check(&mut ctx, "after the tick");
    let close: Vec<OrderPlaced> =
        evs::<OrderPlaced>(&logs).into_iter().filter(|o| o.user == ALICE).collect();
    assert_eq!(close[0].price, px(77), "clamped from $80 to mark + 10%");
    assert_eq!(evs::<Liquidation>(&logs)[0].reward, 0, "bankrupt: no fee");
    assert_eq!(evs::<CrossLiquidationEnded>(&logs).len(), 1);
    assert!(!flagged(&mut ctx, ALICE));
    assert_cleared(&mut ctx, &logs, ALICE, usd(30), if0);
}

/// **Route: the drain.** The same band-clamped episode, but run out of budget in its cancel phase
/// first (ALICE has orders on M2 and M3): the continuation is on M1, and `drainDeferredWork(M1)`
/// resumes it — cancels the rest, closes M1 through the band — and its call clears the wallet.
#[test]
fn a_drained_episode_closing_the_last_position_clears_the_negative_wallet() {
    let mut ctx = make_ctx();
    let mut mk = storage::load_market(&mut ctx, M1).unwrap().unwrap();
    mk.price_band_bps = 1_000;
    storage::save_market(&mut ctx, &mk).unwrap();
    trade(&mut ctx, M1, ALICE, BOB, BUY, px(100), 10);
    rest(&mut ctx, ALICE, M2, BUY, px(50), 1);
    rest(&mut ctx, ALICE, M3, BUY, px(50), 1);
    set_wallet(&mut ctx, ALICE, usd(200));
    set_mark(&mut ctx, M1, px(70));
    rest(&mut ctx, MAKER, M1, BUY, px(77), 10);
    let if0 = insurance_fund_seeded(&mut ctx, usd(1_000));
    let ledger = Ledger::open(&mut ctx);

    let caller = EpisodeCaller { sweep_market: None, fresh_markets: &[], liquidator: KEEPER };
    let (mut budget, mut adl_budget, mut deferred) = (1, 128, false);
    let check = check_cross_account(&mut ctx, ALICE).unwrap();
    liquidate_cross_account(
        &mut ctx,
        ALICE,
        M1,
        caller,
        check,
        &mut budget,
        &mut adl_budget,
        &mut deferred,
        &mut false,
    )
    .unwrap();
    storage::flush_account_snapshots(&mut ctx).unwrap();
    let _ = JournalTr::take_logs(ctx.journal_mut());
    assert!(flagged(&mut ctx, ALICE));
    assert_eq!(storage::load_market(&mut ctx, M1).unwrap().unwrap().deferred_work, 1);

    let logs = ok(&mut ctx, KEEPER, &drainDeferredWorkCall { marketId: M1 }.abi_encode());
    ledger.check(&mut ctx, "after the drain");
    assert_eq!(storage::book_order_count(&mut ctx, ALICE, M3).unwrap(), 0);
    assert_eq!(evs::<CrossLiquidationEnded>(&logs).len(), 1);
    assert!(!flagged(&mut ctx, ALICE));
    assert_cleared(&mut ctx, &logs, ALICE, usd(30), if0);
}

/// **Route: ADL, the account on the WINNING side.** ALICE (CROSSED, short 4 at $100, wallet −$170)
/// is the only counterparty of CAROL's ISOLATED 3x long, liquidated (by `liquidate()`, so the
/// tick's sweep does not run ALICE's own episode first) at a $60 mark with an empty book. CAROL is
/// insolvent, so ADL fills at her bankruptcy price ≈ $66.67 — $6.67 above the mark against ALICE,
/// whose account is already under water (`E = −$10`): fallback tier, and the only one. The fund
/// backs that fill — ALICE's `E` stays at −$10, the ≈ $26.67 off the mark is the fund's (P3 review)
/// — and she is closed out of her last position with the wallet at that −$10, which the end of the
/// call clears.
#[test]
fn an_adl_fill_closing_the_winners_last_position_clears_its_negative_wallet() {
    let mut ctx = make_ctx();
    set_leverage(&mut ctx, CAROL, M1, 3);
    trade(&mut ctx, M1, CAROL, ALICE, BUY, px(100), 4);
    set_wallet(&mut ctx, ALICE, usd(-170));
    set_mark(&mut ctx, M1, px(60));
    let if0 = insurance_fund_seeded(&mut ctx, usd(1_000));
    let ledger = Ledger::open(&mut ctx);
    assert_eq!(fold(&mut ctx, ALICE).e, usd(-10) as i128);

    let logs = ok(&mut ctx, KEEPER, &liquidate(CAROL, M1));
    ledger.check(&mut ctx, "after the liquidation + ADL");
    let a = adls(&logs);
    assert_eq!(a.len(), 1);
    assert_eq!((a[0].0, a[0].1, a[0].3), (CAROL, ALICE, 4));
    assert!(a[0].4 > px(66) && a[0].4 <= px(67), "at CAROL's bankruptcy price: {}", a[0].4);
    assert_eq!(pos(&mut ctx, ALICE, M1).amount, 0);
    // The fill's cover, absorbed with the ADL: 4 contracts `p − $60` over the mark.
    let cover = 4 * (a[0].4 - px(60)) * 10_000;
    assert_eq!(evs::<InsuranceFundChanged>(&logs)[0].delta, -(cover as i64));
    assert_cleared(&mut ctx, &logs, ALICE, usd(10), if0 - i128::from(cover));
}

/// **Not before the LAST position (Q8, J3).** ALICE closes her cross long at a loss while she still
/// holds an ISOLATED long on M2: the wallet stays negative — a receivable — and keeps every open
/// and every withdrawal shut (`A < 0`, `X = 0`), across calls. Closing the isolated position hands
/// its silo back to that wallet first; only what is left negative after the LAST close is cleared.
/// Run twice: a silo that covers the deficit (nothing to clear, no row) and one that does not.
#[test]
fn a_negative_wallet_waits_for_the_last_position_and_nets_the_silo_first() {
    for (close_at, residual) in [(px(100), 0), (px(90), usd(10))] {
        let mut ctx = make_ctx();
        set_type(&mut ctx, ALICE, M2, ISOLATED);
        set_leverage(&mut ctx, ALICE, M2, 1);
        trade(&mut ctx, M2, ALICE, CAROL, BUY, px(100), 1);
        underwater_long(&mut ctx);
        rest(&mut ctx, MAKER, M1, BUY, px(70), 10);
        let if0 = insurance_fund_seeded(&mut ctx, usd(1_000));
        let ledger = Ledger::open(&mut ctx);

        let logs = ok(&mut ctx, ALICE, &order_flags(M1, SELL, px(70), 10, IOC, RO));
        ledger.check(&mut ctx, "after the cross close");
        assert_eq!(wallet(&mut ctx, ALICE), usd(-100), "still owed: an isolated position is open");
        assert!(rows(&logs, ALICE).iter().all(|r| r.reason != INSURANCE_CLEAR));
        assert_eq!(insurance_fund(&mut ctx), if0);
        rejects(
            &mut ctx,
            ALICE,
            &transferFromPerpCall { amount: 1 }.abi_encode(),
            "transferFromPerp: insufficient perp wallet balance",
        );
        let out = call(&mut ctx, ALICE, &order(M3, BUY, px(100), 1, GTC));
        assert!(out.reverted, "an opening order on A < 0");
        let _ = JournalTr::take_logs(ctx.journal_mut());
        assert_eq!(wallet(&mut ctx, ALICE), usd(-100), "and it stands across calls");

        // The isolated close: its $100 silo, plus or minus its PnL, nets against the deficit.
        rest(&mut ctx, MAKER, M2, BUY, close_at, 1);
        let logs = ok(&mut ctx, ALICE, &order_flags(M2, SELL, close_at, 1, IOC, RO));
        ledger.check(&mut ctx, "after the isolated close");
        assert_eq!(storage::load_account(&mut ctx, ALICE).unwrap().open_position_count, 0);
        if residual == 0 {
            assert_eq!(wallet(&mut ctx, ALICE), 0, "the silo covered it");
            assert!(rows(&logs, ALICE).iter().all(|r| r.reason != INSURANCE_CLEAR));
            assert!(evs::<InsuranceFundChanged>(&logs).is_empty(), "nothing to clear");
            assert_eq!(insurance_fund(&mut ctx), if0);
        } else {
            assert_cleared(&mut ctx, &logs, ALICE, residual, if0);
        }
    }
}

/// `OrderCancelled.reason` 2 = MakerInsolvent (K9 — and a cross opening with no cash at hand).
const CANCEL_MAKER_INSOLVENT: u8 = 2;

/// **A resting CROSS order cannot open on a wallet with no cash** (P3 review). A receivable is a
/// non-positive wallet nothing in the cross fold watches — an account with no cross position is in
/// no cross registry, never flagged, its resting orders never cancelled — and a taker open, a
/// rest and every outflow are shut on it (`A < 0`, `X = 0`), but a resting cross order placed while
/// the account was healthy still filled as a maker (Q9 skips the account check), opening a cross
/// position at `E = W ≤ 0`:
/// * a RECEIVABLE (`W < 0`, an isolated silo still open, J3): the next tick's episode priced the
///   whole receivable into that market's ADL price and a bystander paid it, and the silo then went
///   home to the user in full;
/// * a CLEARED account (`W = 0` after Q8): a free option — an adverse move before the next tick
///   was the ADL winners' or the fund's, a favourable one the account's.
///
/// Now such a fill is refused like an isolated maker's K9 — the order cancelled with reason 2 —
/// exactly as the same order on an ISOLATED market already was (its silo would get no cash).
#[test]
fn a_resting_cross_order_cannot_open_on_a_wallet_with_no_cash() {
    // A receivable: ALICE's cross M1 long closed at a loss while her ISOLATED M3 long is open.
    let mut ctx = make_ctx();
    set_type(&mut ctx, ALICE, M3, ISOLATED);
    set_wallet(&mut ctx, ALICE, usd(3_000));
    trade(&mut ctx, M3, ALICE, CAROL, BUY, px(100), 10);
    let bid = rest(&mut ctx, ALICE, M2, BUY, px(100), 10);
    trade(&mut ctx, M1, ALICE, BOB, BUY, px(100), 40);
    rest(&mut ctx, MAKER, M1, BUY, px(30), 40);
    ok(&mut ctx, ALICE, &order_flags(M1, SELL, px(30), 40, IOC, RO));
    assert!(wallet(&mut ctx, ALICE) < 0, "a receivable: the isolated M3 long is still open");
    let ledger = Ledger::open(&mut ctx);
    let w0 = wallet(&mut ctx, ALICE);

    let logs = ok(&mut ctx, KEEPER, &order(M2, SELL, px(100), 10, IOC));
    ledger.check(&mut ctx, "after the refused maker fill");
    assert!(evs::<Trade>(&logs).is_empty(), "the bid did not fill");
    let c = evs::<OrderCancelled>(&logs);
    assert_eq!(
        c.iter().map(|c| (c.user, c.orderId.0, c.reason)).collect::<Vec<_>>(),
        vec![(ALICE, bid, CANCEL_MAKER_INSOLVENT)]
    );
    assert_eq!((pos(&mut ctx, ALICE, M2).amount, wallet(&mut ctx, ALICE)), (0, w0));

    // A cleared account: flat, the fund paid its deficit, its bid still resting.
    let mut ctx = make_ctx();
    set_wallet(&mut ctx, ALICE, usd(1_000));
    let bid = rest(&mut ctx, ALICE, M2, BUY, px(100), 5);
    trade(&mut ctx, M1, ALICE, BOB, BUY, px(100), 20);
    insurance_fund_seeded(&mut ctx, usd(1_000));
    rest(&mut ctx, MAKER, M1, BUY, px(40), 20);
    let logs = ok(&mut ctx, ALICE, &order_flags(M1, SELL, px(40), 20, IOC, RO));
    assert_eq!(rows(&logs, ALICE).last().unwrap().reason, INSURANCE_CLEAR);
    assert_eq!(wallet(&mut ctx, ALICE), 0);
    let ledger = Ledger::open(&mut ctx);

    let logs = ok(&mut ctx, KEEPER, &order(M2, SELL, px(100), 5, IOC));
    ledger.check(&mut ctx, "after the refused maker fill");
    assert!(evs::<Trade>(&logs).is_empty(), "the bid did not fill");
    let c = evs::<OrderCancelled>(&logs);
    assert_eq!(
        c.iter().map(|c| (c.user, c.orderId.0, c.reason)).collect::<Vec<_>>(),
        vec![(ALICE, bid, CANCEL_MAKER_INSOLVENT)]
    );
    assert_eq!((pos(&mut ctx, ALICE, M2).amount, wallet(&mut ctx, ALICE)), (0, 0));

    // With cash at hand the same resting order fills as before (Q9: no account-level check).
    let mut ctx = make_ctx();
    set_wallet(&mut ctx, ALICE, usd(1_000));
    rest(&mut ctx, ALICE, M2, BUY, px(100), 5);
    set_wallet(&mut ctx, ALICE, 1);
    let logs = ok(&mut ctx, KEEPER, &order(M2, SELL, px(100), 5, IOC));
    assert_eq!(evs::<Trade>(&logs).len(), 1);
    assert_eq!(pos(&mut ctx, ALICE, M2).amount, 5);
}

/// **O15 — the fund is SHORT, and it is SIGNED.** The user-close route with only $40 in the fund:
/// it pays the WHOLE $100 deficit and goes $60 below zero — `InsuranceFundChanged(−100, −60)`,
/// then `InsuranceFundDepleted(M1, $60)` for the part its balance did not cover (Q22) — and the
/// wallet still ends at exactly 0. The custody identity holds EXACTLY: nothing is socialised any
/// more (it used to open by the $60). An EMPTY fund takes all $100 to −$100, and a fund already
/// below zero (−$20) goes deeper, to −$120, all $100 Depleted.
#[test]
fn a_short_insurance_fund_pays_what_it_has_and_logs_the_rest_as_depleted() {
    for fund in [usd(40), 0, usd(-20)] {
        let mut ctx = make_ctx();
        underwater_long(&mut ctx);
        rest(&mut ctx, MAKER, M1, BUY, px(70), 10);
        storage::save_insurance_fund(&mut ctx, i128::from(fund)).unwrap();
        let ledger = Ledger::open(&mut ctx);

        let logs = ok(&mut ctx, ALICE, &order_flags(M1, SELL, px(70), 10, IOC, RO));
        let uncovered = usd(100) - fund.max(0);
        ledger.check(&mut ctx, "after the close (nothing socialised)");
        assert_eq!(wallet(&mut ctx, ALICE), 0);
        assert_eq!(insurance_fund(&mut ctx), i128::from(fund - usd(100)));
        let changed = evs::<InsuranceFundChanged>(&logs);
        assert_eq!(changed.len(), 1, "fund {fund}: the whole deficit, published in full");
        assert_eq!(
            (changed[0].delta, changed[0].newBalance),
            (usd(-100), i128::from(fund - usd(100)))
        );
        let depleted = evs::<InsuranceFundDepleted>(&logs);
        assert_eq!(depleted.len(), 1);
        assert_eq!((depleted[0].marketId, depleted[0].badDebt), (M1, uncovered as u64));
        let last = rows(&logs, ALICE).pop().unwrap();
        assert_eq!((last.reason, last.totalCrossWalletBalance), (INSURANCE_CLEAR, 0));
    }
}

/// A last close that leaves the wallet at or above zero clears nothing: no fund write, no event,
/// no extra row.
#[test]
fn a_last_close_with_a_non_negative_wallet_clears_nothing() {
    let mut ctx = make_ctx();
    long_10_on_m1(&mut ctx, usd(300));
    set_mark(&mut ctx, M1, px(70));
    rest(&mut ctx, MAKER, M1, BUY, px(70), 10);
    let if0 = insurance_fund_seeded(&mut ctx, usd(1_000));

    let logs = ok(&mut ctx, ALICE, &order_flags(M1, SELL, px(70), 10, IOC, RO));
    assert_eq!(storage::load_account(&mut ctx, ALICE).unwrap().open_position_count, 0);
    assert_eq!(wallet(&mut ctx, ALICE), 0, "exactly zero is not negative");
    assert_eq!(insurance_fund(&mut ctx), if0);
    assert!(evs::<InsuranceFundChanged>(&logs).is_empty());
    assert!(rows(&logs, ALICE).iter().all(|r| r.reason != INSURANCE_CLEAR));
}

// ── J4: total ───────────────────────────────────────────────────────────────────

/// **J4 — the episode is TOTAL.** ALICE holds cross longs on all three markets; M3's mark is 0 (its
/// leg counts `uPnL = MM = 0`, nothing to close at) and M2's notional is past `i64` (planted — no
/// call can produce it; the fold leaves that leg out). M1's tick takes the account under
/// maintenance: the sweep closes M1 and skips both — no `Err`, no panic — and the skipped legs are
/// exactly as they were. (M2's vehicle used to be a pending funding payment past `i64`; since T2
/// that leg is priced, settled and closed —
/// [`the_episode_settles_and_closes_a_funding_leg_past_i64`].)
#[test]
fn the_episode_skips_a_zero_mark_and_an_unpriceable_leg_without_failing() {
    let mut ctx = make_ctx();
    trade(&mut ctx, M1, ALICE, BOB, BUY, px(100), 10);
    trade(&mut ctx, M2, ALICE, CAROL, BUY, px(100), 1);
    trade(&mut ctx, M3, ALICE, CAROL, BUY, px(100), 1);
    set_wallet(&mut ctx, ALICE, usd(200));
    set_mark(&mut ctx, M3, 0);
    // `i64::MAX / 2` contracts at $100: a notional past `i64`.
    let huge = crate::types::PerpPosition { amount: i64::MAX / 2, ..pos(&mut ctx, ALICE, M2) };
    storage::save_position(&mut ctx, ALICE, M2, &huge, AccountUpdateReason::Adjustment).unwrap();
    let (m2_before, m3_before) = (pos(&mut ctx, ALICE, M2), pos(&mut ctx, ALICE, M3));
    let f = fold(&mut ctx, ALICE);
    assert_eq!(f.faulted_legs, 1, "M2's leg cannot be priced");

    let logs = tick(&mut ctx, M1, px(70));
    let liq: Vec<u64> = evs::<Liquidation>(&logs).iter().map(|l| l.marketId).collect();
    assert_eq!(liq, vec![M1]);
    assert_eq!(pos(&mut ctx, ALICE, M1).amount, 0);
    assert_eq!(pos(&mut ctx, ALICE, M2), m2_before);
    assert_eq!(pos(&mut ctx, ALICE, M3), m3_before);
}

/// **T2 (E7b): a cross leg whose pending funding is past `i64` is priced, settled and closed.** The
/// scene of [`the_episode_skips_a_zero_mark_and_an_unpriceable_leg_without_failing`] with M2's old
/// vehicle — index `10^21` on its one contract, `PF = −10^19` — which used to fault the leg, so the
/// episode skipped it. Now no leg faults: the account's health counts the debt, the episode closes
/// M1 and then M2, settling M2's funding into the cross wallet first with the FULL `i128` payment
/// (`FundingSettled.amount`). The zero-mark leg is still skipped.
#[test]
fn the_episode_settles_and_closes_a_funding_leg_past_i64() {
    use crate::interface::IPerpDex::FundingSettled;
    let mut ctx = make_ctx();
    trade(&mut ctx, M1, ALICE, BOB, BUY, px(100), 10);
    trade(&mut ctx, M2, ALICE, CAROL, BUY, px(100), 1);
    trade(&mut ctx, M3, ALICE, CAROL, BUY, px(100), 1);
    set_wallet(&mut ctx, ALICE, usd(200));
    set_mark(&mut ctx, M3, 0);
    const INDEX: i128 = 1_000_000_000_000_000_000_000;
    let fs =
        FundingState { last_funding_rate: 0, next_funding_ts: 0, cumulative_funding_index: INDEX };
    storage::save_funding_state(&mut ctx, M2, &fs).unwrap();
    // CAROL, the ISOLATED short on M2 (the ADL counterparty), anchored at the index: she is owed
    // nothing, so the close can fill against her. (Owed the `+10^19` herself, her silo could not
    // land it and she would be passed over — the AM-3 receiver.)
    let carol = crate::types::PerpPosition { last_funding_index: INDEX, ..pos(&mut ctx, CAROL, M2) };
    storage::save_position(&mut ctx, CAROL, M2, &carol, AccountUpdateReason::Adjustment).unwrap();
    let pf = crate::math::calc_funding_payment(1, INDEX, 0, 2).unwrap();
    assert_eq!(pf, -10_000_000_000_000_000_000);
    let m3_before = pos(&mut ctx, ALICE, M3);
    let f = fold(&mut ctx, ALICE);
    assert_eq!((f.faulted_legs, f.pending_funding_cross), (0, pf), "M2's leg is priced");

    let logs = tick(&mut ctx, M1, px(70));
    let settled: Vec<(Address, u64, i128)> =
        evs::<FundingSettled>(&logs).iter().map(|e| (e.user, e.marketId, e.amount)).collect();
    assert_eq!(settled, vec![(ALICE, M2, pf)], "the full payment, past int64");
    assert_eq!(pos(&mut ctx, ALICE, M1).amount, 0);
    assert_eq!(pos(&mut ctx, ALICE, M2).amount, 0, "M2 is closed, no longer skipped");
    assert_eq!(pos(&mut ctx, ALICE, M3), m3_before, "the zero-mark leg is still skipped");
}

/// **T2 (D5-b, item 9): a CROSSED maker whose pending funding is past `i64` is settled and FILLED,
/// never passed over.** ALICE (cross) long 2 on M2, then M2's index set to `−10^21`: she is owed
/// `PF = +2·10^19`, past `int64`. Her resting ask of 1 @ $100 is reached by BOB's buy. A cross
/// settle lands on the `i128` wallet, so `funding_settlement_fits` is true for her whatever the
/// payment's width: the walk settles her (the FULL payment in `FundingSettled.amount`) and fills
/// her — no `OrderCancelled(MakerInsolvent)`. (Before T2 a payment past `i64` was not settleable,
/// and the maker was cancelled.)
#[test]
fn a_cross_maker_whose_funding_passed_i64_is_settled_and_filled() {
    use crate::interface::IPerpDex::{FundingSettled, OrderCancelled};
    let mut ctx = make_ctx();
    trade(&mut ctx, M2, ALICE, CAROL, BUY, px(100), 2);
    let ask = rest(&mut ctx, ALICE, M2, SELL, px(100), 1);
    const INDEX: i128 = -1_000_000_000_000_000_000_000;
    let fs =
        FundingState { last_funding_rate: 0, next_funding_ts: 0, cumulative_funding_index: INDEX };
    storage::save_funding_state(&mut ctx, M2, &fs).unwrap();
    let pf = crate::math::calc_funding_payment(2, INDEX, 0, 2).unwrap();
    assert_eq!(pf, 20_000_000_000_000_000_000);
    assert!(i64::try_from(pf).is_err(), "fixture: the payment is past int64");
    let cross_wallet =
        |ctx: &mut TestCtx| storage::load_account(ctx, ALICE).unwrap().perp_wallet_balance;
    let w0 = cross_wallet(&mut ctx);

    let logs = ok(&mut ctx, BOB, &order(M2, BUY, px(100), 1, IOC));
    let fills: Vec<(Address, Address, [u8; 32], u64)> = evs::<Trade>(&logs)
        .iter()
        .map(|t| (t.taker, t.maker, t.makerOrderId.0, t.quantity))
        .collect();
    assert_eq!(fills, vec![(BOB, ALICE, ask, 1)], "the cross maker is filled");
    let settled: Vec<(Address, u64, i128)> =
        evs::<FundingSettled>(&logs).iter().map(|e| (e.user, e.marketId, e.amount)).collect();
    assert_eq!(settled, vec![(ALICE, M2, pf)], "the full payment, past int64");
    assert!(
        evs::<OrderCancelled>(&logs).iter().all(|c| c.user != ALICE),
        "not passed over as MakerInsolvent"
    );
    assert_eq!(pos(&mut ctx, ALICE, M2).amount, 1);
    let t = &evs::<Trade>(&logs)[0];
    assert_eq!(
        cross_wallet(&mut ctx),
        w0 + pf + i128::from(t.makerRealizedPnl) - i128::from(t.makerFee),
        "the credit landed whole on her cross wallet"
    );
}

/// ALICE: a ONE-contract CROSSED long on M1 (against BOB) next to a cross wallet of −$9,998,400,
/// reached through the ABI — a 160,000-contract cross long on M2 closed reduce-only into a $0.01
/// bid (a cross reduce is never margin-gated). BOB is ISOLATED short 1,000,000 on M1 (CAROL holds the
/// other side of the 999,999). `E = −$9.998M` against `Σ MM = $16.67`: the whole deficit is M1's
/// MM share, so M1's bankruptcy price is ≈ $9,998,500 — ≈ 100,000× the $100 mark.
fn dust_leg_deep_deficit(ctx: &mut TestCtx) {
    set_wallet(ctx, ALICE, usd(6_000_000));
    for u in [BOB, CAROL, KEEPER] {
        set_wallet(ctx, u, usd(1_000_000_000));
    }
    trade(ctx, M1, ALICE, BOB, BUY, px(100), 1);
    ok(ctx, CAROL, &order(M1, BUY, px(100), 999_999, GTC));
    ok(ctx, BOB, &order(M1, SELL, px(100), 999_999, IOC));
    assert_eq!(pos(ctx, BOB, M1).amount, -1_000_000);
    trade(ctx, M2, ALICE, KEEPER, BUY, px(100), 160_000);
    ok(ctx, MAKER, &order(M2, BUY, 1, 160_000, GTC));
    ok(ctx, ALICE, &order_flags(M2, SELL, 1, 160_000, IOC, RO));
    assert_eq!((pos(ctx, ALICE, M1).amount, pos(ctx, ALICE, M2).amount), (1, 0));
    assert_eq!(wallet(ctx, ALICE), usd(-9_998_400));
}

/// **J4 — the ADL price never leaves `maxPrice`** (P3 review, then Q7). M1's band is wide open
/// (`u32::MAX` bps), so the band does not clamp the bankruptcy price of [`dust_leg_deep_deficit`]'s
/// one-contract leg (≈ $9,998,500) — but `maxPrice` ($1,000,000) does: no fill executes above it
/// (`math::market_band_bounds`). There BOB's 10^6 contracts are worth `1e18`, inside the market's
/// position bound, so nothing about the fill can fault. BOB, bankrupt at that price, takes the
/// contract as fallback tier (his silo's shortfall to the fund), and the deficit the capped price
/// does not transfer stays in ALICE's wallet until the fund clears it (Q8), as under a band clamp.
/// By the tick and by `liquidate()` alike.
///
/// The ADL used to fill at the unclamped ≈ $9,998,500, where BOB's notional is past `i64`: first an
/// `Err` — the sweep PANICKED, and `liquidate()` reverted after three perp writes — then, under J4,
/// BOB as an unvaluable fallback holder.
#[test]
fn adl_never_fills_above_max_price_and_the_fund_clears_what_that_leaves() {
    for manual in [false, true] {
        let mut ctx = make_ctx();
        dust_leg_deep_deficit(&mut ctx);
        let mut mk = storage::load_market(&mut ctx, M1).unwrap().unwrap();
        mk.price_band_bps = u32::MAX;
        storage::save_market(&mut ctx, &mk).unwrap();
        insurance_fund_seeded(&mut ctx, usd(20_000_000));
        let ledger = Ledger::open(&mut ctx);

        let logs = if manual {
            ok(&mut ctx, KEEPER, &liquidate(ALICE, M1))
        } else {
            tick(&mut ctx, M1, px(100))
        };
        ledger.check(&mut ctx, "after the liquidation");
        let max_price = storage::load_market(&mut ctx, M1).unwrap().unwrap().max_price;
        assert_eq!(max_price, px(1_000_000));
        assert_eq!(adls(&logs), vec![(ALICE, BOB, M1, 1, max_price)], "manual {manual}");
        assert_eq!(pos(&mut ctx, ALICE, M1).amount, 0);
        assert_eq!(pos(&mut ctx, BOB, M1).amount, -999_999);
        assert_eq!(wallet(&mut ctx, ALICE), 0, "manual {manual}: cleared");
        assert_eq!(rows(&logs, ALICE).last().unwrap().reason, INSURANCE_CLEAR);
        assert!(!flagged(&mut ctx, ALICE));
        assert!(evs::<InsuranceFundDepleted>(&logs).is_empty(), "the fund covered it");
    }
}

/// **A cross loser's ADL price is clamped into the band** (P3 review) — the IOC's own clamp (Q4),
/// now the ADL's too. [`dust_leg_deep_deficit`] under the fixture's 100% band: the ≈ $9,998,500
/// bankruptcy price is cut to the band's edge, $200, so BOB pays $100 for the contract, not ≈ $10M,
/// and the $9,998,300 the edge did not transfer stays in ALICE's wallet — she is flat, so the
/// insurance fund clears it at the end of the call (Q8). By the tick and by `liquidate()` alike;
/// the sweep used to panic here (an `i64` overflow valuing BOB at the unclamped price).
#[test]
fn a_wallet_deficit_is_adld_no_further_than_the_band_and_the_fund_clears_the_rest() {
    for manual in [false, true] {
        let mut ctx = make_ctx();
        dust_leg_deep_deficit(&mut ctx);
        let if0 = insurance_fund_seeded(&mut ctx, usd(10_000_000));
        let ledger = Ledger::open(&mut ctx);

        let logs = if manual {
            ok(&mut ctx, KEEPER, &liquidate(ALICE, M1))
        } else {
            tick(&mut ctx, M1, px(100))
        };
        ledger.check(&mut ctx, "after the liquidation");
        assert_eq!(adls(&logs), vec![(ALICE, BOB, M1, 1, px(200))], "manual {manual}");
        assert_eq!(pos(&mut ctx, ALICE, M1).amount, 0);
        assert_eq!(wallet(&mut ctx, ALICE), 0, "cleared");
        assert!(!flagged(&mut ctx, ALICE));
        let cleared: Vec<i64> =
            evs::<InsuranceFundChanged>(&logs).iter().map(|c| c.delta).collect();
        assert_eq!(cleared.last(), Some(&usd(-9_998_300)), "the rest of the deficit: {cleared:?}");
        assert_eq!(rows(&logs, ALICE).last().unwrap().reason, INSURANCE_CLEAR);
        assert!(if0 - insurance_fund(&mut ctx) >= i128::from(usd(9_998_300)));
    }
}

/// **No deficit cascade through a solvent cross winner** (P3 review). ALICE: a cross long of 1 on
/// M1 next to a −$10,000 wallet. BOB, CROSSED, is the M1 short (`E = $1,000`) and long 10 on M3
/// against KEEPER (ISOLATED). M1 and M3 run a 5% band. M1's tick ADLs ALICE's contract to BOB at
/// the band's edge, $105 — not at her $10,100 bankruptcy price, which used to push BOB's wallet to
/// −$9,000, and M3's tick then dumped BOB's deficit onto KEEPER at 10× the mark (KEEPER's whole
/// silo) with the fund paying $8,000 more. Now BOB pays $5 and stays healthy, ALICE's $9,995 left
/// over is cleared by the fund, and M3's tick touches nobody.
#[test]
fn a_dust_leg_does_not_cascade_its_wallet_deficit_through_a_solvent_cross_winner() {
    let mut ctx = make_ctx();
    set_type(&mut ctx, BOB, M1, CROSSED);
    set_type(&mut ctx, BOB, M3, CROSSED);
    set_leverage(&mut ctx, BOB, M1, 3);
    set_leverage(&mut ctx, BOB, M3, 3);
    trade(&mut ctx, M1, ALICE, BOB, BUY, px(100), 1);
    trade(&mut ctx, M3, BOB, KEEPER, BUY, px(100), 10);
    set_wallet(&mut ctx, BOB, usd(1_000));
    set_wallet(&mut ctx, ALICE, usd(-10_000));
    let if0 = insurance_fund_seeded(&mut ctx, usd(1_000_000));
    for m in [M1, M3] {
        let mut mk = storage::load_market(&mut ctx, m).unwrap().unwrap();
        mk.price_band_bps = 500;
        storage::save_market(&mut ctx, &mk).unwrap();
    }
    let ledger = Ledger::open(&mut ctx);
    let keeper_silo = pos(&mut ctx, KEEPER, M3).margin;

    let logs = tick(&mut ctx, M1, px(100));
    ledger.check(&mut ctx, "after M1's tick");
    assert_eq!(adls(&logs), vec![(ALICE, BOB, M1, 1, px(105))]);
    assert_eq!(wallet(&mut ctx, BOB), usd(995));
    assert!(!flagged(&mut ctx, BOB) && !fold(&mut ctx, BOB).below_cross_maintenance());
    assert_eq!(wallet(&mut ctx, ALICE), 0);
    assert_eq!(if0 - insurance_fund(&mut ctx), i128::from(usd(9_995)));

    let logs = tick(&mut ctx, M3, px(100));
    ledger.check(&mut ctx, "after M3's tick");
    assert!(adls(&logs).is_empty() && evs::<Liquidation>(&logs).is_empty());
    assert_eq!(
        (pos(&mut ctx, BOB, M3).amount, pos(&mut ctx, KEEPER, M3).margin),
        (10, keeper_silo)
    );
}

// ── A randomised multi-market run ──────────────────────────────────────────────

/// A deterministic PRNG (xorshift64).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// **The sweep never panics, custody always closes, and detection is complete** across a
/// randomised run on three markets: four traders — ALICE and BOB CROSSED everywhere, CAROL CROSSED
/// on M1 / ISOLATED elsewhere, KEEPER ISOLATED — on thin wallets at random leverage, trading against
/// each other and a MAKER, with the clearance fee on, while the oracle walks every market up and down
/// by up to 25% a tick. After EVERY step the custody identity holds and `Σ amount == 0` per market;
/// after every tick of `m`, no account holding a cross position in `m` is left below maintenance
/// unless it is still flagged (the episode could not finish) or another account's liquidation
/// reached it after its own turn (an ADL fill, a maker fill of a liquidation close — the next tick
/// catches it), and after EVERY step no account is flagged without a cross position. Coverage
/// floors: cross episodes, bankrupt ones, and multi-market closes are reached.
#[test]
fn a_randomised_multi_market_run_never_panics_and_detection_is_complete() {
    // At 0.5% of what a close leaves (the rate the floors were tuned at). Floors about half of
    // what this seed reached when they were set (26 / 4 / 3; under O17's remaining-value fee it
    // reaches 28 / 3 / 1); 120 seeds of this run were checked free of any failure but these floors.
    let (episodes, bankrupt, multi) = randomised_multi_market_run(50, 0x0c20_5b1d_9e3f_000f);
    assert!(episodes >= 13, "cross episodes {episodes}");
    assert!(bankrupt >= 2, "bankrupt episodes {bankrupt}");
    assert!(multi >= 1, "multi-market episodes {multi}");
}

/// [`a_randomised_multi_market_run_never_panics_and_detection_is_complete`] at the TESTNET rate
/// (vault spec Q36: 5000 bps, half of what a close leaves) — the fee's size changes every later
/// wallet, so the run takes its own seed and floors.
#[test]
fn a_randomised_multi_market_run_at_the_testnet_fee_rate_never_panics_and_detection_is_complete() {
    // Floors about half of what this seed reaches (30 / 6 / 6). The 50-bps seed reaches no
    // multi-market episode at this rate; 200 seeds of `…_0000..=…_00C7` ran free of any failure
    // but the floors, and this one clears them with the widest margin.
    let (episodes, bankrupt, multi) = randomised_multi_market_run(5_000, 0x0c20_5b1d_9e3f_0083);
    assert!(episodes >= 15, "cross episodes {episodes}");
    assert!(bankrupt >= 3, "bankrupt episodes {bankrupt}");
    assert!(multi >= 3, "multi-market episodes {multi}");
}

/// The run of [`a_randomised_multi_market_run_never_panics_and_detection_is_complete`] at a
/// clearance-fee rate of `fee_bps` on every market, from `seed`; returns its coverage `(cross
/// episodes, bankrupt ones, multi-market ones)`.
fn randomised_multi_market_run(fee_bps: u32, seed: u64) -> (u32, u32, u32) {
    let mut ctx = make_ctx();
    for m in MARKETS {
        // A live clearance fee, a share of what a close leaves (O17).
        set_fee_rate(&mut ctx, m, fee_bps);
        // A live 10% band, so a liquidation closes near the mark, as on a real market.
        let mut mk = storage::load_market(&mut ctx, m).unwrap().unwrap();
        mk.price_band_bps = 1_000;
        storage::save_market(&mut ctx, &mk).unwrap();
    }
    // A deep fund: an ISOLATED liquidation that closes past its bankruptcy is absorbed rather than
    // left unbacked (an unbacked deficit is the one way the identity can open, and it would be an
    // isolated-path event: `InsuranceFundDepleted` is asserted absent below).
    storage::save_insurance_fund(&mut ctx, i128::from(usd(1_000_000_000))).unwrap();
    set_type(&mut ctx, CAROL, M1, CROSSED);
    let traders = [ALICE, BOB, CAROL, KEEPER];
    for m in MARKETS {
        set_type(&mut ctx, BOB, m, CROSSED);
    }
    let mut rng = Rng(seed);
    for &u in &traders {
        set_wallet(&mut ctx, u, usd(1_000));
        for m in MARKETS {
            set_leverage(&mut ctx, u, m, 1 + rng.below(3));
        }
    }
    let mut ledger = Ledger::open(&mut ctx);
    let mut index = [px(100); 3];
    let (mut episodes, mut bankrupt, mut multi, mut ticks) = (0u32, 0u32, 0u32, 0u32);
    for step in 0..1_500u32 {
        let m_i = rng.below(3) as usize;
        let m = MARKETS[m_i];
        match rng.below(10) {
            0..=5 => {
                // A trade: the taker crosses the MAKER's fresh quote at the mark ± a little.
                // Sized off the taker's available balance at its leverage, so accounts run levered.
                let u = traders[rng.below(4) as usize];
                let side = (rng.below(2)) as u8;
                let mark = storage::load_mark_price(&mut ctx, m).unwrap();
                let lev = pos(&mut ctx, u, m).leverage.max(1) as u128;
                let a = fold(&mut ctx, u).a.max(0) as u128;
                let affordable = (a * lev / (mark as u128 * 10_000)).min(200) as u64;
                let qty = 1 + rng.below(affordable.max(1));
                let p = if side == BUY {
                    mark + rng.below(mark / 50 + 1)
                } else {
                    mark.saturating_sub(rng.below(mark / 50 + 1)).max(1)
                };
                if !maker_quote(&mut ctx, m, &order(m, 1 - side, p, qty, GTC), &mut Vec::new()) {
                    // Stale (v46 C): no quote, no trade this step.
                    ledger.check(&mut ctx, &format!("step {step}"));
                    continue;
                }
                // Refusals (margin, `-2023`, a stale cross leg) are part of the run.
                let _ = call(&mut ctx, u, &order(m, side, p, qty, IOC));
                let _ = JournalTr::take_logs(ctx.journal_mut());
                // Whatever the taker did not take is withdrawn again.
                let ids: Vec<[u8; 32]> = storage::load_buy_orders(&mut ctx, MAKER, m)
                    .unwrap()
                    .iter()
                    .chain(storage::load_sell_orders(&mut ctx, MAKER, m).unwrap().iter())
                    .map(|e| e.order_id)
                    .collect();
                for id in ids {
                    ok(
                        &mut ctx,
                        MAKER,
                        &crate::interface::IPerpDex::cancelOrderCall {
                            orderId: id.into(),
                            marketId: m,
                        }
                        .abi_encode(),
                    );
                }
            }
            6 => {
                // A resting quote of a trader, sometimes left for the episode to cancel.
                let u = traders[rng.below(4) as usize];
                let mark = storage::load_mark_price(&mut ctx, m).unwrap();
                let side = rng.below(2) as u8;
                let p = if side == BUY { mark * 9 / 10 } else { mark * 11 / 10 };
                let _ = call(&mut ctx, u, &order(m, side, p.max(1), 1 + rng.below(3), GTC));
                let _ = JournalTr::take_logs(ctx.journal_mut());
            }
            _ => {
                // The oracle: up or down by up to 25%, floored at $5.
                let holders: Vec<Address> = traders
                    .iter()
                    .copied()
                    .filter(|&u| {
                        let p = pos(&mut ctx, u, m);
                        p.amount != 0
                            && crate::margin::margin_type::effective_margin_type(&p)
                                == MarginType::Crossed
                    })
                    .collect();
                let d = index[m_i] * rng.below(31) / 100;
                index[m_i] =
                    if rng.below(2) == 0 { index[m_i] + d } else { index[m_i].saturating_sub(d) }
                        .max(px(5));
                // The feed publishes `m` at the CURRENT window (or one interval after its last,
                // when that is later): a market ticked less often catches up with the clock
                // instead of trailing it for good — which, at an old window, would leave its
                // price stale for the v46 guard however often it ticked.
                let now = PerpHost::timestamp(&ctx);
                let last = storage::load_index_price_state(&mut ctx, m).unwrap().timestamp;
                let logs = tick_at(&mut ctx, m, index[m_i], (last + 15).max(now - now % 15));
                assert!(
                    evs::<crate::interface::IPerpDex::InsuranceFundDepleted>(&logs).is_empty(),
                    "step {step}: the fund ran dry"
                );
                ticks += 1;
                let started = evs::<CrossLiquidationStarted>(&logs);
                episodes += started.len() as u32;
                bankrupt += started.iter().filter(|s| s.crossMarginBalance < 0).count() as u32;
                for s in &started {
                    let n = evs::<Liquidation>(&logs).iter().filter(|l| l.user == s.user).count();
                    multi += (n > 1) as u32;
                }
                for u in holders {
                    // Reached by another account's liquidation after its own turn in the sweep —
                    // an ADL fill, or a maker fill of a liquidation close (D13: a cross maker fill
                    // is not account-checked) — it is caught by the next tick of its markets.
                    let reached = adls(&logs).iter().any(|a| a.1 == u)
                        || evs::<Trade>(&logs).iter().any(|t| t.maker == u);
                    let f = fold(&mut ctx, u);
                    assert!(
                        !f.below_cross_maintenance() || flagged(&mut ctx, u) || reached,
                        "step {step}: {u} holds a cross position in market {m} and was left \
                         below maintenance, unflagged, by its tick: {f:?}"
                    );
                }
            }
        }
        ledger.check(&mut ctx, &format!("step {step}"));
        // The flag never outlives the account's last cross position, whatever closed it.
        for &u in &traders {
            if flagged(&mut ctx, u) {
                assert!(
                    MARKETS.iter().any(|&m| {
                        let p = pos(&mut ctx, u, m);
                        p.amount != 0
                            && crate::margin::margin_type::effective_margin_type(&p)
                                == MarginType::Crossed
                    }),
                    "step {step}: {u} is flagged with no cross position"
                );
            }
        }
        // Top up a FLAT account the run has drained, so it keeps trading.
        for &u in &traders {
            let flat = storage::load_account(&mut ctx, u).unwrap().open_position_count == 0;
            if flat && wallet(&mut ctx, u) < usd(200) && !flagged(&mut ctx, u) {
                let a = storage::load_account(&mut ctx, u).unwrap();
                let spot: U256 = a.usdc_balance.clone().into();
                let top_up = usd(1_000);
                storage::mutate_account(&mut ctx, u, |a| {
                    a.usdc_balance = (spot + U256::from(top_up as u64)).into();
                })
                .unwrap();
                // New money from outside the system: the identity's total grows by exactly it.
                ledger.total += top_up as i128;
                ok(
                    &mut ctx,
                    u,
                    &crate::interface::IPerpDex::transferToPerpCall { amount: top_up as u64 }
                        .abi_encode(),
                );
            }
        }
    }
    eprintln!(
        "coverage at {fee_bps} bps: ticks {ticks}, cross episodes {episodes}, bankrupt {bankrupt}, \
         multi-market {multi}"
    );
    (episodes, bankrupt, multi)
}

/// **TOTAL under stress: deep negative wallets and an EMPTY insurance fund.** A randomised run on
/// three markets with a moving block clock (so marks go stale and episodes skip them), a live 15%
/// band, the clearance fee on M2 only, and the insurance fund held at 0 (re-emptied every 100
/// steps): ALICE and BOB CROSSED everywhere, CAROL CROSSED on M1/M2 and ISOLATED on M3, KEEPER
/// ISOLATED. Each step is a trade, a reduce-only close of a whole position, a resting order
/// (reduce-only or not), a fixture that drives a position holder's wallet deep below zero (to
/// −$5,000), a keeper's `liquidate()` of a random (account, market), a `drainDeferredWork`, or an
/// oracle tick moving a market up to ±40%.
///
/// After EVERY step:
/// * no panic — every sweep, episode, ADL and end-of-call settlement is total;
/// * a refused call wrote nothing (validate-then-apply);
/// * the custody identity holds, opened by exactly what `InsuranceFundDepleted` says the empty fund
///   could not pay (isolated bad debt and cleared negative wallets) — nothing else creates value;
/// * `Σ amount == 0` per market, and no CROSSED position holds a silo;
/// * a FLAT account never has a negative wallet (Q8: cleared at the end of the call that made it
///   flat), and a flagged account always holds a cross position.
///
/// After every tick of `m`: no account holding a cross position in `m` is below maintenance and
/// unflagged, unless an ADL fill of that very tick reached it after its own turn in the sweep.
/// Coverage floors (about half of what this seed reaches): episodes, bankrupt episodes, wallets
/// cleared, deficits taking the fund below zero (`InsuranceFundDepleted`), stale markets skipped.
#[test]
fn a_randomised_run_with_deep_negative_wallets_and_an_empty_fund_never_panics() {
    let mut ctx = make_ctx();
    set_fee_rate(&mut ctx, M2, 5_000);
    for m in MARKETS {
        let mut mk = storage::load_market(&mut ctx, m).unwrap().unwrap();
        mk.price_band_bps = 1_500;
        storage::save_market(&mut ctx, &mk).unwrap();
    }
    for m in MARKETS {
        set_type(&mut ctx, BOB, m, CROSSED);
    }
    set_type(&mut ctx, CAROL, M1, CROSSED);
    set_type(&mut ctx, CAROL, M2, CROSSED);
    let traders = [ALICE, BOB, CAROL, KEEPER];
    let mut rng = Rng(0x5eed_0b3b_c1ea_7001);
    for &u in &traders {
        set_wallet(&mut ctx, u, usd(2_000));
        for m in MARKETS {
            set_leverage(&mut ctx, u, m, 1 + rng.below(3));
        }
    }
    let mut now = 1_000u64;
    ctx.block.timestamp = U256::from(now);
    for m in MARKETS {
        tick_at(&mut ctx, m, px(100), now);
    }
    storage::save_insurance_fund(&mut ctx, 0).unwrap();
    let mut ledger = Ledger::open(&mut ctx);
    let mut index = [px(100); 3];
    let (mut episodes, mut bankrupt, mut cleared, mut depleted, mut stale_skips) =
        (0u32, 0u32, 0u32, 0u32, 0u32);

    // One call: a refusal must not write; an accepted call's logs are collected.
    fn run(ctx: &mut TestCtx, caller: Address, input: &[u8], logs: &mut Vec<Log>) -> bool {
        let writes = ctx.perp_write_count();
        let out = call(ctx, caller, input);
        let l = JournalTr::take_logs(ctx.journal_mut());
        if out.reverted {
            let reason = revert_reason(&out);
            assert_eq!(ctx.perp_write_count(), writes, "a refused call wrote: {reason}");
            assert!(l.is_empty());
            return false;
        }
        logs.extend(l);
        true
    }
    fn withdraw_quotes(ctx: &mut TestCtx, m: u64, logs: &mut Vec<Log>) {
        let ids: Vec<[u8; 32]> = storage::load_buy_orders(ctx, MAKER, m)
            .unwrap()
            .iter()
            .chain(storage::load_sell_orders(ctx, MAKER, m).unwrap().iter())
            .map(|e| e.order_id)
            .collect();
        for id in ids {
            let cancel =
                crate::interface::IPerpDex::cancelOrderCall { orderId: id.into(), marketId: m };
            assert!(run(ctx, MAKER, &cancel.abi_encode(), logs));
        }
    }

    for step in 0..2_000u32 {
        now += 3;
        ctx.block.timestamp = U256::from(now);
        if step % 100 == 0 {
            ledger.total -= insurance_fund(&mut ctx);
            storage::save_insurance_fund(&mut ctx, 0).unwrap();
        }
        let m_i = rng.below(3) as usize;
        let m = MARKETS[m_i];
        let mark = storage::load_mark_price(&mut ctx, m).unwrap();
        let mut logs = Vec::new();
        let mut ticked = None;
        match rng.below(20) {
            0..=8 => {
                // A trade against a fresh MAKER quote near the mark, sized off available balance.
                let u = traders[rng.below(4) as usize];
                let side = rng.below(2) as u8;
                let lev = pos(&mut ctx, u, m).leverage.max(1) as u128;
                let a = fold(&mut ctx, u).a.max(0) as u128;
                let affordable = (a * lev / (mark as u128 * 10_000)).min(200) as u64;
                let qty = 1 + rng.below(affordable.max(1));
                let p = if side == BUY {
                    mark + rng.below(mark / 20 + 1)
                } else {
                    mark.saturating_sub(rng.below(mark / 20 + 1)).max(1)
                };
                // (A stale market's quote is refused — v46 C — and the step trades nothing.)
                if maker_quote(&mut ctx, m, &order(m, 1 - side, p, qty, GTC), &mut logs) {
                    run(&mut ctx, u, &order(m, side, p, qty, IOC), &mut logs);
                    withdraw_quotes(&mut ctx, m, &mut logs);
                }
            }
            9..=10 => {
                // A trader closes a whole position with a reduce-only IOC, at whatever the book
                // gives.
                let u = traders[rng.below(4) as usize];
                let amount = pos(&mut ctx, u, m).amount;
                if amount != 0 {
                    let (side, qty) = (if amount > 0 { SELL } else { BUY }, amount.unsigned_abs());
                    let p = if side == SELL {
                        mark.saturating_sub(rng.below(mark / 10 + 1)).max(1)
                    } else {
                        mark + rng.below(mark / 10 + 1)
                    };
                    if maker_quote(&mut ctx, m, &order(m, 1 - side, p, qty, GTC), &mut logs) {
                        run(&mut ctx, u, &order_flags(m, side, p, qty, IOC, RO), &mut logs);
                        withdraw_quotes(&mut ctx, m, &mut logs);
                    }
                }
            }
            11 => {
                // A resting order of a trader — reduce-only half the time — left for the episode.
                let u = traders[rng.below(4) as usize];
                let side = rng.below(2) as u8;
                let p = if side == BUY { mark * 9 / 10 } else { mark * 11 / 10 };
                let flags = if rng.below(2) == 0 { RO } else { 0 };
                let input = order_flags(m, side, p.max(1), 1 + rng.below(3), GTC, flags);
                run(&mut ctx, u, &input, &mut logs);
            }
            12 => {
                // Fixture: a position holder's wallet driven deep below zero (value leaves the
                // system — the identity's total moves by exactly it).
                let u = traders[rng.below(4) as usize];
                if storage::load_account(&mut ctx, u).unwrap().open_position_count > 0 {
                    let old = wallet(&mut ctx, u);
                    let new = -usd(rng.below(5_000) as i64);
                    set_wallet(&mut ctx, u, new);
                    ledger.total += new as i128 - old as i128;
                }
            }
            13 => {
                let u = traders[rng.below(4) as usize];
                run(&mut ctx, ADMIN, &liquidate(u, m), &mut logs);
            }
            14 => {
                let drain = drainDeferredWorkCall { marketId: m }.abi_encode();
                run(&mut ctx, KEEPER, &drain, &mut logs);
            }
            _ => {
                let d = index[m_i] * rng.below(41) / 100;
                index[m_i] =
                    if rng.below(2) == 0 { index[m_i] + d } else { index[m_i].saturating_sub(d) }
                        .max(px(5));
                let last = storage::load_index_price_state(&mut ctx, m).unwrap().timestamp;
                let ts = now.max(last + 15);
                logs.extend(tick_at(&mut ctx, m, index[m_i], ts));
                ticked = Some(m);
            }
        }

        // The signed fund carries every deficit (O15): a depletion moves nothing in the identity.
        depleted += evs::<InsuranceFundDepleted>(&logs).len() as u32;
        ledger.check(&mut ctx, &format!("step {step}"));
        let started = evs::<CrossLiquidationStarted>(&logs);
        episodes += started.len() as u32;
        bankrupt += started.iter().filter(|s| s.crossMarginBalance < 0).count() as u32;
        cleared += evs::<AccountBalanceChanged>(&logs)
            .iter()
            .filter(|r| r.reason == INSURANCE_CLEAR && r.user != ADMIN)
            .count() as u32;
        for &u in &traders {
            let acct = storage::load_account(&mut ctx, u).unwrap();
            if acct.open_position_count == 0 {
                assert!(
                    acct.perp_wallet_balance >= 0,
                    "step {step}: {u} is flat at a negative wallet"
                );
            }
            let cross_positions: Vec<u64> = MARKETS
                .iter()
                .copied()
                .filter(|&k| {
                    let p = pos(&mut ctx, u, k);
                    p.amount != 0
                        && crate::margin::margin_type::effective_margin_type(&p)
                            == MarginType::Crossed
                })
                .collect();
            if acct.in_liquidation() {
                assert!(
                    !cross_positions.is_empty(),
                    "step {step}: {u} flagged with no cross position"
                );
                // A flagged account below maintenance holding a STALE market the episode skipped.
                stale_skips += cross_positions
                    .iter()
                    .filter(|&&k| {
                        let ts = storage::load_index_price_state(&mut ctx, k).unwrap().mark_ts();
                        now.saturating_sub(ts) > crate::risk::cross_liquidation::STALE_MULT * 15
                    })
                    .count() as u32;
            }
            if let Some(t) = ticked {
                // Reached by another account's liquidation after its own turn in the sweep: an
                // ADL fill, or a maker fill of a liquidation close (D13 — a cross maker fill is not
                // account-checked; the next tick of any of its markets catches it).
                let reached = adls(&logs).iter().any(|a| a.1 == u)
                    || evs::<Trade>(&logs).iter().any(|t| t.maker == u);
                if cross_positions.contains(&t) && !reached {
                    let f = fold(&mut ctx, u);
                    assert!(
                        !f.below_cross_maintenance() || acct.in_liquidation(),
                        "step {step}: {u} holds a cross position in market {t} and was left below \
                         maintenance, unflagged, by its tick: {f:?}"
                    );
                }
            }
        }
        // Top up a FLAT, drained account so it keeps trading.
        for &u in &traders {
            let flat = storage::load_account(&mut ctx, u).unwrap().open_position_count == 0;
            if flat && wallet(&mut ctx, u) < usd(200) {
                deposit(&mut ctx, &mut ledger, u, usd(2_000));
            }
        }
    }
    eprintln!(
        "coverage: episodes {episodes}, bankrupt {bankrupt}, wallets cleared {cleared}, depleted \
         {depleted}, flagged-on-stale step-accounts {stale_skips}"
    );
    // This seed reaches 73 / 53 / 54 / 47 / 142. Across 120 seeds the minima were 42 / 34 / 36 /
    // 32 / 36, and no seed failed any per-step property.
    assert!(episodes >= 30, "episodes {episodes}");
    assert!(bankrupt >= 20, "bankrupt episodes {bankrupt}");
    assert!(cleared >= 20, "wallets cleared {cleared}");
    assert!(depleted >= 20, "depleted deficits {depleted}");
    assert!(stale_skips >= 20, "flagged on a stale market {stale_skips}");
}

// ── Q6: a maker-capped cross close resumes on the drain instead of ADL ──────────────────────────
//
// The IOC of a cross close stops on the distinct-maker cap (128) with the next maker in band still
// live: the rest is not ADL'd and the episode does not move on to the account's next market — it
// stops at the capped market, sets its `deferred_work`, and the next pass resumes there against
// the book. ADL still takes what the book leaves once it runs out.

/// The `i`-th single-lot maker: a `0x66…` address (clear of every named account here), its own
/// account so each is a distinct maker.
fn capped_maker(i: usize) -> Address {
    let mut b = [0u8; 20];
    b[0] = 0x66;
    b[12..].copy_from_slice(&(i as u64).to_be_bytes());
    Address::from(b)
}

/// `n` distinct makers (wallet [`WALLET`], the default CROSSED type), each resting BUY 1 @ `price`
/// in market `m`.
fn capped_makers(ctx: &mut TestCtx, m: u64, n: usize, price: u64) {
    for i in 0..n {
        let maker = capped_maker(i);
        JournalTr::load_account(ctx.journal_mut(), maker).unwrap();
        let a = UserAccount { perp_wallet_balance: i128::from(WALLET), ..UserAccount::default() };
        storage::save_account(ctx, maker, a, AccountUpdateReason::Adjustment).unwrap();
        rest(ctx, maker, m, BUY, price, 1);
    }
    storage::flush_account_snapshots(ctx).unwrap();
    let _ = JournalTr::take_logs(ctx.journal_mut());
}

/// `Σ amount` in `m` over `users` and the first `n` capped makers — the `Ledger` does not hold the
/// makers, so conservation is checked on the positions directly.
fn sigma_amount(ctx: &mut TestCtx, m: u64, users: &[Address], n: usize) -> i64 {
    users.iter().map(|u| pos(ctx, *u, m).amount).sum::<i64>()
        + (0..n).map(|i| pos(ctx, capped_maker(i), m).amount).sum::<i64>()
}

/// ALICE cross long 135 @ $100 in M1 against BOB, wallet $2,750, and `makers` single-lot bids at
/// $80: `E = 2_750_000_000` against `Σ MM = 135·100e6/6 = 2_250_000_000` at $100.
fn capped_cross_fixture(ctx: &mut TestCtx, makers: usize) {
    trade(ctx, M1, ALICE, BOB, BUY, px(100), 135);
    set_wallet(ctx, ALICE, usd(2_750));
    capped_makers(ctx, M1, makers, px(80));
    let f = fold(ctx, ALICE);
    assert_eq!((f.e, f.cross_mm), (2_750_000_000, 2_250_000_000));
}

/// `drainDeferredWork(m)` by KEEPER → `(moreRemaining, logs)`.
fn drain_market(ctx: &mut TestCtx, m: u64) -> (bool, Vec<Log>) {
    let out = call(ctx, KEEPER, &drainDeferredWorkCall { marketId: m }.abi_encode());
    assert!(!out.reverted, "{}", revert_reason(&out));
    let more = drainDeferredWorkCall::abi_decode_returns(&out.bytes).unwrap();
    (more, JournalTr::take_logs(ctx.journal_mut()))
}

/// **The tick stops at the cap without ADL; the drain closes the rest on the book.** 135 bids for
/// a long of 135 at $80: `E = 2,750 − 2,700 = $50` against `Σ MM` $1,800 before the close. The IOC
/// fills 128 makers and stops on the cap with 7 bids live; the account is still below maintenance
/// (`E = 50_000_000` < `Σ MM = 7·80e6/6 = 93_333_333`), but the 7 are left to the drain — before Q6
/// they were ADL'd to BOB. The drain resumes the episode at M1, fills the 7 on the book and ends it.
#[test]
fn a_maker_capped_cross_close_resumes_on_the_drain_instead_of_adl() {
    let mut ctx = make_ctx();
    capped_cross_fixture(&mut ctx, 135);

    let logs = tick(&mut ctx, M1, px(80));
    assert_eq!(pos(&mut ctx, ALICE, M1).amount, 7);
    assert_eq!(evs::<Trade>(&logs).len(), 128);
    assert!(adls(&logs).is_empty(), "the capped rest must not be ADL'd: {:?}", adls(&logs));
    assert_eq!(storage::load_bid_count(&mut ctx, M1, px(80)).unwrap(), 7);
    assert_eq!(pos(&mut ctx, BOB, M1).amount, -135);
    assert_eq!(deferred_of(&mut ctx, M1), 1);
    assert!(flagged(&mut ctx, ALICE));
    let f = fold(&mut ctx, ALICE);
    assert_eq!((f.e, f.cross_mm), (50_000_000, 93_333_333));
    let rows: Vec<(i64, u64)> = evs::<Liquidation>(&logs).iter().map(|l| (l.amount, l.reward)).collect();
    assert_eq!(rows, [(135, 0)]);
    assert_eq!(evs::<CrossLiquidationStarted>(&logs).len(), 1);
    assert!(evs::<CrossLiquidationEnded>(&logs).is_empty());
    assert_eq!(sigma_amount(&mut ctx, M1, &[ALICE, BOB], 135), 0);

    let (more, logs) = drain_market(&mut ctx, M1);
    assert!(!more);
    assert_eq!(evs::<Trade>(&logs).len(), 7);
    assert!(adls(&logs).is_empty());
    assert_eq!(pos(&mut ctx, ALICE, M1).amount, 0);
    assert_eq!(pos(&mut ctx, BOB, M1).amount, -135);
    assert!(!flagged(&mut ctx, ALICE));
    assert_eq!(evs::<CrossLiquidationEnded>(&logs).len(), 1);
    assert_eq!(deferred_of(&mut ctx, M1), 0);
    let rows: Vec<(i64, u64)> = evs::<Liquidation>(&logs).iter().map(|l| (l.amount, l.reward)).collect();
    assert_eq!(rows, [(7, 0)], "one row per pass");
    assert_eq!(wallet(&mut ctx, ALICE), 50_000_000);
    assert_eq!(sigma_amount(&mut ctx, M1, &[ALICE, BOB], 135), 0);
}

/// **Once the book runs out, the cross rest still goes to ADL.** 130 bids: the tick stops on the
/// cap with 2 bids left and 7 open; the drain fills the 2, the book is empty, and the last 5 are
/// ADL'd to BOB at the mark — the account ends at `E` $50 < `Σ MM` $66.67 for 5 contracts, but
/// `E ≥ 0`, so the winners take exposure, not money.
#[test]
fn a_maker_capped_cross_rest_still_adls_once_the_book_runs_out() {
    let mut ctx = make_ctx();
    capped_cross_fixture(&mut ctx, 130);

    let logs = tick(&mut ctx, M1, px(80));
    assert_eq!(pos(&mut ctx, ALICE, M1).amount, 7);
    assert!(adls(&logs).is_empty());
    assert_eq!(storage::load_bid_count(&mut ctx, M1, px(80)).unwrap(), 2);
    assert_eq!(deferred_of(&mut ctx, M1), 1);

    let (more, logs) = drain_market(&mut ctx, M1);
    assert!(!more);
    assert_eq!(evs::<Trade>(&logs).len(), 2);
    assert_eq!(adls(&logs), [(ALICE, BOB, M1, 5, px(80))]);
    assert_eq!(pos(&mut ctx, ALICE, M1).amount, 0);
    assert_eq!(pos(&mut ctx, BOB, M1).amount, -130);
    assert_eq!(evs::<CrossLiquidationEnded>(&logs).len(), 1);
    assert_eq!(deferred_of(&mut ctx, M1), 0);
    assert_eq!(sigma_amount(&mut ctx, M1, &[ALICE, BOB], 130), 0);
}

/// **A cross close whose capped walk filled NOTHING goes to ADL** (Q6 review). 130 makers rest a
/// bid at $80 at a stored 50x while M1's tier 0 admits it; `setMarginTiers` then lowers tier 0 to
/// 20x, so the per-open tier guard — which covers CROSSED makers — refuses each at its fill
/// (cancelled `MakerInsolvent`). An honest bid of 135 rests behind them. The tick's IOC spends the
/// 128-maker cap on refused makers and fills nothing: no evidence of liquidity, so the rest is not
/// left to the drain — ALICE's 135 go to BOB by ADL at the mark (`E = $50 ≥ 0`) in the same pass,
/// nothing is deferred, and the episode ends.
#[test]
fn a_maker_capped_cross_close_that_filled_nothing_goes_to_adl() {
    use crate::interface::IPerpDex::setMarginTiersCall;
    let tiers = |max_leverage: u32| {
        setMarginTiersCall {
            marketId: M1,
            lowerBounds: vec![0],
            maxLeverages: vec![max_leverage],
            maintMarginRatesPpm: vec![0],
            notionalCap: 0,
        }
        .abi_encode()
    };
    let mut ctx = make_ctx();
    trade(&mut ctx, M1, ALICE, BOB, BUY, px(100), 135);
    set_wallet(&mut ctx, ALICE, usd(2_750));
    ok(&mut ctx, ADMIN, &tiers(50));
    for i in 0..130 {
        let maker = capped_maker(i);
        JournalTr::load_account(ctx.journal_mut(), maker).unwrap();
        let a = UserAccount { perp_wallet_balance: i128::from(WALLET), ..UserAccount::default() };
        storage::save_account(&mut ctx, maker, a, AccountUpdateReason::Adjustment).unwrap();
        set_leverage(&mut ctx, maker, M1, 50);
        rest(&mut ctx, maker, M1, BUY, px(80), 1);
    }
    let honest = capped_maker(1_000);
    JournalTr::load_account(ctx.journal_mut(), honest).unwrap();
    let a = UserAccount { perp_wallet_balance: i128::from(WALLET), ..UserAccount::default() };
    storage::save_account(&mut ctx, honest, a, AccountUpdateReason::Adjustment).unwrap();
    rest(&mut ctx, honest, M1, BUY, px(80), 135);
    ok(&mut ctx, ADMIN, &tiers(20));
    storage::flush_account_snapshots(&mut ctx).unwrap();
    let _ = JournalTr::take_logs(ctx.journal_mut());

    let logs = tick(&mut ctx, M1, px(80));
    assert!(evs::<Trade>(&logs).is_empty(), "every maker the walk reached was refused");
    let cancels: Vec<(Address, u8)> =
        evs::<OrderCancelled>(&logs).iter().map(|c| (c.user, c.reason)).collect();
    assert_eq!(cancels.len(), 128);
    assert!(cancels.iter().all(|&(u, r)| u != honest && r == 2), "MakerInsolvent: {cancels:?}");
    assert_eq!(adls(&logs), [(ALICE, BOB, M1, 135, px(80))], "ADL'd in the same pass");
    assert_eq!(pos(&mut ctx, ALICE, M1).amount, 0);
    assert_eq!(pos(&mut ctx, BOB, M1).amount, 0);
    assert_eq!(deferred_of(&mut ctx, M1), 0);
    assert!(!flagged(&mut ctx, ALICE));
    assert_eq!(storage::load_bid_count(&mut ctx, M1, px(80)).unwrap(), 3, "2 refused + honest");
}

/// **The cap decides when, never what: a capped market is finished before the episode moves on.**
/// ALICE also holds 10 long in M2 (wallet $2,950: `E = 2_950_000_000` vs `Σ MM = 2_416_666_666`),
/// with MAKER bidding 10 @ $100 there. The tick of M1 caps after 128 fills — `E` $250 against
/// `Σ MM = 93_333_333 + 166_666_666` — and the episode stops at M1 rather than closing M2 against
/// its book. The drain finishes M1, which restores the account, so M2 is never touched: the
/// uncapped liquidation's outcome. (Moving on instead closed M2 in the tick and left M1 at 7.)
#[test]
fn a_maker_capped_market_is_finished_before_the_episode_moves_on() {
    let mut ctx = make_ctx();
    trade(&mut ctx, M1, ALICE, BOB, BUY, px(100), 135);
    trade(&mut ctx, M2, ALICE, CAROL, BUY, px(100), 10);
    set_wallet(&mut ctx, ALICE, usd(2_950));
    capped_makers(&mut ctx, M1, 135, px(80));
    rest(&mut ctx, MAKER, M2, BUY, px(100), 10);
    let _ = JournalTr::take_logs(ctx.journal_mut());
    let f = fold(&mut ctx, ALICE);
    assert_eq!((f.e, f.cross_mm), (2_950_000_000, 2_416_666_666));

    let logs = tick(&mut ctx, M1, px(80));
    // M2's mark (published at 0) is 15 s old: fresh (≤ 3 × 15), so only the cap kept it open.
    assert_eq!(ctx.block.timestamp, U256::from(15));
    assert_eq!((pos(&mut ctx, ALICE, M1).amount, pos(&mut ctx, ALICE, M2).amount), (7, 10));
    assert!(adls(&logs).is_empty());
    assert_eq!(deferred_of(&mut ctx, M1), 1);
    assert!(flagged(&mut ctx, ALICE));
    let f = fold(&mut ctx, ALICE);
    assert_eq!((f.e, f.cross_mm), (250_000_000, 259_999_999));
    let rows: Vec<(u64, i64)> =
        evs::<Liquidation>(&logs).iter().map(|l| (l.marketId, l.amount)).collect();
    assert_eq!(rows, [(M1, 135)], "M2 is not closed while M1's book still has liquidity");

    let (_, logs) = drain_market(&mut ctx, M1);
    assert_eq!((pos(&mut ctx, ALICE, M1).amount, pos(&mut ctx, ALICE, M2).amount), (0, 10));
    assert!(adls(&logs).is_empty());
    assert!(!flagged(&mut ctx, ALICE));
    assert_eq!(fold(&mut ctx, ALICE).cross_mm, 166_666_666);
    let rows: Vec<(u64, i64)> =
        evs::<Liquidation>(&logs).iter().map(|l| (l.marketId, l.amount)).collect();
    assert_eq!(rows, [(M1, 7)]);
    assert_eq!(sigma_amount(&mut ctx, M1, &[ALICE, BOB], 135), 0);
    assert_eq!(sigma_amount(&mut ctx, M2, &[ALICE, CAROL, MAKER], 0), 0);
}

/// **A close the maker cap splits over two passes pays no more than one pass** (vault spec §13.5,
/// §13.6 v0.4, P4) — the engine-level twin of
/// `phase_fee_tests::a_close_split_in_two_pays_no_more_than_one`, on the fixture of
/// [`a_maker_capped_market_is_finished_before_the_episode_moves_on`] at the testnet 5000 bps.
/// Split: the tick fills 128 single-lot makers and leaves the account below maintenance (`E` $250 <
/// `Σ MM` $260), so that phase pays 0; the drain fills the other 7 and restores it, paying half
/// its headroom, `⌊($250 − $166.67) / 2⌋ = 41_666_667`. One pass: the same 135 from ONE maker
/// close M1 in one IOC phase, which pays the same. (A phase that restores an account that was
/// below maintenance before it always meets the headroom cap — its share of `E`, `E · ΔMM /
/// Σ MM_before`, is at least `E − Σ MM_after` — so on an episode's real path the split and the
/// one pass pay alike; the pure test covers the states where they differ.)
#[test]
fn a_maker_capped_split_close_pays_no_more_than_the_one_pass_close() {
    let run = |split: bool| {
        let mut ctx = make_ctx();
        for m in [M1, M2] {
            set_fee_rate(&mut ctx, m, 5_000);
        }
        trade(&mut ctx, M1, ALICE, BOB, BUY, px(100), 135);
        trade(&mut ctx, M2, ALICE, CAROL, BUY, px(100), 10);
        set_wallet(&mut ctx, ALICE, usd(2_950));
        if split {
            capped_makers(&mut ctx, M1, 135, px(80));
        } else {
            rest(&mut ctx, MAKER, M1, BUY, px(80), 135);
        }
        rest(&mut ctx, MAKER, M2, BUY, px(100), 10);
        let _ = JournalTr::take_logs(ctx.journal_mut());
        let if0 = insurance_fund(&mut ctx);
        let mut logs = tick(&mut ctx, M1, px(80));
        if split {
            assert_eq!(pos(&mut ctx, ALICE, M1).amount, 7, "capped");
            let (more, drained) = drain_market(&mut ctx, M1);
            assert!(!more);
            logs.extend(drained);
        }
        let rewards: Vec<u64> = evs::<Liquidation>(&logs).iter().map(|l| l.reward).collect();
        assert_eq!((pos(&mut ctx, ALICE, M1).amount, pos(&mut ctx, ALICE, M2).amount), (0, 10));
        assert!(adls(&logs).is_empty());
        assert!(!flagged(&mut ctx, ALICE));
        (rewards, insurance_fund(&mut ctx) - if0, wallet(&mut ctx, ALICE))
    };
    let (split_rewards, split_fee, split_wallet) = run(true);
    let (one_rewards, one_fee, one_wallet) = run(false);
    assert_eq!(split_rewards, [0, 41_666_667], "the capped pass pays 0, the restoring one the cap");
    assert_eq!(one_rewards, [41_666_667]);
    assert!(split_fee <= one_fee, "split {split_fee} > one pass {one_fee}");
    assert_eq!((split_fee, one_fee), (41_666_667, 41_666_667));
    assert_eq!(split_wallet, one_wallet);
    assert_eq!(one_wallet, usd(250) - 41_666_667);
}

// ── A cross ADL is held at `maxPrice` too (owner decision 2026-11-19) ───────────────────────────
//
// `min(the episode's price, maxPrice)`: in the window after a lowering under the stored mark, the
// mark branch fills at `maxPrice`, a long loser's gap taking the band edge's route (the next leg,
// then Q8).
mod adl_max_price;

// ── The emergency stop: an episode skips a HALTED leg (spec §5.3) ───────────────────────────────
mod halted_leg;

// ── v44 V5b: an episode cancels a halted market's orders between two `cancelMarketOrders` ───────
mod market_cancel;

/// **…and `Started` carries an `E` past `i64::MIN` exactly.** ALICE's cross wallet is a receivable
/// past `i64::MIN` (fixture) beside a cross long on M1; the $99 tick finds `E = W − $10` far below
/// `Σ MM` and starts the episode. `Started` used to clamp that `E` to `i64::MIN`; it now publishes
/// it to the unit. The close then runs to the end on the sweep, total throughout — the position is
/// ADL'd, `Ended` carries the wallet the close left, and the part of that receivable no fund covers
/// is published as bad debt in `uint64` rows that sum to it, leaving the wallet at 0.
#[test]
fn the_episode_start_carries_a_cross_margin_balance_past_i64_min_exactly() {
    let mut ctx = make_ctx();
    trade(&mut ctx, M1, ALICE, BOB, BUY, px(100), 10);
    let past = i128::from(i64::MIN) - i128::from(usd(5));
    storage::mutate_account(&mut ctx, ALICE, |a| a.perp_wallet_balance = past).unwrap();
    assert_eq!(insurance_fund(&mut ctx), 0, "nothing to absorb it: all of it is bad debt");

    let logs = tick(&mut ctx, M1, px(99));
    let started = evs::<CrossLiquidationStarted>(&logs);
    assert_eq!(started.len(), 1);
    assert_eq!(started[0].crossMarginBalance, past - i128::from(usd(10)), "W + uPnL, unclamped");
    assert!(started[0].crossMarginBalance < i128::from(i64::MIN));
    assert_eq!(pos(&mut ctx, ALICE, M1).amount, 0, "closed");
    let ended = evs::<CrossLiquidationEnded>(&logs);
    assert_eq!(ended.len(), 1);
    let e_end = ended[0].crossMarginBalance;
    assert!(e_end < 0, "the close left a receivable: {e_end}");
    let bad_debt: i128 =
        evs::<InsuranceFundDepleted>(&logs).iter().map(|e| i128::from(e.badDebt)).sum();
    assert_eq!(bad_debt, -e_end, "every unit of it, in uint64 rows");
    assert_eq!(storage::load_account(&mut ctx, ALICE).unwrap().perp_wallet_balance, 0);
    assert!(!flagged(&mut ctx, ALICE));
}

// ── T4: a faulted cross candidate is skipped and its ACCOUNT quarantined ───────────────────────
//
// The vehicle (no `fault-inject`): a fee-charging maker on M1's book with the fee recipient unset.
// The episode writes first (the flag, `CrossLiquidationStarted`, the funding settle) and its IOC
// then reaches that maker, whose fee credit refuses: a fault after writes, rolled back by the
// candidate's own checkpoint. With the admin unset no tick is accepted, so the mark is a fixture
// and the sweep runs through `drainDeferredWork` (its bit set as a fixture too).

const FEE_FAULT: &str = "placeOrder: fee recipient not initialised";

/// ALICE CROSSED long 10 on M1 at $100 ($300 wallet: `E = $100 < Σ MM` at $80); MAKER (maker fee
/// 0.1%) bids 10 @ $80; mark $80; the fee recipient unset; M1's deferred bit set. `flags` is
/// ALICE's `liq_flags` before the sweep (`1` = an episode already open).
fn faulted_cross_world(flags: u8) -> TestCtx {
    let mut ctx = make_ctx();
    long_10_on_m1(&mut ctx, usd(300));
    storage::save_user_fee_rates(
        &mut ctx,
        MAKER,
        crate::types::UserFeeRates { maker_fee_ppm: 1_000, taker_fee_ppm: 0 },
    )
    .unwrap();
    rest(&mut ctx, MAKER, M1, BUY, px(80), 10);
    set_mark(&mut ctx, M1, px(80));
    storage::mutate_account(&mut ctx, ALICE, |a| a.liq_flags = flags).unwrap();
    storage::save_admin(&mut ctx, Address::ZERO).unwrap();
    storage::save_deferred_work(&mut ctx, M1, true).unwrap();
    storage::flush_account_snapshots(&mut ctx).unwrap();
    let _ = JournalTr::take_logs(ctx.journal_mut());
    ctx
}

fn liq_flags(ctx: &mut TestCtx, user: Address) -> u8 {
    storage::load_account(ctx, user).unwrap().liq_flags
}

/// **E3.** The episode's IOC hits the fee-charging maker after the episode wrote: the attempt is
/// rolled back (no `CrossLiquidationStarted` survives), the ACCOUNT is quarantined (`liq_flags`
/// bit 1), `liquidate()` refuses it through any market, and the quarantine ends — silently — with
/// the account's last cross position. With an episode already open (bit 0) the flags read `0b11`,
/// and that last close ends the episode too, with `CrossLiquidationEnded`.
#[test]
fn a_cross_candidate_that_fails_after_writing_is_skipped_and_the_account_quarantined() {
    use crate::interface::IPerpDex::SweepItemSkipped;
    let _lock = crate::trading::tests::lock_tripwire_counter();
    let _allow = crate::sweep_skip::allow_sweep_skip();
    for pre in [0u8, crate::types::LIQ_FLAG_IN_LIQUIDATION] {
        let mut ctx = faulted_cross_world(pre);
        let before = world(&mut ctx);
        let (n0, _, _) = crate::sweep_skip::last_perp_sweep_skip();

        let logs = ok(&mut ctx, KEEPER, &drainDeferredWorkCall { marketId: M1 }.abi_encode());
        let s = evs::<SweepItemSkipped>(&logs);
        assert_eq!(s.len(), 1, "pre {pre}");
        assert_eq!(
            (s[0].user, s[0].marketId, s[0].kind, s[0].quarantined, s[0].reason.as_str()),
            (ALICE, M1, 1, true, FEE_FAULT),
            "pre {pre}"
        );
        assert!(evs::<CrossLiquidationStarted>(&logs).is_empty(), "pre {pre}: rolled back");
        assert!(evs::<Liquidation>(&logs).is_empty() && evs::<Trade>(&logs).is_empty());
        assert_eq!(liq_flags(&mut ctx, ALICE), pre | crate::types::LIQ_FLAG_QUARANTINED);
        assert_eq!(crate::sweep_skip::last_perp_sweep_skip(), (n0 + 1, 1, M1));
        // Nothing else moved: ALICE's position, MAKER's bid.
        let mut want = before.clone();
        let mut after = world(&mut ctx);
        // (ALICE's account line carries the flag byte; compare it apart.)
        want.remove(0);
        after.remove(0);
        assert_eq!(after, want, "pre {pre}: the attempt left a trace");

        // Through ANY market: refused, write-clean.
        for m in MARKETS {
            rejects(
                &mut ctx,
                KEEPER,
                &liquidate(ALICE, m),
                crate::risk::LIQUIDATE_ACCOUNT_QUARANTINED_REJECT,
            );
        }
        // A later sweep passes the account over at no cost.
        storage::save_deferred_work(&mut ctx, M1, true).unwrap();
        let logs = ok(&mut ctx, KEEPER, &drainDeferredWorkCall { marketId: M1 }.abi_encode());
        assert!(evs::<SweepItemSkipped>(&logs).is_empty());
        assert_eq!(crate::sweep_skip::last_perp_sweep_skip().0, n0 + 1);

        // ALICE closes her last cross position, reduce-only (the fee recipient restored).
        storage::save_admin(&mut ctx, ADMIN).unwrap();
        // Oracle-only price pushes (v44 V2b): the admin is this fixture's oracle too.
        storage::save_oracle(&mut ctx, ADMIN).unwrap();
        let logs = ok(&mut ctx, ALICE, &order_flags(M1, SELL, px(80), 10, IOC, RO));
        assert_eq!(pos(&mut ctx, ALICE, M1).amount, 0);
        assert_eq!(liq_flags(&mut ctx, ALICE), 0, "pre {pre}: both bits end with it");
        let ended = evs::<CrossLiquidationEnded>(&logs);
        assert_eq!(ended.len(), (pre != 0) as usize, "pre {pre}: the quarantine ends silently");
    }
}

/// **E8.** A FLAGGED account whose ISOLATED position in M2 is quarantined: a keeper's
/// `liquidate(ALICE, M2)` is not refused for that position — the account's episode resumes
/// through that market (here it has recovered, so the call ends it). The quarantined isolated
/// position is left alone.
#[test]
fn a_flagged_account_with_a_quarantined_isolated_position_resumes_its_episode_through_that_market()
{
    let mut ctx = make_ctx();
    set_type(&mut ctx, ALICE, M2, ISOLATED);
    trade(&mut ctx, M2, ALICE, CAROL, BUY, px(100), 1);
    long_10_on_m1(&mut ctx, usd(300));
    storage::quarantine_position(&mut ctx, ALICE, M2).unwrap();
    storage::mutate_account(&mut ctx, ALICE, |a| a.liq_flags = crate::types::LIQ_FLAG_IN_LIQUIDATION)
        .unwrap();
    let m2_before = pos(&mut ctx, ALICE, M2);
    let _ = JournalTr::take_logs(ctx.journal_mut());

    let logs = ok(&mut ctx, KEEPER, &liquidate(ALICE, M2));
    let ended = evs::<CrossLiquidationEnded>(&logs);
    assert_eq!((ended.len(), ended[0].user), (1, ALICE), "the episode ran and ended (recovered)");
    assert!(!flagged(&mut ctx, ALICE));
    assert_eq!(pos(&mut ctx, ALICE, M2), m2_before, "the quarantined position is untouched");
    assert!(m2_before.liq_quarantined);
    // Unflagged now, the same call is the isolated route again: the quarantine refuses it.
    rejects(
        &mut ctx,
        KEEPER,
        &liquidate(ALICE, M2),
        crate::risk::LIQUIDATE_POSITION_QUARANTINED_REJECT,
    );
}

/// **F (cross).** A CROSSED holder whose ACCOUNT is quarantined is not an ADL counterparty: ALICE's
/// cross long is ADL'd (empty book) against BOB (ISOLATED) and CAROL (CROSSED) — with CAROL's
/// account quarantined, against BOB alone, and CAROL's position is left as it was.
#[test]
fn adl_passes_over_a_quarantined_cross_holder() {
    let run = |quarantine: bool| {
        let mut ctx = make_ctx();
        set_type(&mut ctx, CAROL, M1, CROSSED);
        trade(&mut ctx, M1, ALICE, BOB, BUY, px(100), 5);
        trade(&mut ctx, M1, ALICE, CAROL, BUY, px(100), 5);
        set_wallet(&mut ctx, ALICE, usd(300));
        if quarantine {
            storage::mutate_account(&mut ctx, CAROL, |a| {
                a.liq_flags |= crate::types::LIQ_FLAG_QUARANTINED
            })
            .unwrap();
        }
        let carol = pos(&mut ctx, CAROL, M1);
        let logs = tick(&mut ctx, M1, px(80));
        let mut winners: Vec<Address> = adls(&logs).iter().map(|a| a.1).collect();
        winners.sort();
        (winners, carol, pos(&mut ctx, CAROL, M1))
    };
    let (winners, _, _) = run(false);
    assert_eq!(winners, vec![BOB, CAROL], "the premise: both are counterparties");
    let (winners, before, after) = run(true);
    assert_eq!(winners, vec![BOB], "the quarantined account is passed over");
    assert_eq!(after, before);
}

// ── T4 amendment A1: a quarantine restricts trading to reduce-only ──────────────────────────────

const OPEN_REFUSED: &str = crate::trading::IN_LIQUIDATION_REJECT;

/// **A1, cross.** A quarantined ACCOUNT (`liq_flags` bit 1) can neither open nor increase any
/// position — through any market, as `-2023` — nor switch a margin type, and its resting orders
/// that could open are cancelled when the book reaches them; it can reduce and close. Closing its
/// last cross position ends the quarantine, and trading is free again.
#[test]
fn a_quarantined_cross_account_trades_reduce_only_until_its_last_cross_position_closes() {
    let mut ctx = make_ctx();
    long_10_on_m1(&mut ctx, usd(10_000));
    // Resting before the quarantine: a bid that could open more.
    rest(&mut ctx, ALICE, M1, BUY, px(95), 1);
    storage::mutate_account(&mut ctx, ALICE, |a| a.liq_flags |= crate::types::LIQ_FLAG_QUARANTINED)
        .unwrap();
    let _ = JournalTr::take_logs(ctx.journal_mut());

    rejects(&mut ctx, ALICE, &order(M1, BUY, px(100), 1, GTC), OPEN_REFUSED);
    rejects(&mut ctx, ALICE, &order(M2, BUY, px(100), 1, GTC), OPEN_REFUSED);
    rejects(&mut ctx, ALICE, &order(M1, SELL, px(200), 1, GTC), OPEN_REFUSED);
    rejects(
        &mut ctx,
        ALICE,
        &setMarginTypeCall { marketId: M3, marginType: ISOLATED }.abi_encode(),
        "setMarginType: -2023 User in liquidation mode now.",
    );
    // The frozen bid is cancelled at first touch, not filled.
    let logs = ok(&mut ctx, BOB, &order(M1, SELL, px(95), 1, IOC));
    assert!(evs::<Trade>(&logs).is_empty(), "a quarantined account's opening bid filled");
    let c = evs::<OrderCancelled>(&logs);
    assert_eq!((c.len(), c[0].user, c[0].reason), (1, ALICE, CANCEL_LIQUIDATION));

    // Reduce, then close, reduce-only.
    rest(&mut ctx, MAKER, M1, BUY, px(100), 10);
    ok(&mut ctx, ALICE, &order_flags(M1, SELL, px(100), 4, IOC, RO));
    assert_eq!(pos(&mut ctx, ALICE, M1).amount, 6);
    assert_eq!(liq_flags(&mut ctx, ALICE), crate::types::LIQ_FLAG_QUARANTINED, "still held");
    let logs = ok(&mut ctx, ALICE, &order_flags(M1, SELL, px(100), 6, IOC, RO));
    assert_eq!(pos(&mut ctx, ALICE, M1).amount, 0);
    assert_eq!(liq_flags(&mut ctx, ALICE), 0, "the last cross close ends the quarantine");
    assert!(evs::<CrossLiquidationEnded>(&logs).is_empty(), "silently");
    // Free again.
    rest(&mut ctx, ALICE, M2, BUY, px(90), 1);
}

/// **A1, isolated.** A quarantined ISOLATED position can only be reduced or closed: an order in its
/// market that is not reduce-only is refused whether it would fill (the fills gate) or rest (the
/// rest gate) — even one on the closing side; its resting orders that could open are cancelled
/// when the book reaches them, while its reduce-only ones fill; a full close removes the flag. The
/// account itself is not restricted elsewhere.
#[test]
fn a_quarantined_isolated_position_can_only_be_reduced_or_closed() {
    let mut ctx = make_ctx();
    set_type(&mut ctx, ALICE, M2, ISOLATED);
    trade(&mut ctx, M2, ALICE, CAROL, BUY, px(100), 10);
    // Resting before the quarantine: a plain ask and a reduce-only one.
    rest(&mut ctx, ALICE, M2, SELL, px(105), 1);
    rest_flags(&mut ctx, ALICE, M2, SELL, px(106), 1, RO);
    storage::quarantine_position(&mut ctx, ALICE, M2).unwrap();
    let _ = JournalTr::take_logs(ctx.journal_mut());

    // Would fill: refused at the fills gate.
    rest(&mut ctx, MAKER, M2, SELL, px(101), 1);
    rejects(&mut ctx, ALICE, &order(M2, BUY, px(101), 1, IOC), OPEN_REFUSED);
    // Would rest: refused at the rest gate — even on the closing side.
    rejects(&mut ctx, ALICE, &order(M2, BUY, px(90), 1, GTC), OPEN_REFUSED);
    rejects(&mut ctx, ALICE, &order(M2, SELL, px(150), 1, GTC), OPEN_REFUSED);
    // Elsewhere ALICE trades freely (her account carries no flag).
    rest(&mut ctx, ALICE, M3, BUY, px(90), 1);

    // BOB lifts the ask side up to $106 (MAKER's, then both of ALICE's): ALICE's plain ask is
    // cancelled, her reduce-only one fills.
    let logs = ok(&mut ctx, BOB, &order(M2, BUY, px(106), 3, IOC));
    let t: Vec<(Address, u64)> = evs::<Trade>(&logs).iter().map(|t| (t.maker, t.price)).collect();
    assert_eq!(t, vec![(MAKER, px(101)), (ALICE, px(106))], "only ALICE's reduce-only ask filled");
    let c = evs::<OrderCancelled>(&logs);
    assert_eq!((c.len(), c[0].user, c[0].reason), (1, ALICE, CANCEL_LIQUIDATION));
    assert_eq!(pos(&mut ctx, ALICE, M2).amount, 9);
    assert!(pos(&mut ctx, ALICE, M2).liq_quarantined);

    // Reduce, then close, reduce-only: the flag goes with the position.
    rest(&mut ctx, MAKER, M2, BUY, px(100), 9);
    ok(&mut ctx, ALICE, &order_flags(M2, SELL, px(100), 4, IOC, RO));
    assert_eq!((pos(&mut ctx, ALICE, M2).amount, pos(&mut ctx, ALICE, M2).liq_quarantined), (5, true));
    ok(&mut ctx, ALICE, &order_flags(M2, SELL, px(100), 5, IOC, RO));
    let p = pos(&mut ctx, ALICE, M2);
    assert_eq!((p.amount, p.liq_quarantined), (0, false), "a full close removes the flag");
    // Free again in M2.
    rest(&mut ctx, ALICE, M2, BUY, px(90), 1);
}

/// v46 E: the liquidation quarantine's view and the admin's re-arm, on this suite's fixture and
/// its fault vehicle (`docs/perpdex-v46-spec.md` §7.2 E).
mod rearm_spec;

/// v46 C: the stale-price guard and isolated liquidation outside a push, with F's rows they
/// produce, on this suite's three-market fixture (`docs/perpdex-v46-spec.md` §7.2 C, F).
mod stale_price_spec;

/// v47, the batch price update (`docs/perpdex-v47-batch-price-spec.md`).
mod price_batch;
