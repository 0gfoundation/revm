//! Open interest (`docs/perpdex-freeze-round-spec.md` D3, §6.3, §7 "D3 单元 + 性质测试"):
//! `MarketHot::open_interest` is the market's LONG side, maintained at `save_position` alone, and
//! after every call it equals `Σ max(amount, 0)` and `Σ max(−amount, 0)` over the position registry
//! (`tests::oi_check`). Pinned here path by path — opens, partial fills, closes, a flip, a
//! self-trade prevented, an isolated liquidation's book leg and its ADL rest, a liquidation that
//! settles funding first, an ADL stopped by its budget, a batch with a refused item, a batch of
//! several fills with a flip (kept, and reverted whole by a failure after its last fill), a
//! liquidation candidate faulted after its writes and rolled back, the margin-only, funding and
//! write-off writes that must leave `mhot` alone (on a short AND on a long), and a market whose
//! open interest passes `u64` — plus `getOpenInterest` through the call shell — and on random traffic
//! ([`the_open_interest_is_exact_after_every_call_of_a_random_run`]: fills, liquidations, ADL). The
//! existing randomised suites check it too (`value_conservation` after every operation,
//! `cross_liquidation`'s ledger for cross accounts across three markets, and the five-market cross
//! fuzz `margin::tests::cross_legs_spec` after every call).

use super::*;
use crate::interface::IPerpDex::{
    addPositionMarginCall, batchPlaceOrdersCall, getOpenInterestCall, FundingSettled, PlaceItem,
};
use crate::tests::oi_check::assert_open_interest_exact;

const BOB: Address = address!("b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0");
const CAROL: Address = address!("ca401ca401ca401ca401ca401ca401ca401ca401");
/// A second short, holding a bid that buys its short back — the book leg that moves OI.
const S2: Address = address!("5200000000000000000000000000000000000052");
/// A second long, healthy at 1x — survives the crash.
const L2: Address = address!("1200000000000000000000000000000000000012");

fn oi(ctx: &mut TestCtx) -> u128 {
    storage::load_open_interest(ctx, MARKET_ID).unwrap()
}

/// Asserts the property over `known` and returns the open interest.
fn exact(ctx: &mut TestCtx, known: &[Address], at: &str) -> u128 {
    assert_open_interest_exact(ctx, MARKET_ID, known, at)
}

fn fund(ctx: &mut TestCtx, user: Address, wallet: i64) {
    JournalTr::load_account(ctx.journal_mut(), user).unwrap();
    storage::save_account(
        ctx,
        user,
        UserAccount { perp_wallet_balance: i128::from(wallet), ..UserAccount::default() },
        AccountUpdateReason::Adjustment,
    )
    .unwrap();
}

/// An order of `user` with an explicit time in force (0 GTC, 1 IOC), through the handler.
fn order(ctx: &mut TestCtx, user: Address, side: u8, price: u64, qty: u64, tif: u8) {
    let input = placeOrderCall {
        marketId: MARKET_ID,
        side,
        price,
        quantity: qty,
        orderType: 0,
        tif,
        clientOrderId: FixedBytes::default(),
        flags: 0,
    }
    .abi_encode();
    run_place_order(&input, user, ctx).unwrap();
    JournalTr::commit_tx(ctx.journal_mut());
}

/// Whether the block's perp delta so far holds the market's `mhot` key.
fn mhot_written(ctx: &TestCtx) -> bool {
    ctx.journal_ref()
        .inner
        .clone()
        .take_perp_delta()
        .contains_key(&perp_core::keys::market_hot_key(MARKET_ID))
}

/// `getOpenInterest` through the call shell, statically (5_000 gas).
fn oi_view(ctx: &mut TestCtx, market_id: u64) -> u128 {
    let input = getOpenInterestCall { marketId: market_id }.abi_encode();
    let out = run_perp_dex_call(&input, 1_000_000, KEEPER, U256::ZERO, true, ctx).unwrap();
    assert!(!out.reverted);
    assert_eq!(out.gas_used, 5_000);
    getOpenInterestCall::abi_decode_returns(&out.bytes).unwrap()
}

/// The perp store writes `call` makes (`perp_write_count`: one per mutation, `mhot`'s included).
fn writes_of(ctx: &mut TestCtx, call: impl FnOnce(&mut TestCtx)) -> u64 {
    let before = JournalTr::perp_write_count(ctx.journal_ref());
    call(ctx);
    JournalTr::perp_write_count(ctx.journal_ref()) - before
}

/// The `Error(string)` reason of a shell output that reverted.
fn revert_reason(out: &crate::PerpOutput) -> String {
    assert!(out.reverted, "the call did not revert");
    let b = &out.bytes;
    assert_eq!(&b[..4], &[0x08, 0xc3, 0x79, 0xa0], "Error(string) selector");
    let len = U256::from_be_slice(&b[36..68]).to::<usize>();
    String::from_utf8(b[68..68 + len].to_vec()).unwrap()
}

/// Opens, partial fills, a close, a FLIP (only its long side counts) and a self-trade that STP
/// prevents — the open interest is the long side after every one, and equals the short side.
#[test]
fn fills_closes_and_a_flip_move_the_long_side_exactly() {
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    let users = [ALICE, BOB, CAROL];
    for u in users {
        fund(&mut ctx, u, 100_000_000_000);
    }
    assert_eq!((oi(&mut ctx), oi_view(&mut ctx, MARKET_ID)), (0, 0));
    order(&mut ctx, BOB, 1, 10_000, 10, 0);
    // A partial fill of BOB's ask, then the rest.
    order(&mut ctx, ALICE, 0, 10_000, 4, 0);
    assert_eq!(exact(&mut ctx, &users, "a partial fill"), 4);
    order(&mut ctx, ALICE, 0, 10_000, 6, 0);
    assert_eq!(exact(&mut ctx, &users, "the rest"), 10);
    // A partial close: ALICE sells 3 into BOB's bid (BOB's short shrinks too).
    order(&mut ctx, BOB, 0, 9_900, 3, 0);
    order(&mut ctx, ALICE, 1, 9_900, 3, 0);
    assert_eq!((position(&mut ctx, ALICE).amount, position(&mut ctx, BOB).amount), (7, -7));
    assert_eq!(exact(&mut ctx, &users, "a close"), 7);
    // A flip: ALICE sells 12 into CAROL's bid, +7 → −5. Her long side leaves, CAROL's arrives.
    order(&mut ctx, CAROL, 0, 9_800, 12, 0);
    order(&mut ctx, ALICE, 1, 9_800, 12, 0);
    assert_eq!(position(&mut ctx, ALICE).amount, -5);
    assert_eq!(exact(&mut ctx, &users, "a flip"), 12, "CAROL's 12 long = 5 + 7 short");
    // A self-trade: ALICE's IOC meets her own ask — STP expires the maker, nothing fills.
    order(&mut ctx, ALICE, 1, 10_500, 1, 0);
    order(&mut ctx, ALICE, 0, 10_500, 1, 1);
    assert_eq!(exact(&mut ctx, &users, "a prevented self-trade"), 12);
    // Everybody flat again.
    order(&mut ctx, CAROL, 1, 10_000, 12, 0);
    order(&mut ctx, ALICE, 0, 10_000, 5, 0);
    order(&mut ctx, BOB, 0, 10_000, 7, 0);
    assert_eq!(exact(&mut ctx, &users, "all flat"), 0);
    assert_eq!(oi_view(&mut ctx, MARKET_ID), 0);
    // An unknown market reads 0 (`getMarketFeeTotal`'s rule).
    assert_eq!(oi_view(&mut ctx, 99), 0);
}

/// A write that moves no long side — an isolated margin top-up or withdrawal on a short, a short
/// opening or closing — never writes `mhot`: no key, no fault point (spec Q23). A long does.
#[test]
fn a_write_that_moves_no_long_side_leaves_mhot_alone() {
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    seed_position_account(&mut ctx, BOB, -QTY, ENTRY_VALUE, MARGIN, 5, 1_000_000_000);
    assert!(!mhot_written(&ctx), "a short alone moves no long side");
    let add = addPositionMarginCall { marketId: MARKET_ID, amount: 10_000_000 }.abi_encode();
    crate::risk::run_add_position_margin(&add, BOB, &mut ctx).unwrap();
    let remove = removePositionMarginCall { marketId: MARKET_ID, amount: 5_000_000 }.abi_encode();
    crate::risk::run_remove_position_margin(&remove, BOB, &mut ctx).unwrap();
    assert_eq!(position(&mut ctx, BOB).margin, MARGIN + 5_000_000, "the premise: both wrote");
    assert!(!mhot_written(&ctx), "a margin-only write touched mhot");
    assert_eq!(oi(&mut ctx), 0);
    // The discriminating side: a long's open does write it.
    seed_position_account(&mut ctx, ALICE, QTY, -ENTRY_VALUE, MARGIN, 5, 0);
    assert!(mhot_written(&ctx));
    assert_eq!(exact(&mut ctx, &[ALICE, BOB], "zero-sum again"), 10);
}

/// The same margin-only writes on a LONG, where `max(amount, 0)` is not 0, each settling pending
/// funding first (`addPositionMargin` / `removePositionMargin` settle it in memory and write the
/// position once, amount unchanged: spec Q23's funding-settle writes). A long seeded this block has
/// already put `mhot` in the delta, so its absence cannot be read off the delta here; instead each
/// call on the long must make exactly as many store writes as the same call on the mirrored short
/// (every `mhot` mutation is one write), whose writes hold no `mhot` (the test above). A hook that
/// wrote `mhot` on a long's save whose long side did not move shows as one write more, and one that
/// moved it by a wrong amount breaks `exact`.
#[test]
fn a_funding_settle_and_margin_writes_on_a_long_leave_mhot_alone() {
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    seed_position_account(&mut ctx, ALICE, QTY, -ENTRY_VALUE, MARGIN, 5, 1_000_000_000);
    seed_position_account(&mut ctx, BOB, -QTY, ENTRY_VALUE, MARGIN, 5, 1_000_000_000);
    // `10 · 10_000_000 / 10^2 = 1_000_000` of funding each way: the long pays, the short receives.
    set_funding_index(&mut ctx, 10_000_000);
    let _ = JournalTr::take_logs(ctx.journal_mut());

    let add = addPositionMarginCall { marketId: MARKET_ID, amount: 10_000_000 }.abi_encode();
    let [long, short] = [ALICE, BOB].map(|u| {
        writes_of(&mut ctx, |c| {
            crate::risk::run_add_position_margin(&add, u, c).unwrap();
        })
    });
    let logs = JournalTr::take_logs(ctx.journal_mut());
    assert_eq!(
        decode_events::<FundingSettled>(&logs).iter().map(|f| (f.user, f.amount)).collect::<Vec<_>>(),
        [(ALICE, -1_000_000), (BOB, 1_000_000)],
        "the premise: each top-up settled its position's funding first"
    );
    assert_eq!(long, short, "a funding settle + top-up on the long wrote more than on the short");

    let remove = removePositionMarginCall { marketId: MARKET_ID, amount: 5_000_000 }.abi_encode();
    let [long, short] = [ALICE, BOB].map(|u| {
        writes_of(&mut ctx, |c| {
            crate::risk::run_remove_position_margin(&remove, u, c).unwrap();
        })
    });
    assert_eq!(long, short, "a margin withdrawal on the long wrote more than on the short");
    assert_eq!(
        [ALICE, BOB].map(|u| position(&mut ctx, u).margin),
        [MARGIN - 1_000_000 + 5_000_000, MARGIN + 1_000_000 + 5_000_000],
        "the premise: the settles, the top-ups and the withdrawals all wrote"
    );
    assert_eq!(exact(&mut ctx, &[ALICE, BOB], "after the margin writes"), 10);
}

/// The rounding WRITE-OFF (`liquidation_close`'s full-fill branch, spec Q23 "dust 清零"): it
/// rewrites a FLAT position, clearing a `v_quote_balance` residue with the amount `0 → 0`, so it
/// moves no long side and writes no `mhot`. No real flow leaves that residue today — a full
/// close's `remaining_vq = v · 0 / |a|` is exactly 0 (`account_update_stream` notes the branch has
/// no fixture) — so this makes the very write the branch makes, through `save_position`, on a
/// seeded residue.
#[test]
fn the_rounding_write_off_of_a_flat_position_leaves_mhot_alone() {
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    seed_position_account(&mut ctx, CAROL, 0, 7, 0, 5, 0);
    assert!(!mhot_written(&ctx), "a flat seed moves no long side");

    let mut pos = position(&mut ctx, CAROL);
    assert_eq!((pos.amount, pos.v_quote_balance, pos.margin), (0, 7, 0), "the premise: a residue");
    pos.v_quote_balance = 0;
    storage::save_position(&mut ctx, CAROL, MARKET_ID, &pos, AccountUpdateReason::Adjustment)
        .unwrap();
    assert_eq!(position(&mut ctx, CAROL).v_quote_balance, 0, "the premise: the write-off wrote");
    assert!(!mhot_written(&ctx), "a flat position's write-off touched mhot");
    assert_eq!(exact(&mut ctx, &[CAROL], "after the write-off"), 0);
}

/// An isolated liquidation whose BOOK LEG buys back a short (S2's bid) and whose rest is ADL'd
/// against a profitable short (KEEPER), beside a healthy long (L2) the crash leaves alone: the
/// open interest follows each leg, and ends as L2's 4.
#[test]
fn an_isolated_liquidation_book_leg_and_adl_keep_the_open_interest_exact() {
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    seed_position_account(&mut ctx, ALICE, QTY, -ENTRY_VALUE, MARGIN, 5, 0);
    seed_position_account(&mut ctx, L2, 4, -ENTRY_VALUE * 4 / QTY, ENTRY_VALUE * 4 / QTY, 1, 0);
    seed_position_account(&mut ctx, KEEPER, -QTY, ENTRY_VALUE, MARGIN, 5, 0);
    seed_position_account(&mut ctx, S2, -4, ENTRY_VALUE * 4 / QTY, MARGIN, 5, 100_000_000_000);
    place_order(&mut ctx, S2, Side::Buy as u8, LONG_LIQ_PRICE, 4);
    let users = [ALICE, L2, KEEPER, S2];
    assert_eq!(exact(&mut ctx, &users, "seeded"), 14);
    let _ = JournalTr::take_logs(ctx.journal_mut());

    super::liquidation_cap::oracle_update_at(&mut ctx, 8_500, 31);
    let logs = JournalTr::take_logs(ctx.journal_mut());
    assert_eq!(decode_events::<crate::interface::IPerpDex::Adl>(&logs).len(), 1, "an ADL leg");
    assert_eq!(
        users.map(|u| position(&mut ctx, u).amount),
        [0, 4, -4, 0],
        "ALICE closed: 4 into S2's bid, 6 ADL'd against KEEPER"
    );
    assert_eq!(exact(&mut ctx, &users, "after the liquidation"), 4);
}

/// The funding settle BEFORE an isolated liquidation (spec Q23: `liquidation.rs`'s `FundingFee`
/// position write, amount unchanged, then the close). `funding_debt`'s C5 world: ALICE's long 10
/// owes 292.5M of funding at a $130 mark — equity under maintenance only because of it — and S2,
/// the short on the other side, bids all 10 back at $130. The liquidation settles her funding
/// first, then sells into S2's bid: both sides close, and the open interest is exact at each step.
#[test]
fn a_liquidation_that_settles_funding_first_keeps_the_open_interest_exact() {
    const MARK_130: u64 = 13_000;
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    storage::save_insurance_fund(&mut ctx, 10_000_000).unwrap();
    seed_position_account(&mut ctx, ALICE, QTY, -ENTRY_VALUE, MARGIN, 5, 0);
    // The short at 1x with a deep wallet, so its loss at $130 leaves it healthy.
    seed_position_account(&mut ctx, S2, -QTY, ENTRY_VALUE, ENTRY_VALUE, 1, 100_000_000_000);
    set_funding_index(&mut ctx, 2_925_000_000);
    storage::save_mark_price(&mut ctx, MARKET_ID, MARK_130).unwrap();
    place_order(&mut ctx, S2, Side::Buy as u8, MARK_130, QTY as u64);
    let users = [ALICE, S2];
    assert_eq!(exact(&mut ctx, &users, "seeded"), 10);
    let _ = JournalTr::take_logs(ctx.journal_mut());

    liquidate(&mut ctx, ALICE).unwrap();
    let logs = JournalTr::take_logs(ctx.journal_mut());
    let settled = decode_events::<FundingSettled>(&logs);
    assert!(
        settled.iter().any(|f| f.user == ALICE && f.amount == -292_500_000),
        "the premise: ALICE's funding settled before her close"
    );
    assert_eq!(decode_events::<crate::interface::IPerpDex::Liquidation>(&logs).len(), 1);
    assert_eq!(users.map(|u| position(&mut ctx, u).amount), [0, 0], "both sides closed");
    assert_eq!(exact(&mut ctx, &users, "after the liquidation"), 0);
}

/// An ADL stopped mid-way by its budget (128 fills a tick): the tick ends with a backlog, the open
/// interest exact over 154 positions; the next tick finishes it, still exact.
#[test]
fn an_adl_stopped_by_its_budget_leaves_the_open_interest_exact() {
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    let losers = super::liquidation_cap::seed_underwater_longs_fragmented(&mut ctx, 14);
    assert_eq!(exact(&mut ctx, &losers, "seeded"), 140);
    advance_block_to(&mut ctx, 31);
    super::liquidation_cap::oracle_update_at(&mut ctx, 8_500, 31);
    let open = super::liquidation_cap::still_open(&mut ctx, &losers);
    assert!(open > 0, "the premise: the budget left a backlog");
    let left = exact(&mut ctx, &losers, "budget-bound tick");
    assert!(left > 0 && left < 140, "{left}");
    advance_block_to(&mut ctx, 46);
    super::liquidation_cap::oracle_update_at(&mut ctx, 8_500, 46);
    assert!(exact(&mut ctx, &losers, "the next tick") < left);
}

/// A batch whose first item fills and whose second is refused (T4: per item; the call succeeds):
/// the filled item's open interest is kept, the refused one's moves nothing.
#[test]
fn a_batch_with_a_refused_item_keeps_the_open_interest_exact() {
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    for u in [ALICE, BOB] {
        fund(&mut ctx, u, 100_000_000_000);
    }
    order(&mut ctx, BOB, 1, 10_000, 5, 0);
    let item = |price: u64, quantity: u64| PlaceItem {
        marketId: MARKET_ID,
        side: 0,
        price,
        quantity,
        orderType: 0,
        tif: 1,
        clientOrderId: FixedBytes::default(),
        flags: 0,
    };
    // The second item's quantity is past the market's maximum: refused as an item.
    let input =
        batchPlaceOrdersCall { orders: vec![item(10_000, 3), item(10_000, 2_000_000)] }.abi_encode();
    let out = run_perp_dex_call(&input, 30_000_000, ALICE, U256::ZERO, false, &mut ctx).unwrap();
    assert!(!out.reverted);
    assert_eq!(position(&mut ctx, ALICE).amount, 3, "the first item filled");
    assert_eq!(exact(&mut ctx, &[ALICE, BOB], "a batch with a refused item"), 3);
}

/// The world of the multi-fill batch tests: L2 long 4 against S2 (the open interest before the
/// batch), BOB's ask of 5 and CAROL's bid of 8 at rest, and ALICE's batch of three crossing IOCs —
/// buy 3, buy 2 (BOB's ask filled), then sell 8 into CAROL's bid: a FLIP, `+5 → −3`.
fn multi_fill_batch_world() -> (TestCtx, Vec<u8>) {
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    for u in [ALICE, BOB, CAROL, L2, S2] {
        fund(&mut ctx, u, 100_000_000_000);
    }
    order(&mut ctx, S2, 1, 10_000, 4, 0);
    order(&mut ctx, L2, 0, 10_000, 4, 1);
    order(&mut ctx, BOB, 1, 10_000, 5, 0);
    order(&mut ctx, CAROL, 0, 9_900, 8, 0);
    let item = |side: u8, price: u64, quantity: u64| PlaceItem {
        marketId: MARKET_ID,
        side,
        price,
        quantity,
        orderType: 0,
        tif: 1,
        clientOrderId: FixedBytes::default(),
        flags: 0,
    };
    let input = batchPlaceOrdersCall {
        orders: vec![item(0, 10_000, 3), item(0, 10_000, 2), item(1, 9_900, 8)],
    }
    .abi_encode();
    (ctx, input)
}

/// A batch of three FILLS, the last a flip, all kept (T4): the initiator's position lives in the
/// batch working set (flushed raw by `flush_batch`) while each item's open-interest write lands in
/// the main store — exact after the call, and the flip counts only its long side.
#[test]
fn a_batch_of_several_fills_with_a_flip_keeps_the_open_interest_exact() {
    let (mut ctx, input) = multi_fill_batch_world();
    let users = [ALICE, BOB, CAROL, L2, S2];
    assert_eq!(exact(&mut ctx, &users, "before the batch"), 4);
    let out = run_perp_dex_call(&input, 30_000_000, ALICE, U256::ZERO, false, &mut ctx).unwrap();
    assert!(!out.reverted);
    assert_eq!(
        users.map(|u| position(&mut ctx, u).amount),
        [-3, -5, 8, 4, -4],
        "all three items filled; ALICE flipped +5 → −3"
    );
    assert_eq!(exact(&mut ctx, &users, "a three-fill batch with a flip"), 12, "CAROL 8 + L2 4");
}

/// The same batch, its LAST item failing after its flush (the test-only post-flush failpoint,
/// armed past ALICE's first two applies): the whole call reverts (T4), so every item's
/// open-interest write — the two kept fills' and the failing flip's — is taken back with it, and
/// the open interest is what it was before the call.
#[test]
fn a_batch_reverted_after_several_fills_takes_their_open_interest_back() {
    let _lock = crate::trading::tests::lock_tripwire_counter();
    let (mut ctx, input) = multi_fill_batch_world();
    let users = [ALICE, BOB, CAROL, L2, S2];
    assert_eq!(exact(&mut ctx, &users, "before the batch"), 4);
    let out = {
        let _fault = crate::trading::post_flush_fault::arm_after(ALICE, 2);
        let _allow = crate::call::allow_backstop();
        run_perp_dex_call(&input, 30_000_000, ALICE, U256::ZERO, false, &mut ctx)
            .expect("a revert, not a hard failure")
    };
    assert_eq!(
        revert_reason(&out),
        format!("batch item 2: {}", crate::trading::post_flush_fault::REASON),
        "the third item failed, after the first two filled"
    );
    assert_eq!(users.map(|u| position(&mut ctx, u).amount), [0, 0, 0, 4, -4], "no fill survives");
    assert_eq!(exact(&mut ctx, &users, "after the reverted batch"), 4);
}

/// A liquidation candidate faulted at EVERY hooked write of its attempt (`fault-inject`), each as
/// a `Reject`: the sweep skips it and rolls its writes back — the open-interest write of its book
/// leg among them — and the open interest is exact after every trial, whatever position the fault
/// hit (before or after that write).
#[cfg(feature = "fault-inject")]
#[test]
fn a_liquidation_skipped_after_any_write_rolls_the_open_interest_back() {
    use crate::fault::{self, FaultKind};
    let _lock = crate::trading::tests::lock_tripwire_counter();
    let _allow = crate::sweep_skip::allow_sweep_skip();
    // A fault outside the candidate's item reverts the whole tick after its writes: the shell's
    // backstop, provoked on purpose.
    let _backstop = crate::call::allow_backstop();
    let world = || {
        let mut ctx = make_ctx();
        setup_market(&mut ctx);
        seed_position_account(&mut ctx, ALICE, QTY, -ENTRY_VALUE, MARGIN, 5, 0);
        seed_position_account(&mut ctx, L2, 4, -ENTRY_VALUE * 4 / QTY, ENTRY_VALUE * 4 / QTY, 1, 0);
        seed_position_account(&mut ctx, KEEPER, -QTY, ENTRY_VALUE, MARGIN, 5, 0);
        seed_position_account(&mut ctx, S2, -4, ENTRY_VALUE * 4 / QTY, MARGIN, 5, 100_000_000_000);
        place_order(&mut ctx, S2, Side::Buy as u8, LONG_LIQ_PRICE, 4);
        JournalTr::commit_tx(ctx.journal_mut());
        let _ = JournalTr::take_logs(ctx.journal_mut());
        ctx
    };
    let users = [ALICE, L2, KEEPER, S2];
    let tick = updateIndexPriceCall { marketId: MARKET_ID, indexPrice: 8_500, timestamp: 31 }
        .abi_encode();
    // The un-faulted tick: ALICE is liquidated, the open interest ends as L2's 4.
    let mut reference = world();
    run_perp_dex_call(&tick, 30_000_000, ADMIN, U256::ZERO, false, &mut reference).unwrap();
    assert_eq!(exact(&mut reference, &users, "the reference"), 4);
    let (mut trials, mut kept_open) = (0u32, 0u32);
    for k in 1.. {
        let mut ctx = world();
        let tripped = {
            let _armed = fault::arm(k, FaultKind::Reject);
            run_perp_dex_call(&tick, 30_000_000, ADMIN, U256::ZERO, false, &mut ctx)
                .expect("a Reject is never a hard failure");
            fault::take_tripped()
        };
        if !tripped {
            break;
        }
        trials += 1;
        // Skipped (her item rolled back) or the whole tick reverted: either way she is untouched
        // and the open interest is the seeded 14; or the fault landed after her item.
        let oi = exact(&mut ctx, &users, &format!("fault at hooked write {k}"));
        if position(&mut ctx, ALICE).amount != 0 {
            kept_open += 1;
            assert_eq!(oi, 14, "fault at hooked write {k}: a partial attempt survived");
        }
    }
    assert!(trials > 5 && kept_open > 0, "{trials} trials, {kept_open} left ALICE open");
}

/// **OI past `u64`, exactly** (spec Q24): on an 18-decimal market a position holds at most ~9.2
/// coins (`i64::MAX` base units), so three longs of 7 coins already sum past `u64::MAX`. The
/// stored value, the getter and both sides agree to the unit, and it comes back down exactly.
#[test]
fn the_open_interest_of_an_18_decimal_market_passes_u64_exactly() {
    const M18: u64 = 18;
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    let mut m = storage::load_market(&mut ctx, MARKET_ID).unwrap().unwrap();
    m.market_id = M18;
    m.base_decimals = 18;
    m.max_quantity = 8_000_000_000_000_000_000;
    storage::save_market(&mut ctx, &m).unwrap();
    storage::save_mark_price(&mut ctx, M18, ENTRY_PRICE).unwrap();
    let longs = [Address::from([0x71; 20]), Address::from([0x72; 20]), Address::from([0x73; 20])];
    let shorts = [Address::from([0x81; 20]), Address::from([0x82; 20]), Address::from([0x83; 20])];
    const SEVEN: u64 = 7_000_000_000_000_000_000;
    let place = |ctx: &mut TestCtx, user: Address, side: u8| {
        let input = placeOrderCall {
            marketId: M18,
            side,
            price: ENTRY_PRICE,
            quantity: SEVEN,
            orderType: 0,
            tif: 0,
            clientOrderId: FixedBytes::default(),
            flags: 0,
        }
        .abi_encode();
        run_place_order(&input, user, ctx).unwrap();
        JournalTr::commit_tx(ctx.journal_mut());
    };
    let all: Vec<Address> = longs.iter().chain(shorts.iter()).copied().collect();
    for &u in &all {
        fund(&mut ctx, u, 1_000_000_000_000);
    }
    for (l, s) in longs.into_iter().zip(shorts) {
        place(&mut ctx, s, 1);
        place(&mut ctx, l, 0);
    }
    let want = 3 * u128::from(SEVEN);
    assert!(want > u128::from(u64::MAX));
    assert_eq!(assert_open_interest_exact(&mut ctx, M18, &all, "three longs"), want);
    assert_eq!(oi_view(&mut ctx, M18), want);
    // Stored as the 16-byte bin: the `mhot` blob carries it exactly.
    let hot = storage::load_market_hot(&mut ctx, M18).unwrap();
    assert_eq!(hot.open_interest(), want);
    // One long closes against one short: back below `u64` exactly.
    place(&mut ctx, longs[0], 1);
    place(&mut ctx, shorts[0], 0);
    assert_eq!(assert_open_interest_exact(&mut ctx, M18, &all, "two longs"), 2 * u128::from(SEVEN));
    // The other market is untouched.
    assert_eq!(oi(&mut ctx), 0);
}

/// **The property on random traffic** (spec §7): random passive and aggressive orders, cancels,
/// leverage changes and a sawtooth oracle whose sweeps liquidate — the book legs AND the ADL rest
/// (the IOC-only accounts hold no resting order, so they are ADL counterparties) — and after EVERY
/// call, rejected ones included (framed like the handler: a reject reverts the frame), the open
/// interest is exactly the long side and the short side. Coverage floors keep the run honest:
/// fills, liquidations and ADL fills are all reached.
#[test]
fn the_open_interest_is_exact_after_every_call_of_a_random_run() {
    const N: u64 = 8;
    /// Users `0..MAKERS` rest and cross; the rest only take, with IOCs.
    const MAKERS: u64 = 4;
    let trader = |i: u64| {
        let mut b = [0u8; 20];
        b[0] = 0x0E;
        b[12..20].copy_from_slice(&i.to_be_bytes());
        Address::from(b)
    };
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    let mut m = storage::load_market(&mut ctx, MARKET_ID).unwrap().unwrap();
    m.liquidation_fee_rate_bps = 5_000;
    m.price_band_bps = 2_000;
    storage::save_market(&mut ctx, &m).unwrap();
    storage::save_insurance_fund(&mut ctx, 1_000_000_000_000).unwrap();
    let users: Vec<Address> = (0..N).map(trader).collect();
    for &u in &users {
        fund(&mut ctx, u, 400_000_000);
    }
    let mut s: u64 = 0x0E0E_5EED_0D3A_0001;
    let mut rng = move || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        s
    };
    // A frame: checkpoint, call, commit or revert (a reject must leave nothing), the tx boundary.
    // Returns the call's `(Adl, Liquidation, Trade)` event counts.
    let framed = |ctx: &mut TestCtx, f: &mut dyn FnMut(&mut TestCtx) -> Result<Bytes, PerpError>| {
        let cp = ctx.journal_mut().checkpoint();
        match f(ctx) {
            Ok(_) => ctx.journal_mut().checkpoint_commit(),
            Err(PerpError::Reject(_)) => ctx.journal_mut().checkpoint_revert(cp),
            Err(e) => panic!("hard failure: {e:?}"),
        }
        let logs = JournalTr::take_logs(ctx.journal_mut());
        ctx.journal_mut().commit_tx();
        (
            decode_events::<crate::interface::IPerpDex::Adl>(&logs).len(),
            decode_events::<crate::interface::IPerpDex::Liquidation>(&logs).len(),
            decode_events::<crate::interface::IPerpDex::Trade>(&logs).len(),
        )
    };
    let (mut adl, mut liquidations, mut trades) = (0usize, 0usize, 0usize);
    let mut resting: Vec<Option<[u8; 32]>> = vec![None; MAKERS as usize];
    let mut index: u64 = ENTRY_PRICE;
    let mut ts: u64 = 100;
    for op in 0..1_500u32 {
        let i = rng() % N;
        let who = trader(i);
        let roll = rng() % 100;
        let counts = if roll < 10 {
            // A maker cancels its last resting order.
            let Some(id) = (i < MAKERS).then(|| resting[i as usize].take()).flatten() else {
                continue;
            };
            framed(&mut ctx, &mut |c| {
                crate::trading::run_cancel_order(
                    &crate::interface::IPerpDex::cancelOrderCall {
                        orderId: id.into(),
                        marketId: MARKET_ID,
                    }
                    .abi_encode(),
                    who,
                    c,
                )
            })
        } else if roll < 16 {
            let leverage = 1 + rng() % if i < MAKERS { 3 } else { 10 };
            framed(&mut ctx, &mut |c| {
                run_set_leverage(
                    &setLeverageCall { marketId: MARKET_ID, leverage }.abi_encode(),
                    who,
                    c,
                )
            })
        } else if roll < 85 {
            let mark = storage::load_mark_price(&mut ctx, MARKET_ID).unwrap();
            let side = (rng() % 2) as u8;
            let taker = i >= MAKERS || rng() % 100 < 30;
            let offset = (1 + rng() % 8) * 100;
            let price = if (side == 0) == taker {
                mark.saturating_add(offset)
            } else {
                mark.saturating_sub(offset).max(100)
            };
            let input = placeOrderCall {
                marketId: MARKET_ID,
                side,
                price,
                quantity: 1 + rng() % 6,
                orderType: 0,
                // The IOC-only accounts never rest; a maker's order may.
                tif: u8::from(i >= MAKERS),
                clientOrderId: FixedBytes::default(),
                flags: 0,
            }
            .abi_encode();
            let mut id = None;
            let counts = framed(&mut ctx, &mut |c| {
                let r = run_place_order(&input, who, c);
                if let Ok(bytes) = &r {
                    id = Some(bytes[..32].try_into().unwrap());
                }
                r
            });
            if i < MAKERS && id.is_some() {
                resting[i as usize] = id;
            }
            counts
        } else {
            // The oracle: a sawtooth between $60 and $160 with jitter, so sweeps liquidate.
            let target: i64 = if (op / 150) % 2 == 0 { 6_000 } else { 16_000 };
            let drift = (target - index as i64) / 5;
            let jitter = (rng() % 800) as i64 - 400;
            index = (index as i64 + drift + jitter).clamp(4_000, 20_000) as u64;
            ts += 16;
            advance_block_to(&mut ctx, ts);
            let tick =
                updateIndexPriceCall { marketId: MARKET_ID, indexPrice: index, timestamp: ts };
            framed(&mut ctx, &mut |c| run_update_index_price(&tick.abi_encode(), ADMIN, c))
        };
        adl += counts.0;
        liquidations += counts.1;
        trades += counts.2;
        exact(&mut ctx, &users, &format!("op {op} (roll {roll})"));
    }
    println!("open interest property: {trades} trades, {liquidations} liquidations, {adl} ADL fills");
    // Floors about half of what this seed reaches (287 trades, 18 liquidations, 10 ADL fills).
    assert!(trades > 140, "too few trades: {trades}");
    assert!(liquidations >= 9, "too few liquidations: {liquidations}");
    assert!(adl >= 5, "too few ADL fills: {adl}");
}
