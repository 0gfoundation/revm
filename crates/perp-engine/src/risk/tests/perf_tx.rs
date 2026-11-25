//! `perf_tx_update_index_liq` — the liquidation-sweep member of the tx-framed T3 A/B benches
//! (`crate::tests::tx_frame`; the order-path ones live in `trading::tests::perf`). Reported, not
//! gated.

use super::{
    liquidation_cap::{seed_underwater_longs, still_open},
    *,
};
use crate::tests::tx_frame::{self as txf, TxFramer};

/// One oracle tick that liquidates `N` underwater isolated longs (ADL against the absorbing
/// short): the sweep opens a host checkpoint per LIQUIDATABLE candidate (T4: a healthy one opens
/// none — here every candidate but the absorbing short liquidates), which under T3 is a savepoint
/// per candidate. Each repetition rebuilds the world (untimed, committed as its own tx) and times
/// the one framed tick. (The report label is kept as it was, so the A/B logs stay comparable.)
#[test]
#[ignore = "T3 A/B tx-framed perf; run with --release --ignored --nocapture"]
fn perf_tx_update_index_liq() {
    const N: u8 = 32; // under MAX_SWEEP_ACTIONS_PER_UPDATE (50): one tick clears every one
    let reps = txf::size(40, 2);
    let tick = updateIndexPriceCall { marketId: MARKET_ID, indexPrice: 8_500, timestamp: 31 }
        .abi_encode();
    let mut f = TxFramer::new(0);
    for _ in 0..reps {
        let mut ctx = make_ctx();
        setup_market(&mut ctx);
        let users = seed_underwater_longs(&mut ctx, N);
        ctx.journal_mut().commit_tx();
        f.call_ok(&mut ctx, ADMIN, &tick);
        assert_eq!(still_open(&mut ctx, &users), 0, "the tick must liquidate all {N}");
    }
    let us = f.report(&format!(
        "update_index_liq (one oracle tick liquidating {N}, per-candidate checkpoints)"
    ));
    println!("  = {:.3} us per liquidated candidate", us / f64::from(N));
}
