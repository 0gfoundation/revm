use super::*;
use crate::{
    interface::IPerpDex::{
        batchCancelOrdersCall, batchPlaceOrdersCall, placeOrderSignedCall, updateIndexPriceCall,
        OrderPlaced, PlaceItem,
    },
    risk::run_update_index_price,
    tests::tx_frame::{self as txf, order_id, TxCtx, TxFramer},
    types::ApiKey,
};
use std::time::{Duration, Instant};

/// Extra funding so margin never runs out (~1.15e18 quote units).
const BIG: u64 = 1 << 60;

fn report(label: &str, total: Duration, iters: u64) -> f64 {
    let ns = total.as_nanos() as f64 / iters as f64;
    println!("PERF {label}: {iters} iters, total {total:?}, {ns:.0} ns/op");
    ns
}

fn place_input(side: u8, price: u64, qty: u64, order_type: u8, tif: u8) -> Vec<u8> {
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

/// (a)+(d): GTC limit buy that rests (empty book), then cancelOrder.
/// The two legs are timed separately inside the same loop, so the book is
/// empty again at the start of every iteration (true steady state).
#[test]
#[ignore = "perf baseline; run with --release --ignored --nocapture"]
fn perf_place_rest_then_cancel() {
    let _unchecked = storage::level_check::allow_faults(); // the bench would time the checks
    let mut ctx = make_ctx();
    setup(&mut ctx);
    fund(&mut ctx, ALICE, BIG);

    let input = place_input(0, PRICE, QTY, 0, 0);
    let warmup = 2_000u64;
    let iters = 20_000u64;
    let mut t_place = Duration::ZERO;
    let mut t_cancel = Duration::ZERO;

    for i in 0..(warmup + iters) {
        let timed = i >= warmup;
        let t0 = Instant::now();
        let ret = run_place_order(&input, ALICE, &mut ctx).unwrap();
        if timed {
            t_place += t0.elapsed();
        }
        let id: [u8; 32] = ret[..32].try_into().unwrap();
        let cancel = cancelOrderCall {
            orderId: id.into(),
            marketId: MARKET_ID,
        }
        .abi_encode();
        let t1 = Instant::now();
        run_cancel_order(&cancel, ALICE, &mut ctx).unwrap();
        if timed {
            t_cancel += t1.elapsed();
        }
    }
    let p = report("placeOrder rest (limit GTC, no match)", t_place, iters);
    let c = report("cancelOrder (resting order)", t_cancel, iters);
    report("place+cancel pair avg", t_place + t_cancel, iters * 2);
    println!("PERF note: place {p:.0} ns + cancel {c:.0} ns per round-trip");
}

/// (b): taker fully filled by one resting maker. Maker (rest) and taker
/// (single fill, settles both sides) timed separately; the book is empty
/// again after every iteration.
#[test]
#[ignore = "perf baseline; run with --release --ignored --nocapture"]
fn perf_match_single_fill() {
    let mut ctx = make_ctx();
    setup(&mut ctx);
    fund(&mut ctx, ALICE, BIG);
    fund(&mut ctx, BOB, BIG);

    let maker = place_input(1, PRICE, QTY, 0, 0); // BOB sell rests
    let taker = place_input(0, PRICE, QTY, 0, 0); // ALICE buy fills
    let warmup = 1_000u64;
    let iters = 10_000u64;
    let mut t_maker = Duration::ZERO;
    let mut t_taker = Duration::ZERO;

    for i in 0..(warmup + iters) {
        let timed = i >= warmup;
        let t0 = Instant::now();
        run_place_order(&maker, BOB, &mut ctx).unwrap();
        if timed {
            t_maker += t0.elapsed();
        }
        let t1 = Instant::now();
        run_place_order(&taker, ALICE, &mut ctx).unwrap();
        if timed {
            t_taker += t1.elapsed();
        }
    }
    report("placeOrder maker rest (sell side)", t_maker, iters);
    report("placeOrder taker, 1 fill (direct)", t_taker, iters);
    report("maker+taker pair total", t_maker + t_taker, iters);
}

/// (c): one taker sweeping 10 maker price levels. The 10 maker placements
/// and the sweep are timed separately; per-extra-fill increment is derived
/// against the 1-fill taker from scenario (b) offline.
#[test]
#[ignore = "perf baseline; run with --release --ignored --nocapture"]
fn perf_taker_sweep_10_levels() {
    let mut ctx = make_ctx();
    setup(&mut ctx);
    fund(&mut ctx, ALICE, BIG);
    fund(&mut ctx, BOB, BIG);

    let makers: Vec<Vec<u8>> = (0..10u64)
        .map(|i| place_input(1, PRICE + i * TICK, QTY, 0, 0))
        .collect();
    let taker = place_input(0, PRICE + 9 * TICK, QTY * 10, 0, 0);
    let warmup = 200u64;
    let iters = 2_000u64;
    let mut t_makers = Duration::ZERO;
    let mut t_taker = Duration::ZERO;

    for i in 0..(warmup + iters) {
        let timed = i >= warmup;
        let t0 = Instant::now();
        for m in &makers {
            run_place_order(m, BOB, &mut ctx).unwrap();
        }
        if timed {
            t_makers += t0.elapsed();
        }
        let t1 = Instant::now();
        run_place_order(&taker, ALICE, &mut ctx).unwrap();
        if timed {
            t_taker += t1.elapsed();
        }
    }
    report("maker rest avg (10 distinct levels)", t_makers, iters * 10);
    report("placeOrder taker sweeping 10 levels", t_taker, iters);
    report(
        "full iteration (10 rests + 1 sweep)",
        t_makers + t_taker,
        iters,
    );
}

// ── Block-level benches ────────────────────────────────────────────────
//
// The perf_* benches above each run ONE op against a fresh/steady-state book, so the off-trie
// overlay never accumulates and the SAME blob is never re-touched across txns — which makes the
// serialization redundancy a per-block deser cache (#14) / block-end serialization (#16d) would
// remove INVISIBLE. These run a whole "block" of txns against ONE ctx (overlay accumulates, hot
// blobs are re-touched), and instrument the load_blob/store_blob choke (`bench_counter`) to
// report ser/deser call-counts vs DISTINCT keys — the exact redundancy #14/#16d collapse.
//
// Like the other perf_* benches these call the inner `run_*` handlers directly (not
// `run_perp_dex_call`), so the per-call commitment flush (BLAKE3) is excluded — consistent with
// the existing baseline; this bench is about ser/deser VOLUME, not the commitment hash.

fn report_block(
    label: &str,
    elapsed: Duration,
    calls: u64,
    st: &crate::storage::bench_counter::Stats,
) {
    // Post-#14 + #16d the typed msgpack helpers no longer hit the byte choke: reads go through
    // the struct overlay (perp_get_struct, no decode) and writes are deferred (perp_store_struct,
    // no per-write encode). So load_blob/store_blob below are the RESIDUAL byte-path traffic
    // (raw-packed level queues + cold reads), and msgpack serialization now happens once per key
    // at block end (block_end_ser). Compare against the pre-#16d committed bench, where
    // store_blob carried ~all writes and per-write serialization.
    println!(
        "PERF BLOCK {label}: {calls} handler calls, {elapsed:?} ({:.2} us/call)",
        elapsed.as_nanos() as f64 / 1000.0 / calls.max(1) as f64
    );
    println!(
        "  load_blob  (residual byte/cold reads): {} calls, {} KiB",
        st.read_calls,
        st.read_bytes / 1024
    );
    println!(
        "  store_blob (residual byte-path writes): {} calls, {} KiB",
        st.write_calls,
        st.write_bytes / 1024
    );
    println!(
        "  block-end serialize (#16d, once per key): {} calls, {} KiB",
        st.block_end_ser_calls,
        st.block_end_ser_bytes / 1024
    );
}

/// Resting-only block: a few makers post GTC limit buys across an 8-level band, round after
/// round, against ONE ctx. No asks ever exist, so every buy rests (no matches). Maximises reuse
/// of: market config (read every order), best_bid + bid_prices list, the 8 level queues, and
/// each maker's account/position/nonce. The growing level queues also show the re-serialization
/// cost (#14/#16d serialize each final queue once instead of once per push).
#[test]
#[ignore = "block-level perf; run with --release --ignored --nocapture"]
fn perf_block_rest_heavy() {
    use crate::storage::bench_counter as bc;
    const N_MAKERS: u64 = 4;
    const N_LEVELS: u64 = 8;
    const ROUNDS: u64 = 500; // N_MAKERS * ROUNDS = 2000 resting placements

    let mut ctx = make_ctx();
    setup(&mut ctx);
    let makers: Vec<Address> = (1..=N_MAKERS).map(user_addr).collect();
    for &m in &makers {
        JournalTr::load_account(ctx.journal_mut(), m).unwrap();
        fund(&mut ctx, m, BIG);
    }

    bc::reset();
    bc::enable();
    let t0 = Instant::now();
    let mut calls = 0u64;
    for r in 0..ROUNDS {
        for (mi, &m) in makers.iter().enumerate() {
            let lvl = (r + mi as u64) % N_LEVELS;
            let price = PRICE - (lvl + 1) * TICK; // strictly below PRICE; no asks => always rests
            bc::next_txn();
            let _ = place(&mut ctx, m, 0, price, QTY, 0, 0); // buy / limit / GTC
            calls += 1;
        }
    }
    // #16d block-end harvest: serialize each struct key ONCE (counted as block_end_ser).
    let _ = ctx.journal_mut().take_perp_delta();
    let elapsed = t0.elapsed();
    bc::disable();
    report_block(
        "rest-heavy (resting limits only)",
        elapsed,
        calls,
        &bc::snapshot(),
    );
}

/// Mixed block: resting bids + periodic IOC taker sweeps (cross the top 2 levels) + periodic
/// cancels of guaranteed-still-open deep bids. Exercises the rest, match, and cancel paths
/// against ONE ctx so maker accounts/positions, level queues and best_bid are re-touched by all
/// three paths.
#[test]
#[ignore = "block-level perf; run with --release --ignored --nocapture"]
fn perf_block_mixed() {
    use crate::storage::bench_counter as bc;
    const N_MAKERS: u64 = 4;
    const N_LEVELS: u64 = 8;
    const ROUNDS: u64 = 600;
    const SWEEP_EVERY: u64 = 20;

    let _unchecked = storage::level_check::allow_faults(); // the bench would time the checks
    let mut ctx = make_ctx();
    setup(&mut ctx);
    let makers: Vec<Address> = (1..=N_MAKERS).map(user_addr).collect();
    for &m in &makers {
        JournalTr::load_account(ctx.journal_mut(), m).unwrap();
        fund(&mut ctx, m, BIG);
    }
    let taker = ALICE;
    fund(&mut ctx, taker, BIG);

    // Deep bids (level >= 2, price <= PRICE-3*TICK) are never crossed by a sweep at PRICE-2*TICK,
    // so they stay open and are safe to cancel deterministically.
    let mut deep: Vec<([u8; 32], Address)> = Vec::new();
    bc::reset();
    bc::enable();
    let t0 = Instant::now();
    let mut calls = 0u64;
    for r in 0..ROUNDS {
        for (mi, &m) in makers.iter().enumerate() {
            let lvl = (r + mi as u64) % N_LEVELS;
            let price = PRICE - (lvl + 1) * TICK;
            bc::next_txn();
            let id = place(&mut ctx, m, 0, price, QTY, 0, 0);
            calls += 1;
            if lvl >= 2 {
                deep.push((id, m));
            }
        }
        if r % SWEEP_EVERY == SWEEP_EVERY - 1 {
            // IOC sell crossing only the top ~2 bid levels; unfilled remainder expires (no ask rests).
            bc::next_txn();
            let _ = place(&mut ctx, taker, 1, PRICE - 2 * TICK, QTY * 3, 0, 1); // sell / limit / IOC
            calls += 1;
        }
        if deep.len() > 32 {
            let (id, owner) = deep.remove(0);
            let cancel = cancelOrderCall {
                orderId: id.into(),
                marketId: MARKET_ID,
            }
            .abi_encode();
            bc::next_txn();
            run_cancel_order(&cancel, owner, &mut ctx).unwrap();
            calls += 1;
        }
    }
    // #16d block-end harvest: serialize each struct key ONCE (counted as block_end_ser).
    let _ = ctx.journal_mut().take_perp_delta();
    let elapsed = t0.elapsed();
    bc::disable();
    report_block(
        "mixed (rests + sweeps + cancels)",
        elapsed,
        calls,
        &bc::snapshot(),
    );
}

/// BBO-churn block: frequent place+cancel at exactly the best-bid and best-ask prices, NO matches,
/// only TWO price levels ever touched (the case the user asked to measure). Runs the IDENTICAL
/// workload twice against fresh ctxs — once with per-call ser/deser (`force_percall`, pre-#14/#16d)
/// and once deferred (#14 read cache + #16d block-end write serialization) — and reports the
/// execution-time SAVING (per-call wall-time − deferred wall-time).
///
/// What deferral collapses here: the per-user account / position / nonce / best-bid+ask blobs are
/// re-written on every place AND cancel (huge reuse → one ser/deser per key for the whole block);
/// each order entry is written ~twice (place + cancel) → 2→1. What it does NOT touch: the per-price
/// FIFO level queues are the raw-byte path (`store_blob`, not msgpack `save_cached`), so they
/// serialize per-op in BOTH passes and cancel out of the delta = the residual deferral can't remove
/// for this workload (catalog #21). The commitment is asserted identical across passes = byte-identity.
#[test]
#[ignore = "block-level perf; run with --release --ignored --nocapture"]
fn perf_block_bbo_churn() {
    use crate::storage::bench_counter as bc;
    const ROUNDS: u64 = 2000; // each round = place+cancel @ bid AND place+cancel @ ask (4 calls)

    let _unchecked = storage::level_check::allow_faults(); // the bench would time the checks
    let bid_px = PRICE - TICK; // best bid
    let ask_px = PRICE + TICK; // best ask (bid_px < ask_px => orders never cross => no matches)

    // One block of identical work; returns (wall-time, counter snapshot, block commitment).
    let run_block = |force_percall: bool| -> (Duration, bc::Stats, U256) {
        let mut ctx = make_ctx();
        // Set the mode BEFORE any write so the whole overlay is one representation (bytes vs
        // struct) — otherwise the first churn read of a setup-written key pays a serialize-on-read.
        bc::set_force_percall(force_percall);
        setup(&mut ctx);
        let m = user_addr(1);
        JournalTr::load_account(ctx.journal_mut(), m).unwrap();
        fund(&mut ctx, m, BIG);
        // Resting bid + ask define a stable BBO that the churn never crosses; they stay open.
        let _rest_bid = place(&mut ctx, m, 0, bid_px, QTY, 0, 0); // buy  GTC @ bid
        let _rest_ask = place(&mut ctx, m, 1, ask_px, QTY, 0, 0); // sell GTC @ ask (no bid >= ask => rests)

        bc::reset();
        bc::enable();
        let t0 = Instant::now();
        for _ in 0..ROUNDS {
            bc::next_txn();
            let b = place(&mut ctx, m, 0, bid_px, QTY, 0, 0); // rests at best bid (no ask <= bid)
            bc::next_txn();
            let cb = cancelOrderCall {
                orderId: b.into(),
                marketId: MARKET_ID,
            }
            .abi_encode();
            run_cancel_order(&cb, m, &mut ctx).unwrap();
            bc::next_txn();
            let a = place(&mut ctx, m, 1, ask_px, QTY, 0, 0); // rests at best ask (no bid >= ask)
            bc::next_txn();
            let ca = cancelOrderCall {
                orderId: a.into(),
                marketId: MARKET_ID,
            }
            .abi_encode();
            run_cancel_order(&ca, m, &mut ctx).unwrap();
        }
        // Block-end harvest INSIDE the timed region: deferred mode serializes each struct key once
        // here (block_end_ser); per-call mode drains already-serialized bytes (no ser).
        let delta = ctx.journal_mut().take_perp_delta();
        let elapsed = t0.elapsed();
        bc::disable();
        bc::set_force_percall(false);
        let commit = storage::compute_block_commitment(U256::ZERO, perp_core::PerpFork::LATEST, &delta);
        (elapsed, bc::snapshot(), commit)
    };

    let calls = ROUNDS * 4;
    let (t_off, s_off, c_off) = run_block(true);
    let (t_on, s_on, c_on) = run_block(false);

    // #16d invariant: deferral must not change the net delta → same on-trie commitment.
    assert_eq!(
        c_off, c_on,
        "force_percall changed the block commitment — deferral must be byte-identical"
    );

    let us = |d: Duration| d.as_nanos() as f64 / 1000.0 / calls as f64;
    println!(
        "PERF BLOCK bbo-churn (place+cancel @ best bid/ask, no match, 2 levels): {calls} calls / {ROUNDS} rounds"
    );
    println!(
        "  PER-CALL  ser/deser (pre-#14/#16d): {t_off:?} ({:.3} us/call)",
        us(t_off)
    );
    println!(
        "    reads {} calls / {} KiB | writes {} calls / {} KiB | block-end ser {} calls",
        s_off.read_calls,
        s_off.read_bytes / 1024,
        s_off.write_calls,
        s_off.write_bytes / 1024,
        s_off.block_end_ser_calls
    );
    println!(
        "  DEFERRED  ser/deser (#14+#16d):     {t_on:?} ({:.3} us/call)",
        us(t_on)
    );
    println!(
        "    residual byte reads {} calls / {} KiB | residual byte writes {} calls / {} KiB | block-end ser {} calls / {} KiB",
        s_on.read_calls, s_on.read_bytes / 1024, s_on.write_calls, s_on.write_bytes / 1024, s_on.block_end_ser_calls, s_on.block_end_ser_bytes / 1024
    );
    let saved = t_off.saturating_sub(t_on);
    let pct = saved.as_nanos() as f64 / (t_off.as_nanos().max(1)) as f64 * 100.0;
    println!("  SAVED by deferring ser+deser to block end: {saved:?} ({pct:.1}% of per-call execution time)");
}

/// (e): placeOrderSigned taker, single fill — ed25519 verify path.
/// Signatures are pre-generated OUTSIDE the timed loop so only the
/// precompile-side cost (decode, api-key load, recvWindow, verify_strict,
/// keccak(sig) orderId, duplicate check, the burn and the seen log's GC,
/// matching) is measured. Compare the taker leg against perf_match_single_fill's
/// direct taker to isolate the signed-path overhead.
///
/// Re-baselined with the seen log (TS-1, 2026-11-29, release, one pinned core):
/// ~75 µs per signed taker against ~14.4 µs direct, so ~61 µs of signed path,
/// most of it `verify_strict` (~47 µs). Before the seen log the same run read
/// ~214 µs: its 5,500 signatures (one frozen clock, no tx boundary) all landed
/// in ONE seen-signature bucket, which every burn unpacked, re-packed and
/// re-stored whole (and the sticky list cloned), so the bench measured that
/// bucket rather than the signed path.
#[test]
#[ignore = "perf baseline; run with --release --ignored --nocapture"]
fn perf_match_single_fill_signed() {
    use ed25519_dalek::{Signer, SigningKey};

    let mut ctx = make_ctx();
    setup(&mut ctx);
    fund(&mut ctx, ALICE, BIG);
    fund(&mut ctx, BOB, BIG);

    let sk = SigningKey::from_bytes(&[7u8; 32]);
    storage::save_api_key(
        &mut ctx,
        ALICE,
        0,
        ApiKey::legacy(sk.verifying_key().to_bytes(), 0),
    )
    .unwrap();

    let block_ts: u64 = 1; // BlockEnv::default() timestamp
    let recv_window: u64 = 60;
    let warmup = 500u64;
    let iters = 5_000u64;

    // Pre-generate one uniquely-signed input per iteration (unique
    // clientOrderId => unique signature => unique orderId).
    let signed_inputs: Vec<Vec<u8>> = (0..(warmup + iters))
        .map(|i| {
            let mut client_id = [0u8; 16];
            client_id[8..].copy_from_slice(&i.to_be_bytes());
            // The canonical message, layout from run_place_order_signed.
            let mut msg = [0u8; 105];
            let mut c = crate::account::signing::write_signed_header(
                &mut msg,
                b"perpdex_v1_order",
                TEST_CHAIN_ID,
            );
            c = crate::account::signing::put(&mut msg, c, &ALICE.as_slice());
            c = crate::account::signing::put(&mut msg, c, &MARKET_ID.to_be_bytes());
            c = crate::account::signing::put(&mut msg, c, &[0]);
            c = crate::account::signing::put(&mut msg, c, &PRICE.to_be_bytes());
            c = crate::account::signing::put(&mut msg, c, &QTY.to_be_bytes());
            c = crate::account::signing::put(&mut msg, c, &[0]);
            c = crate::account::signing::put(&mut msg, c, &[0]);
            c = crate::account::signing::put(&mut msg, c, &client_id);
            c = crate::account::signing::put(&mut msg, c, &block_ts.to_be_bytes());
            c = crate::account::signing::put(&mut msg, c, &recv_window.to_be_bytes());
            c = crate::account::signing::put(&mut msg, c, &[0, 0]); // keyId, flags
            assert_eq!(c, msg.len());
            let sig = sk.sign(&msg);
            placeOrderSignedCall {
                account: ALICE,
                marketId: MARKET_ID,
                side: 0,
                price: PRICE,
                quantity: QTY,
                orderType: 0,
                tif: 0,
                clientOrderId: FixedBytes(client_id),
                timestamp: block_ts,
                recvWindow: recv_window,
                keyId: 0,
                signature: sig.to_bytes().to_vec().into(),
                                flags: 0,
            }
            .abi_encode()
        })
        .collect();

    let maker = place_input(1, PRICE, QTY, 0, 0);
    let mut t_taker = Duration::ZERO;

    for (i, signed) in signed_inputs.iter().enumerate() {
        run_place_order(&maker, BOB, &mut ctx).unwrap(); // untimed maker rest
        let timed = (i as u64) >= warmup;
        let t0 = Instant::now();
        run_place_order_signed(signed, &mut ctx).unwrap();
        if timed {
            t_taker += t0.elapsed();
        }
    }
    report("placeOrderSigned taker, 1 fill (ed25519)", t_taker, iters);
}

/// (f): updateIndexPrice — oracle hot path. Timestamp advances by the
/// market's price_update_interval (15s) per call so every call does full
/// work (stale updates short-circuit). Test market has funding_interval=0,
/// so premium-index accumulation is skipped in the base variant; the
/// `_with_funding` variant enables it (production-like).
#[test]
#[ignore = "perf baseline; run with --release --ignored --nocapture"]
fn perf_update_index_price() {
    let mut ctx = make_ctx();
    setup(&mut ctx);
    run_update_index_price_loop(&mut ctx, "updateIndexPrice (funding_interval=0)");
}

#[test]
#[ignore = "perf baseline; run with --release --ignored --nocapture"]
fn perf_update_index_price_with_funding() {
    let mut ctx = make_ctx();
    setup(&mut ctx);
    // Same market but with funding enabled (premium-index accumulation
    // every update + funding-rate computation every 3600/15 = 240 updates).
    crate::tests::save_live_market(
        &mut ctx,
        &Market {
            market_id: MARKET_ID,
            base_decimals: 8,
            price_decimals: 9,
            tick_size: TICK,
            step_size: QTY,
            min_quantity: QTY,
            max_quantity: QTY * 1_000,
            max_price: PRICE * 1_000,
            price_update_interval: 15,
            status: 0,
            funding_interval: 3_600,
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
    run_update_index_price_loop(
        &mut ctx,
        "updateIndexPrice (funding_interval=3600, premium accumulation)",
    );
}

fn run_update_index_price_loop(ctx: &mut TestCtx, label: &str) {
    // Oracle-only price pushes (v44 V2b): the loop pushes as ADMIN, so it is the oracle too.
    storage::save_oracle(ctx, ADMIN).unwrap();
    let warmup = 1_000u64;
    let iters = 20_000u64;
    let mut ts = 15u64;
    let mut t = Duration::ZERO;

    for i in 0..(warmup + iters) {
        let input = updateIndexPriceCall {
            marketId: MARKET_ID,
            indexPrice: PRICE,
            timestamp: ts,
        }
        .abi_encode();
        // The block clock follows the feed, so the stamp is inside MAX_ORACLE_FUTURE_SKEW_SECS.
        ctx.block.timestamp = U256::from(ts);
        ts += 15;
        let timed = i >= warmup;
        let t0 = Instant::now();
        run_update_index_price(&input, ADMIN, ctx).unwrap();
        if timed {
            t += t0.elapsed();
        }
    }
    report(label, t, iters);
}

/// Micro: raw keccak256 cost on this machine, by input size. Sizes map to
/// hot-path uses: 32 B ≈ key-derivation input, 71 B = 64+7 scalar-blob fold
/// preimage, 136 B = exactly one keccak rate block, 219 B = 64+155 Order
/// fold, 584 B = 64+520 PriceBasisWindow fold (largest hot fold), 4 KiB =
/// long-string reference for batched-fold designs.
#[test]
#[ignore = "perf measurement: cargo test --release perf_ -- --ignored --nocapture"]
fn perf_keccak256_by_size() {
    use std::hint::black_box;
    for &(size, iters) in &[
        (32usize, 2_000_000u64),
        (71, 2_000_000),
        (136, 2_000_000),
        (219, 1_000_000),
        (584, 1_000_000),
        (4096, 200_000),
    ] {
        let buf = vec![0xA5u8; size];
        for _ in 0..10_000 {
            black_box(primitives::keccak256(black_box(&buf[..])));
        }
        let t0 = Instant::now();
        for _ in 0..iters {
            black_box(primitives::keccak256(black_box(&buf[..])));
        }
        report(&format!("keccak256 over {size} B"), t0.elapsed(), iters);
    }
}

/// Micro: BLAKE3 vs keccak256 at the same sizes, to justify #24 (the commitment
/// hash swap). The commitment now hashes a per-call framed log (C_prev 32B +
/// 1 ver byte + Σ framed writes), so the relevant sizes are the larger ones.
#[test]
#[ignore = "perf measurement: cargo test --release perf_ -- --ignored --nocapture"]
fn perf_blake3_by_size() {
    use std::hint::black_box;
    for &(size, iters) in &[
        (32usize, 2_000_000u64),
        (71, 2_000_000),
        (136, 2_000_000),
        (219, 1_000_000),
        (584, 1_000_000),
        (4096, 200_000),
    ] {
        let buf = vec![0xA5u8; size];
        for _ in 0..10_000 {
            black_box(blake3::hash(black_box(&buf[..])));
        }
        let t0 = Instant::now();
        for _ in 0..iters {
            black_box(blake3::hash(black_box(&buf[..])));
        }
        report(&format!("blake3 over {size} B"), t0.elapsed(), iters);
    }
}

// ── Tx-framed benches: the T3 undo-log A/B gate ─────────────────────────────────────────────
//
// Every call below goes through `run_perp_dex_call` framed exactly like the revm handler runs it
// (journal checkpoint, call, commit/revert, `commit_tx`) with a block boundary every
// `PERP_TX_BLOCK` (default 400) calls over a committed store — see `crate::tests::tx_frame`. The
// `perf_block_*` benches above call handlers directly with no shell, checkpoint or tx boundary,
// so they cannot see a per-call savepoint or a per-tx undo release; do not gate T3 on them.
//
// Gated (median(B)/median(A) <= 1.05): bbo_churn, rest_heavy, mixed, mm_cap_churn. Reported only:
// batch, signed, and `risk::tests::perf_tx::perf_tx_update_index_liq`.
//
// `cargo test -p perp-engine --release --lib perf_tx_ -- --ignored --nocapture --test-threads=1`
// (`PERP_TX_SMOKE=1` for a ~20x smaller debug smoke run).

/// A tx-perf maker address (clear of the precompile range and the named actors).
fn tx_maker(i: u64) -> Address {
    user_addr(0x0001_0000 + i)
}

/// A [`TxCtx`] with the default market, ALICE and BOB funded `BIG`, every `makers` funded `BIG`,
/// the setup committed as its own tx and harvested into the committed store — so the timed calls
/// start from a block start and cold-fill like chain execution does.
fn tx_world(makers: &[Address]) -> TxCtx {
    let mut accounts = vec![ALICE, BOB, CAROL, ADMIN];
    accounts.extend_from_slice(makers);
    let mut ctx = txf::make_tx_ctx(&accounts);
    setup_on(&mut ctx);
    // The signed benches run the clock on without an oracle: a mark window far ahead keeps the
    // stale-price guard (v46 C) from refusing their calls.
    let market = (*storage::load_market_ref(&mut ctx, MARKET_ID).unwrap().unwrap()).clone();
    storage::save_market(&mut ctx, &Market { mark_ts: u64::MAX, ..market }).unwrap();
    fund_on(&mut ctx, ALICE, BIG);
    fund_on(&mut ctx, BOB, BIG);
    for &m in makers {
        fund_on(&mut ctx, m, BIG);
    }
    ctx.journal_mut().commit_tx();
    txf::end_block(&mut ctx);
    ctx
}

fn cancel_input(id: [u8; 32]) -> Vec<u8> {
    cancelOrderCall { orderId: id.into(), marketId: MARKET_ID }.abi_encode()
}

/// The ids of the `OrderPlaced` events in `logs`, in emission order.
fn placed_ids(logs: &[primitives::Log]) -> Vec<[u8; 32]> {
    logs.iter()
        .filter(|l| l.data.topics().first() == Some(&OrderPlaced::SIGNATURE_HASH))
        .map(|l| OrderPlaced::decode_raw_log(l.data.topics(), &l.data.data).unwrap().orderId.0)
        .collect()
}

/// `perf_block_bbo_churn`'s workload through the shell: one maker holds a resting bid and ask
/// (never crossing) and churns place+cancel at exactly those two prices — no match, two levels.
#[test]
#[ignore = "T3 A/B tx-framed perf; run with --release --ignored --nocapture"]
fn perf_tx_bbo_churn() {
    let rounds = txf::size(10_000, 5); // 4 calls per round
    let m = tx_maker(1);
    let mut ctx = tx_world(&[m]);
    let (bid_px, ask_px) = (PRICE - TICK, PRICE + TICK);
    let (bid, ask) = (place_input(0, bid_px, QTY, 0, 0), place_input(1, ask_px, QTY, 0, 0));
    let mut seed = TxFramer::new(0);
    seed.call_ok(&mut ctx, m, &bid);
    seed.call_ok(&mut ctx, m, &ask);
    txf::end_block(&mut ctx);

    let mut f = TxFramer::new(txf::block_calls());
    for _ in 0..rounds {
        let (o, _) = f.call_blk(&mut ctx, m, &bid);
        f.call_blk(&mut ctx, m, &cancel_input(order_id(&o)));
        let (o, _) = f.call_blk(&mut ctx, m, &ask);
        f.call_blk(&mut ctx, m, &cancel_input(order_id(&o)));
    }
    f.finish(&mut ctx);
    f.report("bbo_churn (place+cancel @ best bid/ask, no match, 2 levels)");
}

/// Not a bench — the property the T3 perf fallback (field-level undo records) exists for: the
/// order path's per-call writes of the account (the nonce bump), the position (the resting-order
/// aggregates) and the market's hot scalars (the best bid) mutate the resident value IN PLACE and
/// record only what they change, so once a block has lifted the committed values (the first
/// write's copy-on-write) no place or cancel copies those structs again. A whole-value snapshot
/// holding a second `Arc` would copy each of them on every call (and free the copy at
/// `commit_tx`), moving every address below.
#[test]
fn the_order_path_mutates_the_account_position_and_hot_scalars_in_place() {
    use context::JournalTr;
    use perp_core::typed_store::TypedPerpStore;

    fn addrs(ctx: &mut TxCtx, m: Address) -> [*const (); 3] {
        let live = ctx.journal_mut().perp_live_get_mut().expect("the live store is installed");
        let ts = live.as_any_mut().downcast_mut::<TypedPerpStore>().unwrap();
        [
            ts.account(m).hit().unwrap() as *const _ as *const (),
            ts.position(m, MARKET_ID).hit().unwrap() as *const _ as *const (),
            ts.market_hot(MARKET_ID).hit().unwrap() as *const _ as *const (),
        ]
    }
    let m = tx_maker(1);
    let mut ctx = tx_world(&[m]);
    let mut f = TxFramer::new(0);
    // The only bid, so each placement sets the best bid and each cancel clears it.
    let bid = place_input(0, PRICE - TICK, QTY, 0, 0);
    let (o, _) = f.call_ok(&mut ctx, m, &bid);
    f.call_ok(&mut ctx, m, &cancel_input(order_id(&o)));
    let lifted = addrs(&mut ctx, m);
    let nonce = storage::load_user_nonce(&mut ctx, m).unwrap();
    // Checked after EVERY call: a copy made and freed in one call can land back on the freed
    // address in the next (the allocator reuses it), but never while the original is resident.
    for _ in 0..3 {
        let (o, _) = f.call_ok(&mut ctx, m, &bid);
        assert_eq!(storage::load_best_bid(&mut ctx, MARKET_ID).unwrap(), PRICE - TICK);
        assert_eq!(addrs(&mut ctx, m), lifted, "a placement copied a struct");
        f.call_ok(&mut ctx, m, &cancel_input(order_id(&o)));
        assert_eq!(addrs(&mut ctx, m), lifted, "a cancel copied a struct");
    }
    assert_eq!(storage::load_user_nonce(&mut ctx, m).unwrap(), nonce + 3, "the writes landed");
    assert_eq!(storage::load_best_bid(&mut ctx, MARKET_ID).unwrap(), 0);
}

/// Resting-only flow: 64 makers post GTC buys across an 8-level band below `PRICE` (no asks, so
/// every buy rests). 120 rounds keep each maker at 120 open orders, inside the 200-order cap that
/// `perf_block_rest_heavy`'s 500-per-maker shape now trips — so the workload scales by MAKERS.
#[test]
#[ignore = "T3 A/B tx-framed perf; run with --release --ignored --nocapture"]
fn perf_tx_rest_heavy() {
    const N_LEVELS: u64 = 8;
    let n_makers = txf::size(64, 4);
    let rounds: u64 = if txf::smoke() { 6 } else { 120 };
    let makers: Vec<Address> = (1..=n_makers).map(tx_maker).collect();
    let mut ctx = tx_world(&makers);
    let mut f = TxFramer::new(txf::block_calls());
    for r in 0..rounds {
        for (mi, &m) in makers.iter().enumerate() {
            let lvl = (r + mi as u64) % N_LEVELS;
            f.call_blk(&mut ctx, m, &place_input(0, PRICE - (lvl + 1) * TICK, QTY, 0, 0));
        }
    }
    f.finish(&mut ctx);
    f.report(&format!("rest_heavy ({n_makers} makers x {rounds} GTC buys over 8 levels, all rest)"));
}

/// Mixed flow: makers rest bids over 8 levels; every 20 rounds ALICE's IOC sell sweeps exactly the
/// orders resting on the top two levels (multi-fill match); the deep bids are cancelled FIFO
/// whenever more than 32 are open. Every account stays far inside the open-order cap.
#[test]
#[ignore = "T3 A/B tx-framed perf; run with --release --ignored --nocapture"]
fn perf_tx_mixed() {
    const N_MAKERS: u64 = 4;
    const N_LEVELS: u64 = 8;
    const SWEEP_EVERY: u64 = 20;
    const MAX_DEEP: usize = 32;
    let rounds = txf::size(3_000, 40);
    let makers: Vec<Address> = (1..=N_MAKERS).map(tx_maker).collect();
    let mut ctx = tx_world(&makers);
    let mut f = TxFramer::new(txf::block_calls());
    // Shallow = levels 0/1 (PRICE-TICK, PRICE-2*TICK): swept. Deep = level >= 2: never crossed by
    // a sweep limited at PRICE-2*TICK, so they stay open until cancelled.
    let mut shallow = 0u64;
    let mut deep: std::collections::VecDeque<([u8; 32], Address)> = Default::default();
    for r in 0..rounds {
        for (mi, &m) in makers.iter().enumerate() {
            let lvl = (r + mi as u64) % N_LEVELS;
            let (o, _) =
                f.call_blk(&mut ctx, m, &place_input(0, PRICE - (lvl + 1) * TICK, QTY, 0, 0));
            if lvl >= 2 {
                deep.push_back((order_id(&o), m));
            } else {
                shallow += 1;
            }
        }
        if r % SWEEP_EVERY == SWEEP_EVERY - 1 && shallow > 0 {
            // IOC sell for exactly the shallow volume: fills every top-two-level bid, nothing deeper.
            let (_, logs) = f.call_blk(
                &mut ctx,
                ALICE,
                &place_input(1, PRICE - 2 * TICK, QTY * shallow, 0, 1),
            );
            let trades = logs
                .iter()
                .filter(|l| l.data.topics().first() == Some(&crate::interface::IPerpDex::Trade::SIGNATURE_HASH))
                .count() as u64;
            assert_eq!(trades, shallow, "the sweep must fill exactly the shallow bids");
            shallow = 0;
        }
        while deep.len() > MAX_DEEP {
            let (id, owner) = deep.pop_front().unwrap();
            f.call_blk(&mut ctx, owner, &cancel_input(id));
        }
    }
    f.finish(&mut ctx);
    f.report("mixed (rests + IOC sweeps + FIFO cancels)");
}

/// One market maker AT the 200-order per-market cap doing cancel-oldest + place-new: every call
/// edits a 200-entry order list (binary-search remove / partition-point insert) — the list-op
/// stress that shows whether an undo records the list op or snapshots the list.
#[test]
#[ignore = "T3 A/B tx-framed perf; run with --release --ignored --nocapture"]
fn perf_tx_mm_cap_churn() {
    use crate::trading::algo::MAX_OPEN_ORDERS_PER_MARKET;
    const LEVELS: u64 = 50;
    let cap = MAX_OPEN_ORDERS_PER_MARKET as u64;
    let rounds = txf::size(10_000, 10); // 2 calls per round
    let mm = tx_maker(1);
    let mut ctx = tx_world(&[mm]);
    let price = |i: u64| PRICE - (1 + i % LEVELS) * TICK;
    let mut open: std::collections::VecDeque<[u8; 32]> = Default::default();
    let mut seed = TxFramer::new(0);
    for i in 0..cap {
        let (o, _) = seed.call_ok(&mut ctx, mm, &place_input(0, price(i), QTY, 0, 0));
        open.push_back(order_id(&o));
    }
    let (o, _) = seed.call(&mut ctx, mm, &place_input(0, price(0), QTY, 0, 0));
    assert!(
        o.reverted && txf::reason(&o).contains("max open orders"),
        "the maker must sit exactly at the cap"
    );
    txf::end_block(&mut ctx);

    let mut f = TxFramer::new(txf::block_calls());
    for j in 0..rounds {
        let oldest = open.pop_front().unwrap();
        f.call_blk(&mut ctx, mm, &cancel_input(oldest));
        let (o, _) = f.call_blk(&mut ctx, mm, &place_input(0, price(cap + j), QTY, 0, 0));
        open.push_back(order_id(&o));
    }
    f.finish(&mut ctx);
    f.report("mm_cap_churn (MM at the 200 cap: cancel-oldest + place-new)");
}

/// batchPlaceOrders of 20 PostOnly buys, then batchCancelOrders of those 20 — the batch
/// working-set path.
#[test]
#[ignore = "T3 A/B tx-framed perf; run with --release --ignored --nocapture"]
fn perf_tx_batch() {
    const N: u64 = 20;
    let rounds = txf::size(1_000, 3); // 2 calls per round
    let actor = tx_maker(1);
    let mut ctx = tx_world(&[actor]);
    let place = batchPlaceOrdersCall {
        orders: (0..N)
            .map(|i| PlaceItem {
                marketId: MARKET_ID,
                side: 0,
                price: PRICE - (1 + i) * TICK,
                quantity: QTY,
                orderType: 0,
                tif: 3, // PostOnly
                clientOrderId: FixedBytes::default(),
                flags: 0,
            })
            .collect(),
    }
    .abi_encode();
    let mut f = TxFramer::new(txf::block_calls());
    for _ in 0..rounds {
        let (_, logs) = f.call_blk(&mut ctx, actor, &place);
        let ids = placed_ids(&logs);
        assert_eq!(ids.len() as u64, N, "every batch item must rest");
        let cancel = batchCancelOrdersCall { orderIds: ids.iter().map(|id| (*id).into()).collect() }
            .abi_encode();
        f.call_blk(&mut ctx, actor, &cancel);
    }
    f.finish(&mut ctx);
    assert!(
        storage::load_buy_orders_ref(&mut ctx, actor, MARKET_ID).unwrap().is_empty(),
        "every batch cancel must have cleared the batch it follows"
    );
    f.report("batch (batchPlace 20 + batchCancel 20)");
}

/// placeOrderSigned (the sticky replay-guard path): ALICE's signed GTC buy fills BOB's resting
/// sell. Signatures are made outside the timed region. The block clock advances one seen-bucket
/// width (15 s) per block, so the seen log rolls a page per block and its GC collects them. The
/// step is kept for A/B continuity: the per-bucket index the seen log replaced re-packed its whole
/// bucket on every burn, which drowned the call on a frozen clock; the seen log's cost is flat
/// either way (`perf_seen_log_*` measure it at the 50 blocks/s cadence).
#[test]
#[ignore = "T3 A/B tx-framed perf; run with --release --ignored --nocapture"]
fn perf_tx_signed() {
    use ed25519_dalek::{Signer, SigningKey};
    use crate::account::signing::{put, write_signed_header};
    let iters = txf::size(2_000, 10); // 2 calls per iteration (maker rest + signed taker)
    let mut ctx = tx_world(&[]);
    let sk = SigningKey::from_bytes(&[7u8; 32]);
    storage::save_api_key(
        &mut ctx,
        ALICE,
        0,
        ApiKey::legacy(sk.verifying_key().to_bytes(), 0),
    )
    .unwrap();
    ctx.journal_mut().commit_tx();
    txf::end_block(&mut ctx);

    let block = txf::block_calls();
    let recv_window: u64 = 60;
    let maker = place_input(1, PRICE, QTY, 0, 0);
    let mut m = TxFramer::new(0);
    // `block` is only reported here: the boundary below counts BOTH legs' calls.
    let mut f = TxFramer::new(block);
    f.ts_step = crate::storage::SEEN_BUCKET_WIDTH_SECS;
    let mut since_block = 0u64;
    for i in 0..iters {
        m.call_ok(&mut ctx, BOB, &maker);
        // Sign for the CURRENT block clock (untimed).
        let ts: u64 = ctx.block.timestamp.saturating_to();
        let mut client_id = [0u8; 16];
        client_id[8..].copy_from_slice(&i.to_be_bytes());
        let mut msg = [0u8; 105];
        let mut c = write_signed_header(&mut msg, b"perpdex_v1_order", PerpHost::chain_id(&ctx));
        c = put(&mut msg, c, ALICE.as_slice());
        c = put(&mut msg, c, &MARKET_ID.to_be_bytes());
        c = put(&mut msg, c, &[0]); // side: buy
        c = put(&mut msg, c, &PRICE.to_be_bytes());
        c = put(&mut msg, c, &QTY.to_be_bytes());
        c = put(&mut msg, c, &[0, 0]); // orderType limit, tif GTC
        c = put(&mut msg, c, &client_id);
        c = put(&mut msg, c, &ts.to_be_bytes());
        c = put(&mut msg, c, &recv_window.to_be_bytes());
        c = put(&mut msg, c, &[0, 0]); // keyId, flags
        assert_eq!(c, msg.len());
        let input = placeOrderSignedCall {
            account: ALICE,
            marketId: MARKET_ID,
            side: 0,
            price: PRICE,
            quantity: QTY,
            orderType: 0,
            tif: 0,
            clientOrderId: FixedBytes(client_id),
            timestamp: ts,
            recvWindow: recv_window,
            keyId: 0,
            flags: 0,
            signature: sk.sign(&msg).to_bytes().to_vec().into(),
        }
        .abi_encode();
        f.call_ok(&mut ctx, ALICE, &input);
        since_block += 2;
        if since_block >= block && block > 0 {
            f.end_block(&mut ctx);
            since_block = 0;
        }
    }
    if since_block > 0 {
        f.end_block(&mut ctx);
    }
    m.report("signed_maker (BOB's resting sell before each signed taker)");
    f.report("signed (placeOrderSigned taker, 1 fill, sticky burn)");
}

// ── The signed-call replay guard at gravity cadence (TS-1) ──────────────────────────────────
//
// A gravity chain seals ~50 blocks per second of block clock — 750 blocks per 15 s seen bucket —
// and every signed call burns one replay marker and runs the guard's GC. These two benches drive
// that cadence with `k` signed calls per block and report, per `k`:
//
// * per signed call: mean / p50 / p99 / max time — the storage bench times
//   `mark_signature_seen` + the GC + `commit_tx` on the standalone host, the call bench the whole
//   framed call (shell, journal, ed25519 `verify_strict` included);
// * per block: the replay guard's DIRTY BYTES in the block delta — Σ (36 + len) over the guard's
//   keys (`keys::is_replay_guard_key`; 36 = the key and its u32 length frame in the commitment
//   preimage) — its key and delete counts, and the time of the block commitment fold
//   (`compute_block_commitment` over the whole delta; the call bench also times
//   `take_perp_delta`);
//
// each over ALL blocks and over the GC-ACTIVE window alone (bucket index >= 7: the GC has been
// dropping markers for a full bucket by then), which is the steady state. The guard's families
// are matched by the predicate, so the same source measures any layout of the guard.
//
// `cargo test -p perp-engine --release --lib perf_seen_log -- --ignored --nocapture
// --test-threads=1`. Knobs: `PERF_SEEN_K` (comma list, default `1,10,100`), `PERF_SEEN_BUCKETS`
// (storage bench, default 14), `PERF_SEEN_BLOCKS` (call bench, default 6000 = 8 buckets),
// `PERF_SEEN_SPREAD=1` (storage bench: one more `k = 10` run, each sig_ts uniform over
// [T − 60, T + 5]). The names keep clear of the `perf_tx_` filter of the T3 gate runs.

/// Blocks per second of block clock on a gravity chain.
const SEEN_BPS: u64 = 50;
/// First bucket index of the GC-active (steady-state) window.
const SEEN_STEADY_BUCKET: u64 = 7;

fn seen_env_u64(var: &str, default: u64) -> u64 {
    std::env::var(var).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

/// `PERF_SEEN_K`: the signed calls per block to run, in order.
fn seen_ks() -> Vec<u64> {
    std::env::var("PERF_SEEN_K")
        .ok()
        .map(|s| s.split(',').map(|x| x.trim().parse().expect("PERF_SEEN_K: a comma list of u64")).collect())
        .unwrap_or_else(|| vec![1, 10, 100])
}

/// A bucket-aligned block clock to start from.
fn seen_t0() -> u64 {
    let t = 1_700_000_010u64;
    t - t % storage::SEEN_BUCKET_WIDTH_SECS
}

/// One signed call's seen-signature GC on the standalone host, on the host's block clock.
fn seen_gc(h: &mut crate::host::InMemoryHost) {
    storage::gc_seen_buckets(h).unwrap();
}

/// Samples, summarised as `(mean, p50, p99, max)`.
#[derive(Default)]
struct SeenStat(Vec<u64>);

impl SeenStat {
    fn push(&mut self, v: u64) {
        self.0.push(v);
    }

    fn summary(&mut self) -> (f64, u64, u64, u64) {
        if self.0.is_empty() {
            return (0.0, 0, 0, 0);
        }
        self.0.sort_unstable();
        let at = |p: f64| self.0[((self.0.len() - 1) as f64 * p).round() as usize];
        let mean = self.0.iter().sum::<u64>() as f64 / self.0.len() as f64;
        (mean, at(0.5), at(0.99), at(1.0))
    }
}

/// The replay guard's share of a block delta: `(dirty bytes, keys, deletes)`.
fn seen_guard_share(delta: &context_interface::journaled_state::PerpDelta) -> (u64, u64, u64) {
    let (mut bytes, mut keys, mut dels) = (0, 0, 0);
    for (k, e) in delta.iter() {
        if storage::keys::is_replay_guard_key(k) {
            bytes += 36 + e.bytes.len() as u64;
            keys += 1;
            dels += e.bytes.is_empty() as u64;
        }
    }
    (bytes, keys, dels)
}

/// The storage-level bench: `PERF_SEEN_K` signed burns per block on the standalone host, each
/// `mark_signature_seen` + GC + `commit_tx`, for `PERF_SEEN_BUCKETS` buckets.
#[test]
#[ignore = "TS-1 seen-log bench; run with --release --ignored --nocapture --test-threads=1"]
fn perf_seen_log_storage() {
    let buckets = seen_env_u64("PERF_SEEN_BUCKETS", 14);
    for k in seen_ks() {
        seen_storage_run(k, buckets, false);
    }
    if seen_env_u64("PERF_SEEN_SPREAD", 0) == 1 {
        seen_storage_run(10, buckets, true);
    }
}

fn seen_storage_run(k: u64, buckets: u64, spread: bool) {
    let w = storage::SEEN_BUCKET_WIDTH_SECS;
    let t0 = seen_t0();
    let mut h = crate::host::InMemoryHost::new(t0);
    let blocks = buckets * w * SEEN_BPS;
    let steady_from = SEEN_STEADY_BUCKET * w * SEEN_BPS;
    // [all blocks, the GC-active window]
    let mut call: [SeenStat; 2] = Default::default();
    let mut bytes: [SeenStat; 2] = Default::default();
    let mut fold: [SeenStat; 2] = Default::default();
    let (mut keys_ss, mut dels_ss) = (SeenStat::default(), SeenStat::default());
    let mut c = U256::ZERO;
    let mut i = 0u64;
    let mut rng = 0x9E37_79B9_7F4A_7C15u64;
    let wall = Instant::now();
    for b in 0..blocks {
        h.now = t0 + b / SEEN_BPS;
        let steady = b >= steady_from;
        for _ in 0..k {
            i += 1;
            let sig = primitives::keccak256(i.to_be_bytes()).0;
            let sig_ts = if spread {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                h.now - 60 + rng % 66
            } else {
                h.now
            };
            let t = Instant::now();
            storage::mark_signature_seen(&mut h, &sig, sig_ts).unwrap();
            seen_gc(&mut h);
            h.commit_tx();
            let ns = t.elapsed().as_nanos() as u64;
            call[0].push(ns);
            if steady {
                call[1].push(ns);
            }
        }
        let delta = h.end_block();
        let (gb, gk, gd) = seen_guard_share(&delta);
        let t = Instant::now();
        c = storage::compute_block_commitment(c, perp_core::PerpFork::LATEST, &delta);
        let f = t.elapsed().as_nanos() as u64;
        bytes[0].push(gb);
        fold[0].push(f);
        if steady {
            bytes[1].push(gb);
            fold[1].push(f);
            keys_ss.push(gk);
            dels_ss.push(gd);
        }
    }
    let wall = wall.elapsed().as_secs_f64();
    let live_guard = h.committed.keys().filter(|k| storage::keys::is_replay_guard_key(k)).count();
    let live_markers = h.committed.keys().filter(|k| &k.0[..4] == b"seen").count();
    let (keys_mean, ..) = keys_ss.summary();
    let (dels_mean, ..) = dels_ss.summary();
    println!("PERF SEEN storage k={k} spread={spread} buckets={buckets} calls={i} wall={wall:.1}s");
    let mut line = format!("PERF_SEEN_STORAGE k={k} spread={spread} buckets={buckets}");
    for (x, name) in [(0usize, "all"), (1, "ss")] {
        let (cm, c50, c99, cmax) = call[x].summary();
        let (bm, b50, _, bmax) = bytes[x].summary();
        let (fm, _, _, fmax) = fold[x].summary();
        println!(
            "  {:<6} call ns mean={cm:.0} p50={c50} p99={c99} max={cmax} | guard bytes/block \
             mean={bm:.0} p50={b50} max={bmax} | fold us/block mean={:.2} max={:.1}",
            if x == 0 { "ALL" } else { "STEADY" },
            fm / 1e3,
            fmax as f64 / 1e3
        );
        line += &format!(
            " {name}_call_mean_ns={cm:.0} {name}_call_p99_ns={c99} {name}_call_max_ns={cmax} \
             {name}_bytes_mean={bm:.0} {name}_bytes_max={bmax} {name}_fold_mean_us={:.3} \
             {name}_fold_max_us={:.1}",
            fm / 1e3,
            fmax as f64 / 1e3
        );
    }
    println!(
        "  STEADY guard keys/block={keys_mean:.1} deletes/block={dels_mean:.1} | live guard \
         keys={live_guard} live markers={live_markers} final C={c:#x}"
    );
    println!("{line} ss_deletes_per_block={dels_mean:.1} live_markers={live_markers}");
}

/// The call-level bench: `PERF_SEEN_K` signed calls per block through the shell, the journal and
/// ed25519 on a committed store, for `PERF_SEEN_BLOCKS` blocks. Half the calls are
/// `setLeverageSigned` (they succeed), half `cancelOrderSigned` of an unknown order (refused AFTER
/// the sticky burn, so the shell's rollback re-applies the guard's writes). `recvWindow = 1000 +
/// n` makes every signature fresh while the window stays the 60 s cap.
#[test]
#[ignore = "TS-1 seen-log bench; run with --release --ignored --nocapture --test-threads=1"]
fn perf_seen_log_signed_calls() {
    let blocks = seen_env_u64("PERF_SEEN_BLOCKS", 6_000);
    for k in seen_ks() {
        seen_calls_run(k, blocks);
    }
}

fn seen_calls_run(k: u64, blocks: u64) {
    use crate::account::signing::{put, write_signed_header};
    use crate::interface::IPerpDex::{cancelOrderSignedCall, setLeverageSignedCall};
    use ed25519_dalek::{Signer, SigningKey};

    let w = storage::SEEN_BUCKET_WIDTH_SECS;
    let mut ctx = tx_world(&[]);
    let sk = SigningKey::from_bytes(&[7u8; 32]);
    storage::save_api_key(
        &mut ctx,
        ALICE,
        0,
        ApiKey::legacy(sk.verifying_key().to_bytes(), 0),
    )
    .unwrap();
    ctx.journal_mut().commit_tx();
    txf::end_block(&mut ctx);
    let chain = PerpHost::chain_id(&ctx);
    let t0 = seen_t0();
    let steady_from = SEEN_STEADY_BUCKET * w * SEEN_BPS;
    // [warm-up, the GC-active window], per leg and per block series.
    let mut lev = [TxFramer::new(0), TxFramer::new(0)];
    let mut can = [TxFramer::new(0), TxFramer::new(0)];
    let mut bytes: [SeenStat; 2] = Default::default();
    let mut take: [SeenStat; 2] = Default::default();
    let mut fold: [SeenStat; 2] = Default::default();
    let mut c_prev = U256::ZERO;
    let mut n = 0u64;
    let wall = Instant::now();
    for b in 0..blocks {
        let ts = t0 + b / SEEN_BPS;
        ctx.block.timestamp = U256::from(ts);
        let s = (b >= steady_from) as usize;
        for j in 0..k {
            n += 1;
            let recv = 1_000 + n;
            if j % 2 == 0 {
                let leverage = 2 + n % 2;
                let mut msg = [0u8; 80];
                let mut c = write_signed_header(&mut msg, b"perpdex_v1_leverage", chain);
                c = put(&mut msg, c, ALICE.as_slice());
                c = put(&mut msg, c, &MARKET_ID.to_be_bytes());
                c = put(&mut msg, c, &leverage.to_be_bytes());
                c = put(&mut msg, c, &ts.to_be_bytes());
                c = put(&mut msg, c, &recv.to_be_bytes());
                c = put(&mut msg, c, &[0]);
                assert_eq!(c, msg.len());
                let input = setLeverageSignedCall {
                    account: ALICE,
                    marketId: MARKET_ID,
                    leverage,
                    timestamp: ts,
                    recvWindow: recv,
                    keyId: 0,
                    signature: sk.sign(&msg).to_bytes().to_vec().into(),
                }
                .abi_encode();
                lev[s].call_ok(&mut ctx, BOB, &input);
            } else {
                let oid = [0x77u8; 32];
                let mut msg = [0u8; 102];
                let mut c = write_signed_header(&mut msg, b"perpdex_v1_cancel", chain);
                c = put(&mut msg, c, ALICE.as_slice());
                c = put(&mut msg, c, &oid);
                c = put(&mut msg, c, &MARKET_ID.to_be_bytes());
                c = put(&mut msg, c, &ts.to_be_bytes());
                c = put(&mut msg, c, &recv.to_be_bytes());
                c = put(&mut msg, c, &[0]);
                assert_eq!(c, msg.len());
                let input = cancelOrderSignedCall {
                    account: ALICE,
                    orderId: oid.into(),
                    marketId: MARKET_ID,
                    timestamp: ts,
                    recvWindow: recv,
                    keyId: 0,
                    signature: sk.sign(&msg).to_bytes().to_vec().into(),
                }
                .abi_encode();
                let (out, _) = can[s].call(&mut ctx, BOB, &input);
                assert!(
                    out.reverted && !txf::reason(&out).contains("duplicate"),
                    "the unknown-order cancel must be refused after its burn: {}",
                    txf::reason(&out)
                );
            }
        }
        let t = Instant::now();
        let delta = ctx.journal_mut().take_perp_delta();
        take[s].push(t.elapsed().as_nanos() as u64);
        let (gb, _, _) = seen_guard_share(&delta);
        let t = Instant::now();
        c_prev = storage::compute_block_commitment(c_prev, perp_core::PerpFork::LATEST, &delta);
        fold[s].push(t.elapsed().as_nanos() as u64);
        bytes[s].push(gb);
        txf::merge_and_reset(&mut ctx, delta);
    }
    let wall = wall.elapsed().as_secs_f64();
    println!("PERF SEEN calls k={k} blocks={blocks} calls={n} wall={wall:.1}s final C={c_prev:#x}");
    let mut line = format!("PERF_SEEN_CALLS k={k} blocks={blocks}");
    for (s, name) in [(0usize, "warm"), (1, "ss")] {
        let lev_us = lev[s].report(&format!("seen_{name}_lev (setLeverageSigned, k={k})"));
        let can_us = if k > 1 {
            can[s].report(&format!("seen_{name}_cancel (cancelOrderSigned refused after the burn, k={k})"))
        } else {
            0.0
        };
        let (bm, b50, _, bmax) = bytes[s].summary();
        let (tm, ..) = take[s].summary();
        let (fm, _, _, fmax) = fold[s].summary();
        println!(
            "  {name}: guard bytes/block mean={bm:.0} p50={b50} max={bmax} | take_perp_delta \
             us/block mean={:.2} | fold us/block mean={:.2} max={:.1}",
            tm / 1e3,
            fm / 1e3,
            fmax as f64 / 1e3
        );
        line += &format!(
            " {name}_lev_us={lev_us:.3} {name}_cancel_us={can_us:.3} {name}_bytes_mean={bm:.0} \
             {name}_bytes_max={bmax} {name}_take_us={:.3} {name}_fold_mean_us={:.3} \
             {name}_fold_max_us={:.1}",
            tm / 1e3,
            fm / 1e3,
            fmax as f64 / 1e3
        );
    }
    println!("{line}");
}
