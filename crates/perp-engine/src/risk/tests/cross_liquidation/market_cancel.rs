//! v44 V5b (`docs/perpdex-v44-spec.md` §6.8, Q47; §7.2 V5b item 13): a cross liquidation episode
//! started in ANOTHER market runs its cancel-all over every market of the account, a HALTED one
//! included (a cancel is never refused), so it may cancel orders of a market the admin is draining
//! with `cancelMarketOrders` between two of its calls. That only shrinks the set: the next call,
//! with no cursor, re-finds what is left (here nothing), ends `done`, and resets the market's basis
//! all the same — the reset keys on `done`, not on who removed the last order.

use super::*;
use crate::interface::IPerpDex::{cancelMarketOrdersCall, setMarketStatusCall, MarketOrdersCancelled};
use crate::storage::keys::price_basis_window_key;

/// **A cross episode between two `cancelMarketOrders` calls**: M3 holds BOB's 150 bids at $40 and
/// ALICE's 150 at $50, and is halted. The first call cancels BOB's 150 (the lowest level first)
/// and the first 106 of ALICE's — `(256, 0, false)`. M1's tick then liquidates ALICE (a cross long
/// on M1, her wallet cut to $300): her episode cancels her other 44 bids on the halted M3 with
/// reason 3. The second call finds nothing live: `(0, 0, true)`, no event — and M3's mid window
/// (sampled when the bids rested) is reset.
#[test]
fn a_cross_episode_between_two_calls_shrinks_the_drain_and_done_still_resets_the_basis() {
    let mut ctx = make_ctx();
    trade(&mut ctx, M1, ALICE, BOB, BUY, px(100), 10);
    let bob: Vec<[u8; 32]> = (0..150).map(|_| rest(&mut ctx, BOB, M3, BUY, px(40), 1)).collect();
    let alice: Vec<[u8; 32]> =
        (0..150).map(|_| rest(&mut ctx, ALICE, M3, BUY, px(50), 1)).collect();
    set_wallet(&mut ctx, ALICE, usd(300));
    ok(&mut ctx, ADMIN, &setMarketStatusCall { marketId: M3, status: 2 }.abi_encode());
    let input = cancelMarketOrdersCall { marketId: M3 }.abi_encode();
    let done_of = |out: &PerpOutput| {
        let r = cancelMarketOrdersCall::abi_decode_returns(&out.bytes).unwrap();
        (r.cancelledOrders, r.cancelledAlgoOrders, r.done)
    };

    let out = call(&mut ctx, ADMIN, &input);
    assert!(!out.reverted, "{}", revert_reason(&out));
    assert_eq!(done_of(&out), (256, 0, false));
    let logs = JournalTr::take_logs(ctx.journal_mut());
    let cancelled: Vec<[u8; 32]> = evs::<OrderCancelled>(&logs).iter().map(|c| c.orderId.0).collect();
    let mut want = bob.clone();
    want.extend_from_slice(&alice[..106]);
    assert_eq!(cancelled, want, "BOB's level first, then ALICE's, FIFO");
    assert_eq!(evs::<MarketOrdersCancelled>(&logs).len(), 1);

    // ALICE's episode, started on M1, cancels what is left of hers on the halted M3.
    let logs = tick(&mut ctx, M1, px(80));
    assert_eq!(evs::<CrossLiquidationStarted>(&logs).len(), 1);
    let by_episode: Vec<([u8; 32], u64, u8)> = evs::<OrderCancelled>(&logs)
        .iter()
        .filter(|c| c.user == ALICE && c.marketId == M3)
        .map(|c| (c.orderId.0, c.marketId, c.reason))
        .collect();
    let want: Vec<([u8; 32], u64, u8)> =
        alice[106..].iter().map(|id| (*id, M3, CANCEL_LIQUIDATION)).collect();
    assert_eq!(by_episode, want);
    assert!(storage::load_bid_prices(&mut ctx, M3).unwrap().is_empty(), "the book is empty");
    assert!(!storage::load_blob(&mut ctx, price_basis_window_key(M3)).unwrap().is_empty());

    // The next call: nothing live — done, no event, and the basis reset all the same.
    let out = call(&mut ctx, ADMIN, &input);
    assert!(!out.reverted, "{}", revert_reason(&out));
    assert_eq!(done_of(&out), (0, 0, true));
    assert!(JournalTr::take_logs(ctx.journal_mut()).is_empty(), "nothing cancelled: no event");
    assert!(storage::load_blob(&mut ctx, price_basis_window_key(M3)).unwrap().is_empty());
}
