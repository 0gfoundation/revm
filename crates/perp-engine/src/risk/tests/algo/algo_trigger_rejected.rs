use super::*;
use crate::interface::IPerpDex::{
    placeAlgoOrderCall, AlgoOrderCancelled, AlgoOrderTriggered, OrderPlaced, SweepItemSkipped,
    Trade,
};
use crate::sweep_skip::{last_perp_sweep_skip, last_perp_sweep_skip_reason, SkipKind};
use crate::types::{AlgoOrderType, CancelReason, TimeInForce};

const RO: u8 = 1;

/// A reduce-only limit STOP sell for ALICE at `price` with `tif`, firing at mark <= 9_900.
fn arm(ctx: &mut TestCtx, price: u64, tif: TimeInForce) -> [u8; 32] {
    let out = crate::trading::algo::run_place_algo_order(
        &placeAlgoOrderCall {
            algoType: 0,
            marketId: MARKET_ID,
            side: Side::Sell as u8,
            orderType: AlgoOrderType::Stop as u8,
            triggerPrice: 9_900,
            price,
            quantity: QTY as u64,
            tif: tif as u8,
            workingType: 0,
            clientAlgoId: FixedBytes::default(),
            flags: RO,
        }
        .abi_encode(),
        ALICE,
        ctx,
    )
    .unwrap();
    out[..32].try_into().unwrap()
}

/// ALICE: a healthy 5x long the stop protects. KEEPER: a thinner long that is BELOW maintenance
/// at the 9_900 mark (equity 140 vs ~165), so the same tick must liquidate it — the sweep serves
/// triggers first, which is exactly what a propagated trigger reject used to cut off. WHALE is
/// the ADL counterparty that lets that liquidation complete without a book.
fn fixture() -> TestCtx {
    let mut ctx = make_ctx();
    setup_market(&mut ctx);
    seed_position_account(&mut ctx, ALICE, QTY, -ENTRY_VALUE, MARGIN, 5, USER_WALLET as i64);
    seed_position_account(&mut ctx, KEEPER, QTY, -ENTRY_VALUE, 150_000_000, 5, 0);
    seed_absorbing_short(&mut ctx, 1);
    ctx
}

/// The oracle tick, through the shell. It must SUCCEED, and skip no item: a refusal the matcher
/// decides write-clean is the trigger's OUTCOME (10), never an engine fault (T4).
fn tick_through_shell(ctx: &mut TestCtx) {
    let _lock = crate::trading::tests::lock_tripwire_counter();
    let (skips_before, _, _) = last_perp_sweep_skip();
    let _ = JournalTr::take_logs(ctx.journal_mut());
    let out = run_perp_dex_call(
        &updateIndexPriceCall { marketId: MARKET_ID, indexPrice: 9_900, timestamp: 31 }
            .abi_encode(),
        30_000_000,
        ADMIN,
        U256::ZERO,
        false,
        ctx,
    )
    .unwrap();
    assert!(
        !out.reverted,
        "a refused trigger must not revert the oracle tx: {:?}",
        String::from_utf8_lossy(&out.bytes)
    );
    assert_eq!(last_perp_sweep_skip().0, skips_before, "a write-clean refusal is not a skip");
}

/// The trigger's own events, in stream order, and nothing of the refused ordinary order.
fn assert_trigger_rejected(ctx: &mut TestCtx, id: [u8; 32]) {
    let logs = JournalTr::take_logs(ctx.journal_mut());
    let mine: Vec<&'static str> = logs
        .iter()
        .filter_map(|l| {
            let t = l.data.topics();
            let about_id = t.get(3).map(|x| x.0) == Some(id);
            match t.first() {
                Some(h) if *h == AlgoOrderTriggered::SIGNATURE_HASH && about_id => {
                    Some("triggered")
                }
                Some(h) if *h == AlgoOrderCancelled::SIGNATURE_HASH && about_id => {
                    let e = AlgoOrderCancelled::decode_raw_log(t, &l.data.data).unwrap();
                    assert_eq!(e.reason, CancelReason::TriggerRejected as u8);
                    assert_eq!(e.user, ALICE);
                    Some("cancelled(10)")
                }
                Some(h) if *h == OrderPlaced::SIGNATURE_HASH && about_id => Some("placed"),
                _ => None,
            }
        })
        .collect();
    assert_eq!(
        mine,
        vec!["triggered", "cancelled(10)"],
        "a refused placement is log-clean: its buffered OrderPlaced is never emitted"
    );
    assert!(storage::load_order(ctx, &id).unwrap().is_none(), "the record is deleted, not orphaned");
    assert!(storage::load_algo_down_prices(ctx, MARKET_ID).unwrap().is_empty());
    assert!(storage::load_user_algo_orders(ctx, ALICE, MARKET_ID).unwrap().is_empty());
    assert_eq!(position(ctx, ALICE).amount, QTY, "nothing of the refused order executed");
    assert_eq!(
        position(ctx, KEEPER).amount,
        0,
        "the same tick's liquidation sweep still ran after the refused trigger"
    );
}

/// A fired FOK with nothing to fill against.
#[test]
fn a_fired_fok_that_cannot_fill_is_cancelled() {
    let mut ctx = fixture();
    let id = arm(&mut ctx, 9_950, TimeInForce::Fok);
    tick_through_shell(&mut ctx);
    assert_trigger_rejected(&mut ctx, id);
}

/// A fired PostOnly that would cross a resting bid (in band, so the tick keeps it). The bid is
/// deep enough that KEEPER's liquidation, later in the same tick, cannot exhaust it — so it is
/// still the best bid the PostOnly was refused against.
#[test]
fn a_fired_post_only_that_would_cross_is_cancelled() {
    let mut ctx = fixture();
    place_order(&mut ctx, MAKER, Side::Buy as u8, 9_960, QTY as u64 + 5);
    let id = arm(&mut ctx, 9_950, TimeInForce::PostOnly);
    tick_through_shell(&mut ctx);
    assert_trigger_rejected(&mut ctx, id);
    assert_eq!(storage::load_bid_prices(&mut ctx, MARKET_ID).unwrap(), vec![9_960]);
}

/// A fired deep-limit GTC whose rest is refused: an ask far below the band (lower bound 8_910
/// at the 9_900 mark) would become the new best — `RefusedTooGoodBest`.
#[test]
fn a_fired_gtc_whose_rest_is_refused_is_cancelled() {
    let mut ctx = fixture();
    let id = arm(&mut ctx, 8_000, TimeInForce::Gtc);
    tick_through_shell(&mut ctx);
    assert_trigger_rejected(&mut ctx, id);
    assert!(storage::load_ask_prices(&mut ctx, MARKET_ID).unwrap().is_empty(), "never rested");
}

/// Control: the SAME stop with a placeable price fires and rests — the cancel is reserved for a
/// matcher refusal, it is not what every limit trigger now does.
#[test]
fn a_placeable_fired_gtc_still_rests() {
    let mut ctx = fixture();
    let id = arm(&mut ctx, 9_950, TimeInForce::Gtc);
    tick_through_shell(&mut ctx);
    assert_eq!(storage::load_ask_prices(&mut ctx, MARKET_ID).unwrap(), vec![9_950]);
    assert_eq!(storage::load_order(&mut ctx, &id).unwrap().unwrap().trigger_price, 0);
    let cancelled = JournalTr::take_logs(ctx.journal_mut())
        .iter()
        .filter(|l| l.data.topics().first() == Some(&AlgoOrderCancelled::SIGNATURE_HASH))
        .count();
    assert_eq!(cancelled, 0);
    assert_eq!(position(&mut ctx, KEEPER).amount, 0);
}

/// Fault sweep (the test-only `fault-inject` feature; `tests::fault_sweep`): an oracle tick whose
/// trigger FIRE faults spends the stop and keeps the prices (T4). The tick first writes the index
/// and the mark, then fires ALICE's stop: the retirement writes (index removal, the user's list,
/// `AlgoOrderTriggered`) and then the fire's ITEM — the fired order's match against MAKER's bid,
/// under the fire's own checkpoint. A fault injected after one of the item's writes is rolled back
/// by that checkpoint and absorbed as the fire's exact skip (`AlgoOrderCancelled(12)` +
/// `SweepItemSkipped`, verified against a forced-skip reference); one after any other write still
/// reverts the whole tick — the retirement writes are outside every item (amendment A11). The same
/// tick with no conditional order armed makes strictly fewer writes and skips nothing, so the sweep
/// provably reached the fire.
#[cfg(feature = "fault-inject")]
#[test]
fn fault_sweep_an_oracle_tick_whose_trigger_fire_faults_spends_the_stop_and_keeps_the_prices() {
    use crate::tests::fault_sweep::{maybe_sweep, Sweeping};
    let tick =
        updateIndexPriceCall { marketId: MARKET_ID, indexPrice: 9_900, timestamp: 31 }.abi_encode();
    let world = |armed: bool| {
        let mut ctx = make_ctx();
        setup_market(&mut ctx);
        seed_position_account(&mut ctx, ALICE, QTY, -ENTRY_VALUE, MARGIN, 5, USER_WALLET as i64);
        // What the fired stop sells into.
        place_order(&mut ctx, MAKER, Side::Buy as u8, 9_960, QTY as u64 + 5);
        let id = armed.then(|| arm(&mut ctx, 9_950, TimeInForce::Gtc));
        let _ = JournalTr::take_logs(ctx.journal_mut());
        (ctx, id)
    };
    let tripwire = crate::trading::tests::lock_tripwire_counter();

    let (unarmed, _) = world(false);
    let sweeping = Sweeping::start(1);
    maybe_sweep(&unarmed, ADMIN, &tick, 30_000_000);
    let plain = sweeping.finish();

    let (mut ctx, id) = world(true);
    let sweeping = Sweeping::start(1);
    maybe_sweep(&ctx, ADMIN, &tick, 30_000_000);
    let s = sweeping.finish();
    println!("fault sweep oracle tick: no trigger {plain:?}\n  with the fire {s:?}");
    assert!(
        s.max_writes > plain.max_writes,
        "the fire added no write to sweep: {} vs {}",
        s.max_writes,
        plain.max_writes
    );
    assert!(
        s.absorbed.fire_skip > 0 && s.absorbed.fire_skip == s.fatal_in_item.fire,
        "every in-fire fault is the fire's exact skip: {s:?}"
    );
    assert_eq!((plain.absorbed.fire_skip, plain.fatal_in_item.fire), (0, 0), "{plain:?}");
    // The retirement writes are outside the item: a fault there still reverts the tick whole.
    assert!(s.rejects > plain.rejects && s.fatals > plain.fatals, "{s:?}");
    assert_eq!(
        (s.absorbed.liquidation_skip, s.fatal_in_item.liquidation),
        (0, 0),
        "no liquidation candidate here: {s:?}"
    );

    // The real tick, un-armed: the stop fires and closes ALICE's long into MAKER's bid. (It takes
    // the counter lock itself.)
    drop(tripwire);
    tick_through_shell(&mut ctx);
    assert_eq!(position(&mut ctx, ALICE).amount, 0, "the stop fired and closed the long");
    assert!(storage::load_order(&mut ctx, &id.unwrap()).unwrap().is_none());
}

// ── T4: a fired order whose placement FAULTS after writing ───────────────────────────────────

/// The deterministic fault vehicle's reason.
const FIRE_FAULT: &str = crate::trading::post_flush_fault::REASON;

/// The T4 fault vehicle (no `fault-inject`): the test-only post-flush failpoint
/// (`trading::post_flush_fault`) is armed for ALICE, so her fired stop's child — a GTC sell
/// crossing MAKER's fee-free bid — fails AFTER its fill was flushed (`settlement::finalize_apply`).
/// KEEPER is below maintenance at the 9_900 mark, and the bid is deep enough for his close too.
/// Armed while the returned guard lives.
///
/// (The vehicle used to be a 1% taker fee owed with the fee recipient unset, refused by
/// `credit_fee_recipient` at that same point; the freeze round decides that refusal pre-write,
/// spec Q35.) The mark is set as a fixture and the sweep runs through `drainDeferredWork`
/// (permissionless, [`drain_through_shell`]), which runs the same `run_deferred_sweeps` at the
/// stored mark.
fn faulting_fire_world() -> (TestCtx, [u8; 32], crate::trading::post_flush_fault::Armed) {
    let mut ctx = fixture();
    place_order(&mut ctx, MAKER, Side::Buy as u8, 9_960, QTY as u64 + 5);
    let id = arm(&mut ctx, 9_950, TimeInForce::Gtc);
    storage::save_mark_price(&mut ctx, MARKET_ID, 9_900).unwrap();
    storage::save_deferred_work(&mut ctx, MARKET_ID, true).unwrap();
    let _ = JournalTr::take_logs(ctx.journal_mut());
    (ctx, id, crate::trading::post_flush_fault::arm(ALICE))
}

/// `drainDeferredWork` through the shell; it must SUCCEED. Returns its logs.
fn drain_through_shell(ctx: &mut TestCtx) -> Vec<primitives::Log> {
    let _ = JournalTr::take_logs(ctx.journal_mut());
    let out = run_perp_dex_call(
        &drainDeferredWorkCall { marketId: MARKET_ID }.abi_encode(),
        30_000_000,
        KEEPER,
        U256::ZERO,
        false,
        ctx,
    )
    .unwrap();
    assert!(
        !out.reverted,
        "a faulted fire must not revert the system tx: {:?}",
        String::from_utf8_lossy(&out.bytes)
    );
    JournalTr::take_logs(ctx.journal_mut())
}

/// The stream of `id`'s own rows: the trigger, its cancel (with the reason), its skip row, and any
/// `OrderPlaced` of the ordinary order it became.
fn id_stream(logs: &[primitives::Log], id: [u8; 32]) -> Vec<String> {
    logs.iter()
        .filter_map(|l| {
            let t = l.data.topics();
            if t.get(3).map(|x| x.0) != Some(id) {
                return None;
            }
            match t.first() {
                Some(h) if *h == AlgoOrderTriggered::SIGNATURE_HASH => Some("triggered".into()),
                Some(h) if *h == AlgoOrderCancelled::SIGNATURE_HASH => {
                    let e = AlgoOrderCancelled::decode_raw_log(t, &l.data.data).unwrap();
                    Some(format!("cancelled({})", e.reason))
                }
                Some(h) if *h == SweepItemSkipped::SIGNATURE_HASH => Some("skipped".into()),
                Some(h) if *h == OrderPlaced::SIGNATURE_HASH => Some("placed".into()),
                _ => None,
            }
        })
        .collect()
}

/// **G1.** The fired stop's placement fails after writing: the fire's own checkpoint rolls it back
/// — no `OrderPlaced`, no `Trade`, ALICE untouched, MAKER's bid intact — and the stop is SPENT with
/// `AlgoOrderCancelled(TriggerFaulted = 12)` followed by `SweepItemSkipped` (kind 2, the algoId,
/// the reason). The tick stands, and its liquidation sweep still runs after the fire: KEEPER closes
/// into the same bid.
#[test]
fn a_fired_stop_whose_placement_fails_after_writing_is_spent_with_12() {
    let _lock = crate::trading::tests::lock_tripwire_counter();
    let _allow = crate::sweep_skip::allow_sweep_skip();
    let (mut ctx, id, _fault) = faulting_fire_world();
    let alice = position(&mut ctx, ALICE);
    let alice_account = storage::load_account(&mut ctx, ALICE).unwrap();
    let (skips_before, _, _) = last_perp_sweep_skip();

    let logs = drain_through_shell(&mut ctx);
    assert_eq!(
        id_stream(&logs, id),
        ["triggered", "cancelled(12)", "skipped"],
        "the trigger, its cancel, its skip row — and nothing of the rolled-back child"
    );
    // The cancel is IMMEDIATELY followed by the skip row (the order-lifecycle terminal, then the
    // text).
    let at = logs
        .iter()
        .position(|l| l.data.topics().first() == Some(&SweepItemSkipped::SIGNATURE_HASH))
        .unwrap();
    let cancel = AlgoOrderCancelled::decode_raw_log(logs[at - 1].data.topics(), &logs[at - 1].data.data)
        .expect("the row before the skip is the cancel");
    assert_eq!(
        (cancel.user, cancel.marketId, cancel.algoId.0, cancel.reason),
        (ALICE, MARKET_ID, id, CancelReason::TriggerFaulted as u8)
    );
    let skips = decode_events::<SweepItemSkipped>(&logs);
    assert_eq!(skips.len(), 1);
    let e = &skips[0];
    assert_eq!(
        (e.user, e.marketId, e.itemId.0, e.kind, e.quarantined, e.reason.as_str()),
        (ALICE, MARKET_ID, id, SkipKind::TriggerFire as u8, false, FIRE_FAULT)
    );

    // Nothing of the child survived.
    assert!(
        decode_events::<Trade>(&logs).iter().all(|t| t.taker != ALICE && t.maker != ALICE),
        "a Trade of the rolled-back child survived"
    );
    assert_eq!(position(&mut ctx, ALICE), alice, "ALICE's position is untouched");
    assert_eq!(storage::load_account(&mut ctx, ALICE).unwrap(), alice_account);
    // The trigger is spent: the record, the price index and the user's list are empty.
    assert!(storage::load_order(&mut ctx, &id).unwrap().is_none(), "the record is deleted");
    assert!(storage::load_algo_down_prices(&mut ctx, MARKET_ID).unwrap().is_empty());
    assert!(storage::load_user_algo_orders(&mut ctx, ALICE, MARKET_ID).unwrap().is_empty());

    // The tick stood: KEEPER was liquidated in it, into MAKER's bid, which still rests.
    assert_eq!(position(&mut ctx, KEEPER).amount, 0, "the sweep still ran after the faulted fire");
    assert_eq!(position(&mut ctx, MAKER).amount, QTY, "MAKER bought KEEPER's close and only that");
    assert_eq!(storage::load_bid_prices(&mut ctx, MARKET_ID).unwrap(), vec![9_960]);
    assert_eq!(storage::load_bid_count(&mut ctx, MARKET_ID, 9_960).unwrap(), 1);
    assert_eq!(last_perp_sweep_skip(), (skips_before + 1, SkipKind::TriggerFire as u8, MARKET_ID));
    assert_eq!(last_perp_sweep_skip_reason(), FIRE_FAULT);
}

/// The strict check (`sweep_skip::record_sweep_skip`) on the real fire vehicle: without the
/// opt-out a faulted fire PANICS in the engine's own tests — after the revert, the cancel and the
/// skip row — so a fault a skip would hide in production fails the test that reaches it.
#[test]
fn without_the_opt_out_a_faulted_fire_panics_in_tests() {
    use std::panic::{catch_unwind, AssertUnwindSafe};
    let _lock = crate::trading::tests::lock_tripwire_counter();
    let saved = crate::sweep_skip::snapshot();
    let (mut ctx, _, _fault) = faulting_fire_world();
    let r = catch_unwind(AssertUnwindSafe(|| drain_through_shell(&mut ctx)));
    let p = r.expect_err("a strict skip panics");
    let msg = p
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
        .unwrap();
    assert!(msg.contains("sweep item SKIPPED") && msg.contains("TriggerFire"), "{msg}");
    assert!(msg.contains(FIRE_FAULT), "{msg}");
    assert!(!msg.starts_with("liquidation sweep:"));
    // The counters moved before the panic (it comes LAST); put them back for the other pins.
    assert_eq!(last_perp_sweep_skip().0, saved.0 + 1);
    crate::sweep_skip::restore(&saved);
}
