//! **Test-only: a price level lists exactly its live orders, each once, and counts them**
//! (`docs/perpdex-v47-level-prune-spec.md`, section 2).
//!
//! Every test of this crate checks it, without asking for it, wherever it goes through the engine:
//!
//! * [`expect_listed`]: an order that leaves a level is listed there;
//! * [`check_call`]: a call that succeeded left every level and every book order it wrote in order.
//!   What a call does not write it cannot break, so by induction the whole book is in order.
//!
//! A node has neither. There an unlisted id is no reason to refuse a cancel
//! ([`super::remove_level_ids`]), and a listed id without a live record is skipped. A test that
//! plants such a level holds [`allow_faults`], and so does a bench, which would time the checks.

use super::*;
use crate::typed_store::{Resident, TypedPerpStore};
use crate::types::OrderStatus;
use core::cell::Cell;
use std::sync::Arc;

std::thread_local! {
    /// Live [`Allowed`] guards on this thread (nesting allowed).
    static ALLOWED: Cell<u32> = const { Cell::new(0) };
}

/// RAII guard of [`allow_faults`]; dropping it (unwinding included) re-arms the checks.
#[must_use = "the opt-out lasts only while the guard lives"]
pub(crate) struct Allowed(());

impl Drop for Allowed {
    fn drop(&mut self) {
        ALLOWED.with(|a| a.set(a.get() - 1));
    }
}

/// Opts this thread out of the checks while the guard lives: for a test that plants a level which is
/// not what its orders say, and for a bench.
pub(crate) fn allow_faults() -> Allowed {
    ALLOWED.with(|a| a.set(a.get() + 1));
    Allowed(())
}

fn strict() -> bool {
    ALLOWED.with(|a| a.get() == 0)
}

/// The level, if this block has touched it: a level it has not is as the last check left it.
fn resident(store: &TypedPerpStore, side: Side, market: u64, price: u64) -> Option<Arc<LevelBlob>> {
    let (known, level) = match side {
        Side::Buy => (store.bid_level_resident(market, price), store.bid_level_arc(market, price)),
        Side::Sell => (store.ask_level_resident(market, price), store.ask_level_arc(market, price)),
    };
    known.then(|| level.unwrap_or_default())
}

/// Every one of `order_ids`, about to leave the level, is listed there.
pub(super) fn expect_listed(
    store: &TypedPerpStore,
    side: Side,
    market: u64,
    price: u64,
    order_ids: &[[u8; 32]],
) {
    if !strict() {
        return;
    }
    // Not resident: the removal fills it and asks again.
    let Some(level) = resident(store, side, market, price) else { return };
    for id in order_ids {
        assert!(
            level.ids.contains(id),
            "the {side:?} level {price} of market {market} does not list 0x{}, which leaves it: \
             an engine fault. A test that plants it holds `level_check::allow_faults()`.",
            primitives::hex::encode(id)
        );
    }
}

/// Where `order` rests in the book, if it does.
fn place(order: &Order) -> Option<(Side, u64, u64)> {
    let live = matches!(order.status, OrderStatus::Open | OrderStatus::PartiallyFilled);
    (live && order.trigger_price == 0).then_some((order.side, order.market_id, order.price))
}

/// The levels and the book orders written since `pos`, a position in the undo log, agree.
///
/// Reads the live store only, so it moves neither a failpoint nor a counter.
pub(crate) fn check_call<H: PerpHost>(context: &mut H, pos: usize) {
    if !strict() {
        return;
    }
    let store = &*typed_store_mut(context);
    let (mut levels, orders) = store.book_writes_since(pos);
    levels.sort_unstable_by_key(|&(side, market, price)| (side as u8, market, price));
    levels.dedup();
    for (side, market, price) in levels {
        let level = resident(store, side, market, price).expect("a written level is resident");
        let at = format!("the {side:?} level {price} of market {market}");
        assert_eq!(level.count, level.ids.len() as u64, "{at}: the count and the FIFO");
        // The orders the call wrote are checked below whatever the depth; the rest of a deep level,
        // on every call that touches it, would take a test minutes.
        if level.ids.len() > 512 {
            continue;
        }
        let mut seen = std::collections::HashSet::new();
        for id in &level.ids {
            assert!(seen.insert(id), "{at} lists 0x{} twice", primitives::hex::encode(id));
            let there = match store.order(id) {
                Resident::Hit(order) => place(order) == Some((side, market, price)),
                Resident::Deleted => false,
                Resident::Miss => true, // not touched in this block
            };
            assert!(there, "{at} lists 0x{}, which does not rest there", primitives::hex::encode(id));
        }
    }
    for (id, before) in orders {
        let now = store.order(&id).hit().and_then(place);
        let before = before.as_deref().and_then(place);
        for (at, want) in [(now, 1), (before.filter(|_| before != now), 0)] {
            let Some((side, market, price)) = at else { continue };
            let Some(level) = resident(store, side, market, price) else { continue };
            assert_eq!(
                level.ids.iter().filter(|listed| **listed == id).count(),
                want,
                "0x{} on the {side:?} level {price} of market {market}",
                primitives::hex::encode(id)
            );
        }
    }
}
