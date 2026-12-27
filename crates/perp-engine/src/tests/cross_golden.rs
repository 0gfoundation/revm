//! **The CROSS golden scenario** — the commitment pin and business snapshot of cross margin as it
//! ships (cross P3, R8), beside `trading::tests::golden`, which pins ISOLATED margin.
//!
//! One block, driven only through the call entry point (`run_perp_dex_call`) from a fresh chain:
//! roles, three markets set up by `addMarket`, real deposits, real orders, oracle ticks at a block
//! clock that moves. Nobody calls `setMarginType` except to go ISOLATED, so every other position
//! is CROSSED by the default. What it reaches, each asserted as it happens:
//!
//! * MIXED accounts: ALICE is CROSSED on M1 and ISOLATED on M2; BOB is ISOLATED everywhere; DAVE,
//!   ERIN and MAKER are CROSSED everywhere.
//! * a FUNDING EPOCH on M1 (the cross long pays into the isolated short's silo), settled into the
//!   cross wallet by the liquidation that touches the position next;
//! * a PARTIAL cross liquidation (Q6): M1 crashes, ALICE's account falls below cross maintenance,
//!   the episode cancels every order she has — her ISOLATED market's included (Q2) — sends a
//!   limit IOC at her bankruptcy price, the book takes part of it, and she is back at maintenance:
//!   the rest stays hers, the flag ends, and the clearance fee is the testnet 5000 bps of what the
//!   close left, capped at half the headroom above maintenance (O17, Q33 / Q34);
//! * an ADL (R5): M3 spikes, DAVE's account is BANKRUPT, the book has nothing for his IOC, and the
//!   short is ADL-ed against the winner that ranks first — BOB's isolated long in profit, ahead of
//!   ERIN's cross long at a LOSS (`uPnL · E / N²`);
//! * a STALE market (Q10): DAVE's other cross leg is on M2, whose oracle never published, so the
//!   episode skips it and the flag stays set — and, a leg being unpriced, no deficit sets the ADL
//!   price (P3 review): M3 goes at the MARK, BOB neutral, the whole deficit waits on DAVE's wallet;
//! * the flag ENDED by a reduce-only close: DAVE closes the M2 leg himself, the only kind of order
//!   a flagged account may place (Q11), and the end of that call ends the episode;
//! * a NEGATIVE-wallet clearance (Q8, R4): that close was DAVE's last position and left his wallet
//!   with his whole deficit, so the insurance fund pays it and the wallet ends at 0;
//! * the freeze round's configuration (v43): every market's default fee rates, which price every
//!   fill of an account without rates of its own (D1); a separate fee recipient credited with
//!   every fee, the liquidation's included (D5); the withdrawal limit on the NET outflow admitting
//!   two withdrawals the hour's deposits offset and refusing one larger than the limit (D2); the
//!   open interest of every market (D3).
//!
//! Re-pin procedure, as for the isolated golden: run `cross_golden_scenario`, copy the printed
//! `cross golden commitment =` value. A re-pin is legitimate only when [`CrossSnapshot`] still
//! matches, or the business change that moved it is the intended one and is written down here.
//!
//! Business changes since the first pin:
//! * P3 review — a stale leg sets no ADL price: DAVE's M3 short, ADL-ed while his M2 leg is stale,
//!   now fills at the MARK ($180, was his MM-share bankruptcy price $173.57). BOB's wallet
//!   +$64.30 (`accounts[1]`, $4,735.50 → $4,799.80); DAVE's cleared deficit $35.70 → $100.00, so
//!   the insurance fund −$64.30 (`insurance_fund`, $967.80 → $903.50).
//! * The vault round (O17, Q36, vault spec §13.4 "全仓 golden"): the clearance fee is the testnet
//!   5000 bps of the value left after the close (all three markets). ALICE's IOC phase leaves
//!   `E = $99.40` against `Σ MM = $70`: its share would be `⌊$99.40 × 46.67/116.67 × ½⌋ =
//!   19_879_999`, capped at half the $29.40 headroom — $14.70 (was 1.25% of the $280 closed,
//!   $3.50). ALICE's wallet $275.90 → $264.70 and `E` $95.90 → $84.70 (`accounts[0]`); the fund
//!   $903.50 → $914.70 (`insurance_fund`, now `int128`-typed: it may go negative, O15).
//! * The freeze round (`docs/perpdex-freeze-round-spec.md` Q37), all set in Phase 0. (1) Every
//!   market's default rates are 100 / 400 ppm (D1), which DAVE, ERIN and MAKER — no rates of their
//!   own — now pay (they traded free); ALICE and BOB keep their own 200 / 500, so their values do
//!   not move. DAVE pays $0.40 of taker fee on each of his three fills: his account in Phase 7 is
//!   `E` −$100.80 (was −$100.00) and in Phase 8 −$101.20 (was −$100.00), so the cleared deficit
//!   and the fund's delta are −$101.20 and `insurance_fund` $914.70 → $913.50. ERIN pays $0.02 +
//!   $0.456 (`accounts[3]`: W $1,000 → $999.524, E $940 → $939.524, A and X $380 → $379.524).
//!   MAKER pays $0.10 + $0.114 + $0.028 + $0.10 (`accounts[4]`: W $100,000 → $99,999.658 and E,
//!   A, X each $0.342 lower). `market_fee_totals` $0.70 / $0.10 / $0.20 → $0.728 / $1.12 /
//!   $1.17. (2) Every fee goes to a separate recipient, FEE_SINK (D5): `admin_wallet` $1,001.00 →
//!   $1,000.00 (only its fund deposit left it), and the new `fee_sink_wallet` holds the $3.018 of
//!   fees. (3) A $150 withdrawal limit (D2) on the NET outflow (spec §10 H1, decided
//!   2026-12-09): ALICE withdraws $100 of her spot twice (no field pins it) — the hour's $109,700
//!   of deposits offset both, where the gross reading refused the second — and a single $151 is
//!   refused (no withdrawal passes the limit). New fields `open_interest`, `fee_sink_wallet`,
//!   `withdrawal_limit`. Positions, marks and funding are unchanged, and so is who is liquidated
//!   or ADL-ed, by how much and at what price.
use alloy_sol_types::{SolCall, SolError, SolEvent};
use context::{BlockEnv, CfgEnv, Context, ContextTr, Journal, JournalTr, TxEnv};
use database::InMemoryDB;
use primitives::{address, b256, hardfork::SpecId, Address, FixedBytes, Log, B256, U256};

use crate::interface::IPerpDex::{
    addMarketCall, depositInsuranceFundCall, getAccountCall, getFundingStateCall,
    getInsuranceFundCall, getMarkPriceCall, getMarketFeeTotalCall, getPositionCall,
    getVaultAddressCall, getOpenInterestCall, getWithdrawalLimitCall,
    getSymbolConfigCall, initAdminCall, initVaultCall, placeOrderCall, setLeverageCall,
    setMarginTypeCall, setFeeRecipientCall, setMarketFeeRatesCall, setWithdrawalLimitCall,
    setOracleAddressCall, setUserFeeRatesCall, transferToPerpCall, updateIndexPriceCall,
    AccountBalanceChanged, Adl, CrossLiquidationEnded, CrossLiquidationStarted, FundingSettled,
    InsuranceFundChanged, Liquidation, OrderCancelled, Trade,
};
use crate::{
    run_perp_dex_call, storage,
    tests::test_vault::{
        deploy_test_vault_code, vault_deposit_input, vault_withdraw_input, TEST_VAULT,
    },
    PERP_DEX_ADDRESS,
};

type TestCtx = Context<BlockEnv, TxEnv, CfgEnv, InMemoryDB, Journal<InMemoryDB>, ()>;

const ADMIN: Address = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
const ORACLE: Address = address!("0000000000000000000000000000000000000c1e");
const ALICE: Address = address!("1111111111111111111111111111111111111111");
const BOB: Address = address!("2222222222222222222222222222222222222222");
const DAVE: Address = address!("4444444444444444444444444444444444444444");
const ERIN: Address = address!("5555555555555555555555555555555555555555");
const MAKER: Address = address!("7777777777777777777777777777777777777777");
const TRADERS: [Address; 5] = [ALICE, BOB, DAVE, ERIN, MAKER];
/// The separate fee recipient (freeze round, D5), set in Phase 0: every trading fee of the
/// scenario is credited here, none to the admin.
const FEE_SINK: Address = address!("fee0000000000000000000000000000000000005");
/// Every market's default rates (freeze round, D1), ppm — deliberately NOT ALICE's and BOB's own
/// 200 / 500, so a fill priced by the market's fallback (DAVE, ERIN, MAKER) is told apart from one
/// priced by an account's own rates.
const MARKET_MAKER_PPM: u64 = 100;
const MARKET_TAKER_PPM: u64 = 400;
/// The global withdrawal limit (freeze round, D2), set in Phase 0: $150 within any 24 hours.
const WITHDRAWAL_LIMIT: u128 = 150_000_000;

/// Three markets on one grid: base 0 decimals, price 2 decimals, so one contract at `P` cents is
/// worth `P · 10^4` quote units. Default tier table (one bracket at 3x: `MM = |N| / 6`), a 15 s
/// price interval (a mark older than 45 s is stale), Binance's 1.25% liquidation fee, the band off.
/// M1 alone runs funding (hourly, at the interest-rate clamp).
const M1: u64 = 1;
const M2: u64 = 2;
const M3: u64 = 3;
const MARKETS: [u64; 3] = [M1, M2, M3];
const USD: u64 = 1_000_000;

const BUY: u8 = 0;
const SELL: u8 = 1;
const LIMIT: u8 = 0;
const GTC: u8 = 0;
const IOC: u8 = 1;
const REDUCE_ONLY: u8 = 1;
const CROSSED: u8 = 0;
const ISOLATED: u8 = 1;
/// `OrderCancelled.reason` 3 = Liquidation; `AccountBalanceChanged.reason` 7 = INSURANCE_CLEAR.
const CANCEL_LIQUIDATION: u8 = 3;
const INSURANCE_CLEAR: u8 = 7;

const fn px(dollars: u64) -> u64 {
    dollars * 100
}

/// Pinned final commitment-slot value of [`run_cross_golden_scenario`].
///
/// Re-pinned within 39 for P4 (the cross-leg summary): an account holding a position CROSSED in
/// force now has a per-user "xleg" blob (`types::CrossLegs` — one entry per such position,
/// maintained by `save_position`), written in every block that moves one of its cross positions.
/// A WRITE-SET change only — new keys, no other key's bytes move — and `CrossSnapshot` UNCHANGED.
/// VERIFIED: with the "xleg" keys kept out of the block delta the scenario reproduced the previous
/// pin 0x9c7be213a8addb7411d483e0ab00a49f8e61d90ac205f7be905fdcbfa2d44132 (39, P3 review: a stale
/// leg sets no ADL price).
///
/// Re-pinned within 39 for the P4 review (finding 5): the "xleg" blob's codec is now one msgpack
/// `bin` of packed varint entries instead of a positional msgpack array (`types::CrossLegs`), so
/// every "xleg" value's bytes change and nothing else does — VERIFIED: with the "xleg" keys kept
/// out of the block delta the scenario still reproduces 0x9c7be213…4132. `CrossSnapshot`
/// UNCHANGED. Previous pin 0x3c401b0086975d55a76f24c4bdea8fb637fb5114c93b7ff9cc1a56bedb5173b9.
///
/// RE-PIN for T1 (overflow never halts) + `BLOCK_COMMITMENT_VERSION` 39→40: the perp wallet, `Σ
/// pos.margin` and the lifetime realized PnL are `i128`, the fee total and the insurance fund
/// `u128`, all encoded compactly (a plain msgpack int while the value fits 64 bits). No value this
/// scenario writes leaves 64 bits, so its write set is byte-identical — VERIFIED: at 39 the whole
/// series (umi 4728248d..ae934895) reproduced the previous pin. Only the version byte moves it.
/// `CrossSnapshot` UNCHANGED. Previous pin
/// 0x60470df0b8c7f002d65d94138759b0bba11c791b1446a49ab64e8e2714504b3f (39, P4 review).
///
/// RE-PIN for the emergency stop + `BLOCK_COMMITMENT_VERSION` 40→41
/// (`docs/perpdex-emergency-stop-spec.md`): `Market`'s `active: bool` is replaced, at the same
/// position, by `status: u8` (a fixint 0 where `true` was), so every market blob moves; the
/// scenario flips no switch, so neither new global key ("gsts", "gard") is written and no gate or
/// freeze rule fires. VERIFIED: with `status` serialized as the old bool and the version byte at
/// 40, the scenario reproduced the previous pin exactly. `CrossSnapshot` UNCHANGED. Previous pin
/// 0xa2f30baea593d32ea366830b62f3ece182451573a66cd6a963b0e5c1124e88eb (40, T1).
///
/// RE-PIN for the custody-vault round + `BLOCK_COMMITMENT_VERSION` 41→42
/// (`docs/perpdex-vault-custody-spec.md` v0.4). A CHAIN change on purpose, measured at 41 along
/// the way (not pins): the scenario sets the vault (`initVault`, the `valt` key) and funds through
/// `vaultDeposit` in place of the ERC-20 pre-seed + `deposit` —
/// `0xd614ed0c8abc43903ce4d8511ca9149a5e97242f7ccdc6cd7cd9bb99183181cd`; then the O17 clearance
/// fee at the testnet 5000 bps on all three markets (`CrossSnapshot`'s ALICE and
/// `insurance_fund` move as documented above: her Phase-6 fee 3_500_000 → 14_700_000, spec §13.4)
/// and the signed fund — `0xf95a394ad7d3c77fbfa02405a80bc63f32c3a698ea4c55614880a5cbd3963cc5`.
/// (The two-step admin does not move it: this scenario hands nothing over.) VERIFIED: the final
/// tree at 41 reproduced that value exactly; only the version byte moves it to this pin. Prior
/// value 0x5c46e8419731558d77153649e600a44f1e78b7e2fcc43d7a7a7c1159c0a68693 (41, emergency stop).
///
/// RE-PIN for the freeze round + `BLOCK_COMMITMENT_VERSION` 42→43
/// (`docs/perpdex-freeze-round-spec.md` v0.2). A CHAIN change on purpose, measured at 42 along the
/// way (not pins): the round's engine with the scenario unchanged (the market blobs' two rate
/// fields at 0 / 0; `mhot`'s open interest, now written by the liquidations' legs and the ADL fill
/// too) — `0x4ca52e22f9a605db313c40d6f054424d96fdced00267232f894cc6bcccc3058d`; then Phase 0's new
/// configuration (Q37: market rates 100 / 400, FEE_SINK, a $150 limit with one admitted and one
/// refused withdrawal; the business changes are listed in this file's header) —
/// `0x0a0ce3bbfd75b5562a166cfb8261f7c80531960e3549fda589abebc3cc955fd7`. VERIFIED: the final tree
/// at 42 reproduced that value exactly; only the version byte moves it to this pin. Prior value
/// 0x3855ae90933be6677c4a38f1308fbfd4deabea37bc457d92c7b6e2afa0e95205 (42, custody vault).
///
/// RE-PIN within 43 for the withdrawal limit on the NET OUTFLOW (freeze-round spec §10 H1, owner
/// decision 2026-12-09 「改成净流出吧」), in two steps measured along the way (not pins):
///   1. the engine change with Phase 0's refusal made a single $151 (the gross reading refused a
///      second $100, which the net reading admits; a refusal writes nothing): every `vaultDeposit`
///      now records itself in `wdlm` and a bucket is `[hour, withdrawn, deposited]`, so the one
///      `wdlm` value moves to `[$150, [[0, $100, $109,700]]]` —
///      `0xfad6f878dd80327942e09fbbf3989e3261ada73e738c5223bbff2fc8d601a94a`. VERIFIED: with that
///      value swapped back to the gross reading's encoding the delta reproduced the previous pin
///      exactly;
///   2. ALICE's second $100 withdrawal, now admitted (her spot and `wdlm` move; the header lists
///      the business change) — this pin.
///
/// `CrossSnapshot`: only `withdrawal_limit` moves (`usedInWindow` $100 → 0, `remaining` $50 →
/// $150). Prior value 0x15d919aaa80f13289b1423268aba039d11b3e9c135fc8d8233a6a0bf0f099435 (43,
/// gross reading).
///
/// RE-PIN within 43 for the net-outflow review (spec §6.4, Q18; 2026-12-09): the window's oldest
/// hour now counts from its low — a bucket is `[hour, withdrawn, deposited, peak]`, 26 of them —
/// and a pending vault change leaves deposits unrecorded. The scenario is unchanged and has no
/// pending change at any deposit or withdrawal, so the one `wdlm` value moves to
/// `[$150, [[0, $200, $109,700, 0]]]` and nothing else does. VERIFIED: with the bucket encoded in
/// the three-field form and the 25-bucket rule, the tree reproduces the previous pin exactly.
/// `CrossSnapshot` UNCHANGED. Prior value
/// 0xfaa07af898a5c8791e129cc5a283d2fe0b4fe280b7fa1cbe49c45221aa660d78 (43, net outflow, 25
/// buckets).
///
/// RE-PIN for `BLOCK_COMMITMENT_VERSION` 43→44 (the v44 round, `docs/perpdex-v44-spec.md` v0.3),
/// landed FIRST, on the v43 engine with the scenario unchanged: only the version byte moves it.
/// `CrossSnapshot` UNCHANGED. The round's items re-pin within 44 in their own commits. Prior
/// value 0x0e9b8cee8207f3e5e345664d33735cbfbf6b01494d0f7e6f1d240ec1d2c60c6a (43, net outflow).
///
/// RE-PIN within 44 for V2a (the `priceBandBps` range, spec Q6, §4): the three markets' band moves
/// from the disabled 1_000_000 to `MAX_PRICE_BAND_BPS` = 5_000 (±50%), and Phase 4's M3 scene is
/// rewritten to stay inside it — test inputs, not business. ERIN's IOC buy 6 @ $190 was 90% above
/// M3's $100 mark; it now follows one more M3 tick, at $128 and t = 915 (mark $128, band [$64,
/// $192]), so her long exists at the same price. The tick writes M3's index state and mark, and
/// the band literal changes every `mkt` blob. The mark at t = 1_800 is still $100 (the window
/// basis −$28 is clamped to −$3 by V1), and every later mark, position, wallet, fee and open
/// interest is unchanged: `CrossSnapshot` UNCHANGED (VERIFIED). Prior value
/// 0x64526d5d7d5e706b7a890641f9324d444b48e11fb463d35de7af2dd0a6d63eee (44, the version byte
/// alone).
///
/// RE-PIN within 44 for V4's layout (the minimum order notional, spec Q24, §4): `Market` gains
/// `mn`, appended LAST, so each of the three `mkt` blobs grows by one byte (`addMarket` still
/// writes 0 at this commit; the check and the 10 USDC default come in the next). Nothing else
/// moves. `CrossSnapshot` UNCHANGED (VERIFIED). Prior value
/// 0xea251b0029325d534b4c59fb06b28b4b0227883f1d5a92b8436f270ecaf872d9 (44, V2a).
///
/// RE-PIN within 44 for V4 (the minimum order notional, spec Q24–Q32, §4): `addMarket` stores the
/// 10 USDC default in each of the three `mkt` blobs (`mn` 0 → 10_000_000). The scenario keeps it:
/// its smallest non-reduce-only order is ALICE's 1 @ $50 on M1 ($50), so every placement runs the
/// check and passes; nothing else moves. `CrossSnapshot` UNCHANGED (VERIFIED). Prior value
/// 0x8b3405ada7b363d80a71e6a667bcbe1ce638a506d0bdeb391b6033a1b96e5395 (44, V4's layout).
///
/// RE-PIN within 44 for V5a's cancel-all write set (spec Q38, §4): the shared
/// `cancel_all_orders_for_market` behind the liquidations' and ADL's cancel step now writes only
/// what changes — a side's emptied entry list and its refreshed best only when that side had
/// entries, the zeroed side aggregates only when a book order was cancelled. ALICE's episode
/// cancels only bids on M1 and M2, so her empty sell lists and the unchanged best asks are no
/// longer written, and the cancel-all of BOB, the ADL counterparty on M3 in DAVE's episode (he holds
/// no order at the fill), now writes nothing at all. The business is untouched:
/// `CrossSnapshot` UNCHANGED (VERIFIED), events unchanged. Prior value
/// 0xd012595a2a68764ecf936ec0bc03fae524e3fd082d8a9ca711d8b4f83e2e860c (44, V4).
///
/// RE-PIN for `BLOCK_COMMITMENT_VERSION` 44→45 (the v45 flip-fee round,
/// `docs/perpdex-v45-flip-fee.md`), landed FIRST, on the v44 engine with the scenario unchanged:
/// only the version byte moves it. `CrossSnapshot` UNCHANGED. Prior value
/// 0x91a56bffa59a1718187f236605ff230ba65e65964d669f6331852435bb4fce7f (44, V5a).
///
/// RE-PIN within 45 for v46 C (the stale-price guard, `docs/perpdex-v46-spec.md` §4), before the
/// round's VERSION 46 bump. `Market` gains `mw` (the mark's window, appended LAST) in each of the
/// three `mkt` blobs, and the scenario is adjusted so the guard does not fire inside it: (a) M2,
/// never priced before, is ticked ONCE, at t = 900 at its $100 initial mark (funding off, no trade
/// yet: the mark it computes is that $100), so its leverage, its Phase-4 trades and ERIN's M3
/// order (she holds a CROSSED M2 leg) meet a fresh price; it never ticks again, so the 4_515 /
/// 4_530 episodes still skip DAVE's M2 leg as stale (Q10), as a never-priced M2's. That tick
/// writes M2's index state, history and mark. (b) MAKER's 4_545 bid, which closes his stale-market
/// M2 short of 10 exactly, carries the reduce-only flag: the fill, the fees and every position are
/// the same. (c) DAVE's plain IOC sell of 1 at 4_545 is a closing order (spec Q76): it passes both
/// stale checks and still meets `-2023`, unchanged. `CrossSnapshot` UNCHANGED (VERIFIED). Prior
/// value 0x9fb511754956a6588a521156c7547911247469010c3b4819885df390bc80c117 (45).
///
/// RE-PIN for `BLOCK_COMMITMENT_VERSION` 45→46 (the v46 round, `docs/perpdex-v46-spec.md` v0.7),
/// landed LAST, on the round's finished engine with the scenario unchanged: only the version byte
/// moves it. `CrossSnapshot` UNCHANGED. Prior value
/// 0x2f750558131163803ae901e9c79abf85897804f9f5fd54c8c5dc48bc2d3e14e0 (45, v46 C).
///
/// RE-PIN for `BLOCK_COMMITMENT_VERSION` 46→47 (the v47 round,
/// `docs/perpdex-v47-attached-tpsl-spec.md`), landed LAST, on the round's finished engine with the
/// scenario unchanged: only the version byte moves it (it holds no conditional order and no entry
/// with TP/SL). `CrossSnapshot` UNCHANGED. Prior value
/// 0xf4b3b33f5ecb16822b4be3630d30b92a7c572200ff50b46ebffba7bce1b2fa58 (46).
pub(crate) const CROSS_GOLDEN_COMMITMENT: B256 =
    b256!("0x7c01d49ea8432fbcf6a14efd5d4b1187f8b35374192cbf4b75521e6305e0393d");

/// The business end state, read back through the views (and the liquidation flag, which no view
/// reports, from the account record). Pins cross margin's semantics independently of the hash.
#[derive(Debug, PartialEq, Eq)]
struct CrossSnapshot {
    /// Per trader, per market M1 / M2 / M3: `(amount, vQuoteBalance, margin)` (`getPosition`).
    positions: [[(i64, i64, i64); 3]; 5],
    /// Per trader: `getAccount`'s `(totalCrossWalletBalance, crossMarginBalance,
    /// availableBalance, maxWithdrawAmount, totalCrossMaintMargin)`.
    accounts: [(i64, i64, i64, u64, u64); 5],
    /// Per trader: the liquidation flag (`liq_flags` bit 0).
    in_liquidation: [bool; 5],
    insurance_fund: i128,
    /// The admin's perp wallet — the trading-fee sink — after its insurance-fund deposit.
    admin_wallet: i64,
    marks: [u64; 3],
    market_fee_totals: [u64; 3],
    /// M1's `getFundingState`: `(fundingRate, nextFundingTime)`.
    m1_funding: (i64, u64),
    /// `getVaultAddress`: the vault the scenario's `initVault` set (Q1).
    vault: Address,
    /// Per market M1 / M2 / M3: `getOpenInterest` (Σ of every long, contracts; freeze round D3).
    open_interest: [u128; 3],
    /// FEE_SINK's perp wallet: every trading fee of the scenario (freeze round D5).
    fee_sink_wallet: i64,
    /// `getWithdrawalLimit`: `(limit, usedInWindow, remaining)` (freeze round D2).
    withdrawal_limit: (u128, u128, u128),
}

fn expected_snapshot() -> CrossSnapshot {
    const D: i64 = USD as i64;
    CrossSnapshot {
        positions: [
            // ALICE: 6 of her CROSSED M1 long left by the partial liquidation (no silo); her
            // ISOLATED M2 short untouched, its $200 silo less the $0.10 taker fee.
            [(6, -600 * D, 0), (-2, 200 * D, 199_900_000), (0, 0, 0)],
            // BOB: his ISOLATED M1 short (silo $1,000 less a $0.20 maker fee; his $0.10 of M1
            // funding is still pending); his M3 long ADL-ed away.
            [(-10, 1_000 * D, 999_800_000), (0, 0, 0), (0, 0, 0)],
            // DAVE: flat everywhere — M3 by ADL, M2 by his own reduce-only close.
            [(0, 0, 0); 3],
            // ERIN: CROSSED longs, no silos; M3's at a loss was NOT ADL-ed (it ranked last).
            [(0, 0, 0), (2, -200 * D, 0), (6, -1_140 * D, 0)],
            // MAKER: the 4 it bought from ALICE's liquidation, flat on M2, short 6 on M3.
            [(4, -280 * D, 0), (0, 0, 0), (-6, 1_140 * D, 0)],
        ],
        accounts: [
            // ALICE: W = $399.50 − $0.10 funding − $120 realized − $14.70 fee = $264.70;
            // E = W − $180 = $84.70; A = E − PIM $140 = −$55.30; X = 0; Σ MM = $70.
            (264_700_000, 84_700_000, -55_300_000, 0, 70 * USD),
            // BOB, isolated only: W = $5,000 − $2,000 silos + $999.80 + $800 from the ADL (his
            // $400 silo and the $400 gain at the $180 mark).
            (4_799_800_000, 4_799_800_000, 4_799_800_000, 4_799_800_000, 0),
            // DAVE: the −$101.20 cleared to exactly 0.
            (0, 0, 0, 0, 0),
            // ERIN: W = $1,000 − her fees at the market's rates: $0.02 maker (M2, 2 @ $100 at
            // 100 ppm) + $0.456 taker (M3, 6 @ $190 at 400 ppm) = $999.524; E = W − $60 (M3 at
            // $180 vs $190); A = E − PIM ($200 + $360); X = A; Σ MM = $33.33 + $180.
            (999_524_000, 939_524_000, 379_524_000, 379_524_000, 213_333_333),
            // MAKER: W = $100,000 − his maker fees at the market's 100 ppm: $0.10 (M2 to DAVE) +
            // $0.114 (M3 to ERIN) + $0.028 (M1, ALICE's liquidation) + $0.10 (M2, DAVE's close)
            // = $99,999.658; E = W + $60 (M3); A = E − PIM ($280 + $1,080).
            (99_999_658_000, 100_059_658_000, 98_699_658_000, 98_699_658_000, 226_666_666),
        ],
        in_liquidation: [false; 5],
        // $1,000 deposited + ALICE's $14.70 clearance fee − DAVE's $101.20 clearance.
        insurance_fund: 913_500_000,
        // $2,000 − the $1,000 fund deposit: the trading fees go to FEE_SINK now.
        admin_wallet: 1_000_000_000,
        // M2's is `addMarket`'s initial mark: its oracle never published.
        marks: [px(70), px(100), px(180)],
        // M1: ALICE $0.50 + BOB $0.20 + MAKER $0.028; M2: DAVE $0.40 + $0.40, MAKER $0.10 +
        // $0.10, ALICE $0.10, ERIN $0.02; M3: DAVE $0.40, BOB $0.20, ERIN $0.456, MAKER $0.114.
        market_fee_totals: [728_000, 1_120_000, 1_170_000],
        // The interest-rate clamp; the epoch that started at t = 900 rolled over at 4500.
        m1_funding: (100, 8_100),
        vault: TEST_VAULT,
        // M1: ALICE's 6 + MAKER's 4 against BOB's short 10; M2: ERIN's 2 against ALICE's short;
        // M3: ERIN's 6 against MAKER's short.
        open_interest: [10, 2, 6],
        // Every fee of the scenario, `Σ market_fee_totals`: $3.018.
        fee_sink_wallet: 3_018_000,
        // ALICE's $200 at t = 900 (hour 0), offset by the $109,700 deposited in the same hour
        // (spec §10 H1): a NET outflow of 0, both still inside the window at t = 4545.
        withdrawal_limit: (WITHDRAWAL_LIMIT, 0, WITHDRAWAL_LIMIT),
    }
}

// ── Plumbing ───────────────────────────────────────────────────────────────────────────────

/// A fresh chain with the test custody vault deployed (contract code at `TEST_VAULT`, so the
/// scenario's `initVault` passes). The vault holds the tokens off-engine; nothing is seeded.
fn fresh_chain() -> TestCtx {
    let mut ctx: TestCtx = Context::new(InMemoryDB::default(), SpecId::CANCUN);
    deploy_test_vault_code(&mut ctx);
    for a in [PERP_DEX_ADDRESS, ADMIN, ORACLE, FEE_SINK].into_iter().chain(TRADERS) {
        JournalTr::load_account(ctx.journal_mut(), a).unwrap();
    }
    ctx
}

fn at(ctx: &mut TestCtx, t: u64) {
    ctx.block.timestamp = U256::from(t);
}

/// A call that must succeed; returns its logs.
#[track_caller]
fn run(ctx: &mut TestCtx, caller: Address, input: &[u8]) -> Vec<Log> {
    #[cfg(feature = "fault-inject")]
    crate::tests::fault_sweep::maybe_sweep(ctx, caller, input, 30_000_000);
    let out = run_perp_dex_call(input, 30_000_000, caller, U256::ZERO, false, ctx)
        .expect("a perp call must not hard-fail");
    assert!(
        !out.reverted,
        "call reverted: {:?}",
        alloy_sol_types::Revert::abi_decode(&out.bytes).map(|r| r.reason)
    );
    JournalTr::take_logs(ctx.journal_mut())
}

/// A call whose refusal is the point: it reverts with `expect` in its reason. Run under a
/// checkpoint rolled back afterwards, as the EVM frame of a reverted call is.
#[track_caller]
fn refused(ctx: &mut TestCtx, caller: Address, input: &[u8], expect: &str) {
    #[cfg(feature = "fault-inject")]
    crate::tests::fault_sweep::maybe_sweep(ctx, caller, input, 30_000_000);
    let cp = ctx.journal_mut().checkpoint();
    let out = run_perp_dex_call(input, 30_000_000, caller, U256::ZERO, false, ctx)
        .expect("a perp call must not hard-fail");
    assert!(out.reverted, "expected a refusal containing {expect:?}");
    let reason = alloy_sol_types::Revert::abi_decode(&out.bytes).unwrap().reason;
    assert!(reason.contains(expect), "{reason:?} does not contain {expect:?}");
    ctx.journal_mut().checkpoint_revert(cp);
}

fn view<C: SolCall>(ctx: &mut TestCtx, call: &C) -> C::Return {
    let out = run_perp_dex_call(&call.abi_encode(), 30_000_000, ADMIN, U256::ZERO, true, ctx)
        .expect("a view must not hard-fail");
    assert!(!out.reverted, "view reverted");
    C::abi_decode_returns(&out.bytes).unwrap()
}

fn order(market: u64, side: u8, price: u64, qty: u64, tif: u8, flags: u8) -> Vec<u8> {
    placeOrderCall {
        marketId: market,
        side,
        price,
        quantity: qty,
        orderType: LIMIT,
        tif,
        clientOrderId: FixedBytes::default(),
        flags,
    }
    .abi_encode()
}

#[track_caller]
fn tick(ctx: &mut TestCtx, market: u64, dollars: u64, t: u64) -> Vec<Log> {
    at(ctx, t);
    let input = updateIndexPriceCall { marketId: market, indexPrice: px(dollars), timestamp: t };
    run(ctx, ORACLE, &input.abi_encode())
}

fn evs<E: SolEvent>(logs: &[Log]) -> Vec<E> {
    logs.iter()
        .filter(|l| l.data.topics().first() == Some(&E::SIGNATURE_HASH))
        .map(|l| E::decode_raw_log(l.data.topics(), &l.data.data).unwrap())
        .collect()
}

fn flagged(ctx: &mut TestCtx, user: Address) -> bool {
    storage::load_account(ctx, user).unwrap().in_liquidation()
}

// ── The scenario ───────────────────────────────────────────────────────────────────────────

fn run_cross_golden_scenario() -> (B256, CrossSnapshot) {
    // No call of the scenario may rely on the undo backstop (every revert in it is write-clean);
    // the strict check in the shell enforces it per call, the counter for the whole run.
    let _tripwire = crate::trading::tests::lock_tripwire_counter();
    let (trips_before, _) = crate::call::last_perp_write_then_revert();
    let (skips_before, _, _) = crate::sweep_skip::last_perp_sweep_skip();
    let out = run_cross_golden_scenario_inner();
    let (trips_after, sel) = crate::call::last_perp_write_then_revert();
    assert_eq!(
        trips_after, trips_before,
        "the cross golden relied on the undo backstop (last selector {sel:#010x})"
    );
    // Nor may any oracle tick of it have skipped a system-loop item (T4).
    let (skips_after, kind, market) = crate::sweep_skip::last_perp_sweep_skip();
    assert_eq!(
        skips_after, skips_before,
        "the cross golden skipped a system-loop item (last kind {kind}, market {market})"
    );
    out
}

fn run_cross_golden_scenario_inner() -> (B256, CrossSnapshot) {
    // Pinned to the launch rules, whatever this binary's latest fork is.
    let _fork = crate::fork::testing::schedule(&[]);
    let mut ctx = fresh_chain();
    let ctx = &mut ctx;

    // Phase 0 (t = 900) — roles, the three markets, fee rates, the fee recipient, the withdrawal
    // limit.
    at(ctx, 900);
    run(ctx, ADMIN, &initAdminCall { admin: ADMIN }.abi_encode());
    // The custody vault (vault round): every deposit below is the vault's `vaultDeposit`.
    run(ctx, ADMIN, &initVaultCall { vault: TEST_VAULT }.abi_encode());
    run(ctx, ADMIN, &setOracleAddressCall { oracle: ORACLE }.abi_encode());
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
            // The testnet clearance fee: 50% of what a liquidation's close leaves (O17, Q36).
            liquidationFeeRateBps: 5_000,
            initialMarkPrice: px(100),
            // The widest band the ABI accepts (v44 V2a: ±50%). Every fill, resting best and
            // clamped liquidation price below lies inside it at the mark in force — ERIN's $190
            // M3 fill only because Phase 4 lifts M3's mark to $128 first.
            priceBandBps: crate::math::MAX_PRICE_BAND_BPS,
        };
        run(ctx, ADMIN, &add.abi_encode());
        // The market's default rates right after its `addMarket`, as the deployment does (spec
        // §5): a new market starts at 0 / 0 (Q4).
        let rates = setMarketFeeRatesCall {
            marketId: m,
            makerFeePpm: MARKET_MAKER_PPM,
            takerFeePpm: MARKET_TAKER_PPM,
        };
        run(ctx, ADMIN, &rates.abi_encode());
    }
    // ALICE's and BOB's own rates win, field by field, over the market's (F3); DAVE, ERIN and
    // MAKER have none, so they pay the market's 100 / 400.
    for user in [ALICE, BOB] {
        let rates = setUserFeeRatesCall { user, makerFeePpm: 200, takerFeePpm: 500 };
        run(ctx, ADMIN, &rates.abi_encode());
    }
    // Every fee goes to FEE_SINK, not to the admin (D5).
    run(ctx, ADMIN, &setFeeRecipientCall { recipient: FEE_SINK }.abi_encode());
    run(ctx, ADMIN, &setWithdrawalLimitCall { limit: WITHDRAWAL_LIMIT }.abi_encode());

    // Phase 1 — money in: the vault credits spot (`vaultDeposit`) → perp wallet; the admin seeds
    // the insurance fund.
    for (user, dollars) in
        [(ALICE, 600), (BOB, 5_000), (DAVE, 700), (ERIN, 1_000), (MAKER, 100_000), (ADMIN, 2_000)]
    {
        let spot = if user == ALICE { 1_000 } else { dollars };
        run(ctx, TEST_VAULT, &vault_deposit_input(user, spot * USD));
        run(ctx, user, &transferToPerpCall { amount: dollars * USD }.abi_encode());
    }
    run(ctx, ADMIN, &depositInsuranceFundCall { amount: 1_000 * USD }.abi_encode());
    // ALICE takes $100 of her $400 of spot back out, then $100 more: the $150 limit is on the NET
    // outflow (spec §10 H1), and the hour's $109,700 of deposits offset both. A single $151 is
    // refused by the limit — no withdrawal passes it, however much came in — not by her balance
    // ($200 left): nothing written.
    run(ctx, TEST_VAULT, &vault_withdraw_input(ALICE, 100 * USD));
    run(ctx, TEST_VAULT, &vault_withdraw_input(ALICE, 100 * USD));
    refused(
        ctx,
        TEST_VAULT,
        &vault_withdraw_input(ALICE, 151 * USD),
        "vaultWithdraw: exceeds the global 24h withdrawal limit, try again later",
    );

    // Phase 2 — the oracle's first ticks on M1 and M3 (M1's funding epoch starts here), and M2's
    // ONLY tick (v46 C, spec §4 (a)): at $100, its `addMarket` initial mark — funding is off on M2
    // and nothing has traded, so the mark it computes is that same $100. It makes M2's price fresh
    // (the stale-price guard) for its Phase 3–4 leverage and trades and for ERIN's M3 order at 915
    // (she holds a CROSSED M2 leg by then), and its oracle never publishes again: from 45 s on its
    // mark is stale for liquidation (Q10), as a never-priced M2's was, and from 75 s on for new
    // risk.
    tick(ctx, M1, 100, 900);
    tick(ctx, M3, 100, 900);
    tick(ctx, M2, 100, 900);

    // Phase 3 — margin types and leverage. The default is CROSSED; only these choose ISOLATED.
    for m in MARKETS {
        run(ctx, BOB, &setMarginTypeCall { marketId: m, marginType: ISOLATED }.abi_encode());
    }
    run(ctx, ALICE, &setMarginTypeCall { marketId: M2, marginType: ISOLATED }.abi_encode());
    for (user, m) in [(ALICE, M1), (DAVE, M2), (DAVE, M3), (ERIN, M3)] {
        run(ctx, user, &setLeverageCall { marketId: m, leverage: 3 }.abi_encode());
    }
    for user in TRADERS {
        for m in MARKETS {
            let want = if user == BOB || (user == ALICE && m == M2) { ISOLATED } else { CROSSED };
            let got = view(ctx, &getSymbolConfigCall { user, marketId: m }).marginType;
            assert_eq!(got, want, "{user} market {m}: CROSSED unless switched");
        }
    }

    // Phase 4 — positions, every book emptied again as it is filled (a two-sided book would feed
    // the mark's basis window, which this scenario keeps out of its marks).
    //   M1: ALICE CROSSED long 10 @ $100 (3x) against BOB's ISOLATED short.
    run(ctx, BOB, &order(M1, SELL, px(100), 10, GTC, 0));
    run(ctx, ALICE, &order(M1, BUY, px(100), 10, IOC, 0));
    //   M2: DAVE CROSSED long 10 @ $100 against MAKER; ALICE ISOLATED short 2 @ $100 against ERIN.
    run(ctx, MAKER, &order(M2, SELL, px(100), 10, GTC, 0));
    run(ctx, DAVE, &order(M2, BUY, px(100), 10, IOC, 0));
    run(ctx, ERIN, &order(M2, BUY, px(100), 2, GTC, 0));
    run(ctx, ALICE, &order(M2, SELL, px(100), 2, IOC, 0));
    //   M3: DAVE CROSSED short 10 @ $100 against BOB's ISOLATED long; MAKER's ask 6 @ $190 rests
    //   (not the first M3 best-quote change of this second — BOB's bid was — so no mid sample).
    run(ctx, BOB, &order(M3, BUY, px(100), 10, GTC, 0));
    run(ctx, DAVE, &order(M3, SELL, px(100), 10, IOC, 0));
    run(ctx, MAKER, &order(M3, SELL, px(190), 6, GTC, 0));
    //   Resting: ALICE bids on M1 and on her ISOLATED M2 (a closing bid against her short);
    //   MAKER bids 4 @ $70 on M1.
    run(ctx, ALICE, &order(M1, BUY, px(50), 1, GTC, 0));
    run(ctx, ALICE, &order(M2, BUY, px(60), 1, GTC, 0));
    run(ctx, MAKER, &order(M1, BUY, px(70), 4, GTC, 0));
    //   M3 (t = 915): ERIN CROSSED long 6 @ $190, which must exist and be at a loss at Phase 7's
    //   $180 mark (that ranks BOB ahead of her). $190 is 90% above a $100 mark, past the ±50%
    //   band (v44 V2a), so M3's mark is lifted for the fill instead: the next 15 s window's tick
    //   at $128 publishes median($128, $128 + window basis 0, last trade $100) = $128 (funding is
    //   off on M3), whose band is [$64, $192]. Nobody is liquidated at $128 (DAVE: E $419.20
    //   against Σ MM $380). By Phase 5 the tick's trace is gone: at t = 1_800 the window basis
    //   $100 − $128 is clamped to −$3 (V1) and the mark is median($100, $97, $190) = $100, as
    //   before; from t = 4_500 the basis is 0 again.
    tick(ctx, M3, 128, 915);
    run(ctx, ERIN, &order(M3, BUY, px(190), 6, IOC, 0));

    // Phase 5 — M1's funding epoch: a mid-epoch tick, then the boundary (t = 4500). The index
    // steps; nobody's funding is settled yet — it is lazy, paid at the position's next touch.
    tick(ctx, M1, 100, 1_800);
    tick(ctx, M3, 100, 1_800);
    tick(ctx, M1, 100, 4_500);
    tick(ctx, M3, 100, 4_500);
    assert_eq!(view(ctx, &getFundingStateCall { marketId: M1 }).nextFundingTime, 8_100);

    // Phase 6 (t = 4515) — M1 crashes to $70: ALICE's PARTIAL cross liquidation. Her wallet is
    // $399.50 ($600 − her $200 M2 silo − her $0.50 M1 taker fee; the M2 fee came out of the silo)
    // with $0.10 of M1 funding pending, so `E = cWB + uPnL = $399.40 − $300 = $99.40` against
    // `Σ MM = $700 · 10 / 6 = $116.67`.
    let logs = tick(ctx, M1, 70, 4_515);
    let started = evs::<CrossLiquidationStarted>(&logs);
    assert_eq!(started.len(), 1);
    assert_eq!(
        (started[0].user, started[0].triggerMarketId, started[0].crossMarginBalance),
        (ALICE, M1, 99_400_000)
    );
    assert_eq!(started[0].totalCrossMaintMargin, 116_666_666);
    // Every order she has is cancelled, her ISOLATED market's included (Q2).
    let cancelled = evs::<OrderCancelled>(&logs);
    assert_eq!(
        cancelled.iter().map(|c| (c.user, c.marketId, c.reason)).collect::<Vec<_>>(),
        vec![(ALICE, M1, CANCEL_LIQUIDATION), (ALICE, M2, CANCEL_LIQUIDATION)]
    );
    // Her M1 funding is settled into the cross wallet before M1 closes.
    let funding = evs::<FundingSettled>(&logs);
    assert_eq!(funding.len(), 1);
    assert_eq!((funding[0].user, funding[0].marketId, funding[0].amount), (ALICE, M1, -100_000));
    // The IOC at her bankruptcy price ($60.06) takes MAKER's 4 @ $70, and that is enough:
    // `E = $99.40 ≥ Σ MM = $70`. The phase's clearance fee (O17 at 5000 bps): its share of the
    // equity left, `⌊99_400_000 × 46_666_666 × ½ / 116_666_666⌋ = 19_879_999`, capped at half the
    // $29.40 headroom — $14.70 — so `E = $84.70`, still $14.70 above maintenance. The other 6 stay
    // hers, nothing is ADL-ed, the flag ends.
    // ALICE's liquidation close pays no taker fee whatever the rates; MAKER, with no rates of his
    // own, pays the market's 100 ppm on the $280 (D1, F3).
    let trades = evs::<Trade>(&logs);
    assert_eq!(trades.len(), 1);
    assert_eq!(
        (trades[0].taker, trades[0].maker, trades[0].quantity, trades[0].price),
        (ALICE, MAKER, 4, px(70))
    );
    assert_eq!((trades[0].takerFee, trades[0].makerFee), (0, 28_000));
    assert!(evs::<Adl>(&logs).is_empty(), "stopped before ADL");
    let liq = evs::<Liquidation>(&logs);
    assert_eq!(liq.len(), 1);
    assert_eq!(
        (liq[0].user, liq[0].marketId, liq[0].amount, liq[0].reward, liq[0].marginType),
        (ALICE, M1, 10, 14_700_000, CROSSED)
    );
    let ended = evs::<CrossLiquidationEnded>(&logs);
    assert_eq!(ended.len(), 1);
    assert_eq!(
        (ended[0].user, ended[0].marketId, ended[0].crossMarginBalance),
        (ALICE, M1, 84_700_000)
    );
    assert_eq!(ended[0].totalCrossMaintMargin, u128::from(70 * USD));
    assert!(!flagged(ctx, ALICE));
    assert_eq!(view(ctx, &getPositionCall { user: ALICE, marketId: M1 }).amount, 6);

    // Phase 7 (t = 4530) — M3 spikes to $180: DAVE is BANKRUPT. `E = $699.20 − $800 = −$100.80`
    // (his wallet paid $0.40 of taker fee on each of his two Phase-4 fills, the market's 400 ppm)
    // against `Σ MM = $300 (M3) + $166.67 (M2)`. M3, the trigger, closes first: no ask for the
    // IOC, so the short is ADL-ed. M2 is stale (its oracle last published at 900), so it is
    // skipped and the flag stays set — and with a leg unpriced no deficit sets the ADL price (P3
    // review): the 10 go at the MARK, $180 (R5's MM-share price would have been $173.57, charging
    // BOB M3's 300/466.67 share of a deficit measured partly at M2's stale mark). BOB's isolated
    // long in profit ranks ahead of ERIN's cross long at a loss and takes all 10. DAVE's wallet is
    // −$100.80: the whole deficit waits on the account.
    let logs = tick(ctx, M3, 180, 4_530);
    let started = evs::<CrossLiquidationStarted>(&logs);
    assert_eq!(started.len(), 1);
    assert_eq!(
        (started[0].user, started[0].triggerMarketId, started[0].crossMarginBalance),
        (DAVE, M3, -100_800_000)
    );
    assert_eq!(started[0].totalCrossMaintMargin, 466_666_666);
    assert!(evs::<Trade>(&logs).is_empty(), "the book has nothing for the IOC");
    let adl = evs::<Adl>(&logs);
    assert_eq!(
        adl.iter()
            .map(|a| (a.liquidatedUser, a.adlUser, a.marketId, a.qty, a.price))
            .collect::<Vec<_>>(),
        vec![(DAVE, BOB, M3, 10, px(180))]
    );
    let liq = evs::<Liquidation>(&logs);
    assert_eq!(liq.len(), 1);
    assert_eq!(
        (liq[0].user, liq[0].marketId, liq[0].amount, liq[0].reward, liq[0].marginType),
        (DAVE, M3, -10, 0, CROSSED),
        "bankrupt: no clearance fee"
    );
    assert!(evs::<CrossLiquidationEnded>(&logs).is_empty(), "the stale M2 leg is still open");
    assert!(flagged(ctx, DAVE));
    assert_eq!(view(ctx, &getPositionCall { user: DAVE, marketId: M2 }).amount, 10);
    assert_eq!(view(ctx, &getPositionCall { user: ERIN, marketId: M3 }).amount, 6);

    // Phase 8 (t = 4545) — flagged, DAVE may only reduce (Q11): a plain order is `-2023`; his
    // reduce-only sell closes the M2 leg into MAKER's bid at $100, paying the market's 400 ppm
    // taker fee ($0.40) out of the negative wallet like any fill's (MAKER the market's 100 ppm).
    // That was his LAST position: the end of the call ends the episode and clears the −$101.20
    // from the insurance fund (Q8).
    //
    // M2 is stale by now (v46 C). DAVE's plain IOC sell of 1 against his long of 10 is a closing
    // order (spec Q76), so it passes both stale checks and still meets `-2023`. MAKER's bid closes
    // his M2 short of 10 exactly, so it carries the reduce-only flag (spec §4 (b)): a plain one
    // would be refused on the stale market; the fill, the fees and every position are the same.
    at(ctx, 4_545);
    refused(ctx, DAVE, &order(M2, SELL, px(100), 1, IOC, 0), "-2023 User in liquidation mode now.");
    run(ctx, MAKER, &order(M2, BUY, px(100), 10, GTC, REDUCE_ONLY));
    let logs = run(ctx, DAVE, &order(M2, SELL, px(100), 10, IOC, REDUCE_ONLY));
    let trades = evs::<Trade>(&logs);
    assert_eq!(
        trades.iter().map(|t| (t.taker, t.maker, t.takerFee, t.makerFee)).collect::<Vec<_>>(),
        vec![(DAVE, MAKER, 400_000, 100_000)],
        "both sides at the market's rates"
    );
    let ended = evs::<CrossLiquidationEnded>(&logs);
    assert_eq!(ended.len(), 1);
    assert_eq!(
        (ended[0].user, ended[0].marketId, ended[0].crossMarginBalance),
        (DAVE, M2, -101_200_000)
    );
    assert_eq!(ended[0].totalCrossMaintMargin, 0, "no cross position left");
    let fund = evs::<InsuranceFundChanged>(&logs);
    assert_eq!(fund.iter().map(|f| f.delta).collect::<Vec<_>>(), vec![-101_200_000]);
    let rows: Vec<(u8, i128)> = evs::<AccountBalanceChanged>(&logs)
        .into_iter()
        .filter(|r| r.user == DAVE)
        .map(|r| (r.reason, r.totalCrossWalletBalance))
        .collect();
    assert_eq!(rows.last(), Some(&(INSURANCE_CLEAR, 0)), "the clearance is his last row");
    assert!(rows.contains(&(0, -101_200_000)), "the deficit was published first: {rows:?}");
    assert!(!flagged(ctx, DAVE));

    let snapshot = take_snapshot(ctx);
    let delta = ctx.journal_mut().take_perp_delta();
    storage::finalize_block_commitment(ctx, &delta).unwrap();
    let commitment = ctx
        .journal_mut()
        .sload(PERP_DEX_ADDRESS, storage::keys::commitment_slot().into())
        .unwrap()
        .data;
    (B256::from(commitment.to_be_bytes::<32>()), snapshot)
}

fn take_snapshot(ctx: &mut TestCtx) -> CrossSnapshot {
    let mut positions = [[(0, 0, 0); 3]; 5];
    let mut accounts = [(0, 0, 0, 0, 0); 5];
    let mut in_liquidation = [false; 5];
    for (i, user) in TRADERS.into_iter().enumerate() {
        for (j, m) in MARKETS.into_iter().enumerate() {
            let p = view(ctx, &getPositionCall { user, marketId: m });
            positions[i][j] = (p.amount, p.vQuoteBalance, p.margin);
        }
        let a = view(ctx, &getAccountCall { user });
        // The balance fields are `int128` / `uint128` on the wire since T1; the snapshot keeps its
        // `i64` / `u64` shape (it pins business semantics, which the widening does not change), so
        // a balance past those widths fails loudly here.
        accounts[i] = (
            i64::try_from(a.totalCrossWalletBalance).unwrap(),
            i64::try_from(a.crossMarginBalance).unwrap(),
            i64::try_from(a.availableBalance).unwrap(),
            u64::try_from(a.maxWithdrawAmount).unwrap(),
            a.totalCrossMaintMargin,
        );
        in_liquidation[i] = flagged(ctx, user);
    }
    let funding = view(ctx, &getFundingStateCall { marketId: M1 });
    CrossSnapshot {
        positions,
        accounts,
        in_liquidation,
        // `int128` on the wire since the signed fund (O15), and in the snapshot too.
        insurance_fund: view(ctx, &getInsuranceFundCall {}),
        // `int128` on the wire since T1, like `accounts` above.
        admin_wallet: i64::try_from(view(ctx, &getAccountCall { user: ADMIN }).totalCrossWalletBalance)
            .unwrap(),
        marks: MARKETS.map(|m| view(ctx, &getMarkPriceCall { marketId: m })),
        // `uint128` on the wire since T1; the snapshot keeps its `u64` shape (it pins business
        // semantics, which the widening does not change), so a total past `u64` fails loudly here.
        market_fee_totals: MARKETS
            .map(|m| u64::try_from(view(ctx, &getMarketFeeTotalCall { marketId: m })).unwrap()),
        m1_funding: (funding.fundingRate, funding.nextFundingTime),
        vault: view(ctx, &getVaultAddressCall {}),
        open_interest: MARKETS.map(|m| view(ctx, &getOpenInterestCall { marketId: m })),
        // `int128` on the wire, like `admin_wallet`.
        fee_sink_wallet: i64::try_from(
            view(ctx, &getAccountCall { user: FEE_SINK }).totalCrossWalletBalance,
        )
        .unwrap(),
        withdrawal_limit: {
            let w = view(ctx, &getWithdrawalLimitCall {});
            (w.limit, w.usedInWindow, w.remaining)
        },
    }
}

/// Plays the scenario and asserts both pins — for the fault sweep, which runs it with every call
/// swept.
#[cfg(feature = "fault-inject")]
pub(crate) fn run_and_assert_pins() {
    let (commitment, snapshot) = run_cross_golden_scenario();
    // Business first, so a drift that is more than the hash names itself.
    assert_eq!(snapshot, expected_snapshot(), "the cross business end state drifted");
    assert_eq!(commitment, CROSS_GOLDEN_COMMITMENT, "the cross golden commitment drifted");
}

#[test]
fn cross_golden_deterministic() {
    let first = run_cross_golden_scenario();
    let second = run_cross_golden_scenario();
    assert_eq!(first.0, second.0, "the commitment must be deterministic");
    assert_eq!(first.1, second.1, "the business end state must be deterministic");
}

#[test]
fn cross_golden_scenario() {
    let (commitment, snapshot) = run_cross_golden_scenario();
    println!("cross golden commitment = {commitment}");
    println!("cross golden snapshot = {snapshot:#?}");
    // Business first, so a drift that is more than the hash names itself.
    assert_eq!(snapshot, expected_snapshot(), "the cross business end state drifted");
    assert_eq!(commitment, CROSS_GOLDEN_COMMITMENT, "the cross golden commitment drifted");
}
