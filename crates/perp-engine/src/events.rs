//! Event payloads whose fields are DERIVED rather than stored.
//!
//! Exactly one lives here today: [`PositionChanged`]. It has SEVEN emit sites (the taker
//! settlement, the deferred maker settlement replayed at match flush, the liquidation residual
//! close, both ADL legs, `addPositionMargin` / `removePositionMargin`, and the funding settle),
//! and every one of them must emit its `AccountBalanceChanged` header IMMEDIATELY BEFORE the row —
//! see "THE `ACCOUNT_UPDATE` GROUP INVARIANT" at the bottom of this file, which is enforced at emit
//! time in `debug_assertions` builds.
//!
//! Two of its fields — `entryPrice` and `unrealizedProfit` — are DERIVED from
//! `(amount, vQuoteBalance, mark)` rather than read off the position. Seven hand-rolled copies of
//! an entry-price division is the drift this codebase keeps deleting, so the derivation exists
//! once, here, and every site calls [`emit_position_changed`].
//!
//! `cumulativeRealizedPnl` (`cr`) is the mirror-image case and is why the two belong in one helper:
//! it is a stored LEVEL read straight off the position, so it is right on every emit site without
//! any site knowing about it — including the ones that pass `realized_pnl = 0`.
//!
//! Nothing in this module writes storage. Both derived fields come from `perp_core::math`
//! (`calc_entry_price`, `calc_value_i64`) so the log agrees digit-for-digit with what
//! `getPosition` and every `AccountPosition` row report for the same state — there is no second
//! definition of
//! either quantity in the engine.
//!
//! [`PositionChanged`]: crate::interface::IPerpDex::PositionChanged

use alloy_primitives::IntoLogData;
use primitives::{Address, Log};

use crate::{
    errors::perp_overflow,
    host::PerpHost,
    interface::IPerpDex,
    math::{calc_entry_price, calc_value_i64},
    types::{Market, PerpPosition},
    PerpError, PERP_DEX_ADDRESS,
};

/// Emit `PositionChanged` for `pos`, valued at `market`'s CURRENT mark.
///
/// Every caller that holds the threaded `Market` uses this form. `market.mark_price` IS the mark
/// each of those sites is operating at (the settlement paths read `let mark = market.mark_price`
/// verbatim, and `run_update_index_price` re-loads the `Market` after `save_mark_price` precisely
/// so the sweep's band centre and maintenance check are the same number — see the
/// `debug_assert_eq!(market.mark_price, mark_price)` there), so this never re-reads a mark that
/// could differ from the one the caller decided against.
#[inline]
pub(crate) fn emit_position_changed<H: PerpHost>(
    context: &mut H,
    user: Address,
    market: &Market,
    pos: &PerpPosition,
    realized_pnl: i64,
    closed_quantity: u64,
) -> Result<(), PerpError> {
    emit_position_changed_at_mark(
        context,
        user,
        market.market_id,
        pos,
        market.mark_price,
        market.base_decimals,
        market.price_decimals,
        realized_pnl,
        closed_quantity,
    )
}

/// [`emit_position_changed`] for the one caller that does not hold a `Market`:
/// `funding::apply_funding_settlement`, which has already resolved the mark for its own
/// `FundingSettled` payload and passes THAT one, so both logs it emits agree.
///
/// # The two derived fields
///
/// * `entryPrice` = `-vQuoteBalance / amount`, in the market's `priceDecimals` fixed-point units
///   (the same scale every `price` field on this ABI uses), and **0 when flat** as the
///   `ACCOUNT_UPDATE.a.P[].ep` spec requires. `math::calc_entry_price` is the exact algebraic
///   inverse of `calc_value` — `v_quote_balance` is accumulated as `-calc_value(fill, qty)` at
///   fill time, so dividing it back out recovers the size-weighted AVERAGE entry, never the last
///   fill price. Its `amount == 0` early return is what makes the flat case a hard 0 rather than
///   a division.
/// * `unrealizedProfit` = `signedNotional + vQuoteBalance` — the SAME definition, byte for byte,
///   that `margin::view::margin_info_of` reports as `unrealizedProfit` on every `AccountPosition` row
///   (see its "── unrealizedProfit ──" block: Binance's `positionAmt × (markPrice − entryPrice)`
///   with the only rounding being the truncation already inside `signedNotional`). It is NOT
///   re-derived from `entryPrice`, which would round twice. Sign follows from that: a long
///   (`amount > 0`) with `mark` above entry has `signedNotional > |vQuoteBalance|` and reports
///   positive; a short (`amount < 0`) has a negative `signedNotional` shrinking in magnitude as
///   the mark falls, so a falling mark reports positive there too.
///
/// # ⚠️ It can fail, and nearly every caller has already written
///
/// Both fields are checked `i128` arithmetic, and nearly every emit site runs after perp writes of
/// its own path: the taker's row follows the wallet debit, the match flush interleaves the makers'
/// rows with their order saves and deletes, the margin paths' and ADL's rows follow their position
/// saves. An `Err` there would be a write-then-revert in a user's call (a validate-then-apply
/// violation the undo backstop rolls back), and inside an oracle update's liquidation sweep the
/// candidate's skip and quarantine (T4; the sweep's mid-apply panic before). The `10^sum`-scaled
/// numerators
/// cannot be what fails: `addMarket` bounds the decimals sum at 18
/// (`math::MAX_MARKET_DECIMALS_SUM`), where the entry-price numerator fits for every `i64`
/// `vQuote` and the mark valuation's overflows only past `i64`, which the Q7 size bound keeps a
/// position's notional inside. (From a sum of 20 both were reachable on large positions; the review
/// reproduced the leak and the panic at 26. `market_decimals`'s `probe_b` / `probe_c` pin them shut
/// at 18.)
#[allow(clippy::too_many_arguments)]
pub(crate) fn emit_position_changed_at_mark<H: PerpHost>(
    context: &mut H,
    user: Address,
    market_id: u64,
    pos: &PerpPosition,
    mark_price: u64,
    base_decimals: u32,
    price_decimals: u32,
    realized_pnl: i64,
    closed_quantity: u64,
) -> Result<(), PerpError> {
    let entry_price = calc_entry_price(
        pos.amount,
        pos.v_quote_balance,
        base_decimals,
        price_decimals,
    )?;
    let unrealized_profit = calc_value_i64(mark_price, pos.amount, base_decimals, price_decimals)?
        .checked_add(pos.v_quote_balance)
        .ok_or_else(|| perp_overflow("PositionChanged: unrealized profit"))?;

    context.log(Log {
        address: PERP_DEX_ADDRESS,
        data: IPerpDex::PositionChanged {
            user,
            marketId: market_id,
            amount: pos.amount,
            vQuoteBalance: pos.v_quote_balance,
            margin: pos.margin,
            leverage: pos.leverage,
            realizedPnl: realized_pnl,
            closedQuantity: closed_quantity,
            entryPrice: entry_price,
            unrealizedProfit: unrealized_profit,
            // `cr` — READ OFF THE POSITION, never derived and never accumulated here. It is a
            // stored LEVEL (`PerpPosition::cumulative_realized_pnl`), maintained at the one place
            // a closing leg's PnL is computed, so every one of the seven emit sites publishes the
            // authoritative running total for free — including the ones whose own `realized_pnl`
            // argument is 0 (funding, add/remove margin), which are after-images of a history that
            // did not change rather than reports of nothing having happened.
            cumulativeRealizedPnl: pos.cumulative_realized_pnl,
            // STILL A PLACEHOLDER — always zero. It needs cumulative fees paid against the
            // position, which nothing stores. See the ABI comment on `PositionChanged`; do not read
            // it as data and do not populate it from here without adding that state.
            breakevenPrice: 0,
            // `P[].mt` — the type IN FORCE, through the one gate every surface shares, so this
            // row, `AccountPosition.marginType` and `getSymbolConfig` cannot disagree.
            marginType: crate::margin::margin_type::effective_margin_type(pos).code(),
        }
        .to_log_data(),
    });
    Ok(())
}

// ── THE `ACCOUNT_UPDATE` GROUP INVARIANT (debug builds only) ─────────────────────────────────────
//
// An indexer assembles a Binance `ACCOUNT_UPDATE` push out of this log stream by ADJACENCY, with no
// ABI fusion: an `AccountBalanceChanged` is the header (`a.B[]`), and the `PositionChanged` rows
// IMMEDIATELY following it are that push's `a.P[]`. Three rules:
//
// 1. every `AccountBalanceChanged` is exactly one push;
// 2. a header is followed by 0..N `PositionChanged` rows belonging to it;
// 3. those rows are CONTIGUOUS, terminated by the first non-`PositionChanged` event.
//
// The two corollaries are the load-bearing part, and they are what this guard enforces:
//
// * every `PositionChanged` in a group carries the header's `user`;
// * there are NO ORPHAN `PositionChanged` rows — every one sits inside some group.
//
// The failure this exists to prevent is silent and worse than a lost event: an orphan
// `PositionChanged(Y)` trailing user X's group makes an indexer attribute Y's position to X's
// account update. A 0-position group is legitimate (a deposit, a transfer, the fee recipient).
//
// ## Why the check is a STREAMING one at the emit site rather than a slice walk at the drain
//
// All three rules plus both corollaries reduce to ONE piece of state — "which user's group is
// currently open" — so the whole invariant is decidable incrementally as each log is emitted:
//
// | emitted                   | effect                                        |
// |---------------------------|-----------------------------------------------|
// | `AccountBalanceChanged(u)`| open a group for `u`                          |
// | `PositionChanged(u)`      | ASSERT a group for `u` is open                |
// | anything else (this address) | close the open group                       |
//
// Hooking that into [`crate::host::PerpHost::log`] — the single choke point every engine log goes
// through, on BOTH host impls — is what makes the coverage total. The alternative the design asked
// for, a slice walk where the drain runs, only sees calls that actually reach
// `storage::flush_account_snapshots`: the shell always does, but most of the 483 tests drive an
// engine handler DIRECTLY (`run_place_order`, `liquidate_position`, `run_add_position_margin`) and
// never open or close a call, so exactly the liquidation / ADL / funding streams being restructured
// here would have gone unchecked — the same blind spot that made the hand-attached
// `assert_snapshots_close_pending_rows` too weak. Emitting is the one event no path can skip.
//
// ## Log truncation is not a hazard
//
// `checkpoint_revert` truncates a SUFFIX of the log vector, so a `PositionChanged` that survives a
// revert keeps the header immediately before it (headers are adjacent to their rows by construction).
// The only way stale state could produce a FALSE failure is a reverted range that both opens/closes a
// group and is followed by more logs inside the same group. Production reverts come in three kinds.
// The call shell's undo backstop reverts the WHOLE call on failure and then resets this state
// (`reset_log_group_guard`), so nothing of a failed call carries into the next one. And a
// system-tx sweep reverts ONE faulted item under its own checkpoint (T4 — a liquidation candidate,
// `risk::run_liquidation_sweep`, where healthy candidates open no checkpoint at all; a trigger
// fire's placement, `trading::algo::fire`; an out-of-band expiry, `risk::band_expiry`), after which
// execution continues: the truncated range may well have opened a group, but the very next log is
// a PerpDEX row of the skip itself — `SweepItemSkipped`, or for a fire `AlgoOrderCancelled(12)`
// right before it — which closes any open group, so the stale state can only make the guard more
// permissive, never fail it. (A fire's WRITE-CLEAN refusal is reverted too, but it is log-clean:
// nothing was truncated.) The third is a price batch's faulted step
// (`risk::run_update_index_prices`), closed the same way: the next log is its
// `IndexPriceStepSkipped`. Belt-and-braces, `storage::begin_perp_call` resets the state, so no
// group can ever span two calls; that is strictly STRICTER (a call whose first `PositionChanged` is
// an orphan still fails).
//
// Non-PerpDEX logs are ignored entirely rather than treated as terminators: an indexer filters this
// stream by address, so a foreign log cannot end a group it cannot see.

/// Resets the streaming log guards at a call boundary. Called by `storage::begin_perp_call`, and by
/// the call shell after it reverts a failed call.
#[inline]
pub(crate) fn reset_log_group_guard() {
    #[cfg(debug_assertions)]
    {
        group_guard::reset();
        rested_guard::reset();
    }
}

/// Feeds one emitted log to the streaming log guards. Called by both `PerpHost::log` impls.
///
/// `_log` is deliberately underscored: with `debug_assertions` off this is an empty `#[inline]`
/// function and the parameter is genuinely unused, which must not add a warning to a release build.
#[inline]
pub(crate) fn observe_log_for_group_invariant(_log: &Log) {
    #[cfg(debug_assertions)]
    {
        group_guard::observe(_log);
        rested_guard::observe(_log);
    }
}

#[cfg(debug_assertions)]
mod group_guard {
    use alloy_sol_types::SolEvent;
    use primitives::{Address, Log};

    use crate::{interface::IPerpDex, PERP_DEX_ADDRESS};

    std::thread_local! {
        /// The user whose `ACCOUNT_UPDATE` group is currently open, if any. Thread-local rather
        /// than threaded through the host: the state is per LOG STREAM, and a log stream belongs to
        /// one transaction executing on one thread.
        static OPEN_GROUP: core::cell::Cell<Option<Address>> =
            const { core::cell::Cell::new(None) };
    }

    pub(super) fn reset() {
        OPEN_GROUP.with(|g| g.set(None));
    }

    pub(super) fn observe(log: &Log) {
        if log.address != PERP_DEX_ADDRESS {
            return;
        }
        let topics = log.data.topics();
        let Some(topic0) = topics.first().copied() else {
            OPEN_GROUP.with(|g| g.set(None));
            return;
        };
        // Both events declare `address indexed user` first, so the subject is topic[1] with no
        // ABI decode of the data half.
        let subject = || {
            Address::from_word(
                *topics
                    .get(1)
                    .expect("AccountBalanceChanged / PositionChanged declare `indexed user`"),
            )
        };
        if topic0 == IPerpDex::AccountBalanceChanged::SIGNATURE_HASH {
            OPEN_GROUP.with(|g| g.set(Some(subject())));
        } else if topic0 == IPerpDex::PositionChanged::SIGNATURE_HASH {
            let user = subject();
            let open = OPEN_GROUP.with(|g| g.get());
            match open {
                Some(header) if header == user => {}
                Some(header) => panic!(
                    "ACCOUNT_UPDATE group invariant: PositionChanged({user}) inside the group \
                     opened by AccountBalanceChanged({header}) — an indexer would attribute this \
                     position to the WRONG account. Every PositionChanged in a group must carry \
                     the header's user."
                ),
                None => panic!(
                    "ACCOUNT_UPDATE group invariant: ORPHAN PositionChanged({user}) — no \
                     AccountBalanceChanged({user}) immediately precedes it, so this row belongs to \
                     no ACCOUNT_UPDATE push (or, worse, trails an unrelated user's group). Emit the \
                     account header FIRST, immediately before the position rows it owns."
                ),
            }
        } else {
            OPEN_GROUP.with(|g| g.set(None));
        }
    }
}

// ── THE `OrderCancelled` ⇒ PRIOR `OrderRested` INVARIANT (debug builds only) ─────────────────────
//
// EVERY `OrderCancelled` MUST NAME AN ORDER THAT ACTUALLY RESTED.
//
// A downstream projector keys its open-order map on `OrderRested` — that is the event that says "a
// book entry exists" — and removes on `OrderCancelled`. So a cancel for an order that never rested
// is a removal of a key that was never inserted, and the projector broke with exactly that:
// "cancelled order not found". The cause was a TIF EXPIRY reported as a cancel (an IOC remainder
// never rests), which is why expiries now have their own `OrderExpired` and why the two must never
// be merged back. Until this guard there was NO test protecting the property, and it had already
// been broken once in production.
//
// ## Why the check is per-CALL, and why that is COMPLETE rather than a compromise
//
// The property spans the whole chain: an order rests in one transaction and is cancelled in a later
// block, so the `OrderRested` this cancel refers to is usually in a stream this process is not
// looking at. A guard that simply remembered every id it ever saw rest would have to accumulate
// without bound for the life of the thread, and would still be blind across restarts.
//
// It does not need to. Track, per call, which ids were BORN here (`OrderPlaced`) and which RESTED
// here, and check only the intersection case:
//
// | emitted             | effect                                                        |
// |---------------------|---------------------------------------------------------------|
// | `OrderPlaced(id)`   | remember `id` as born in this call                            |
// | `OrderModified(id)` | the same (v47): it has left the book and may rest again       |
// | `OrderRested(id)`   | remember `id` as rested                                       |
// | `OrderCancelled(id)`| if `id` was born here and did NOT rest here → PANIC           |
//
// That is complete, because an order cancelled WITHOUT having been born in this call must have
// rested in an earlier one:
//
// * a cancel is only reachable through a live order record or a live book entry — `cancel_order_core`
//   rejects a missing record with "order not found", and the protocol cancel paths (out-of-band
//   sweep, liquidation, maker-cover) walk the BOOK, which only `rest_in_book` writes to;
// * an order that never rests is terminal in the call that created it (`Filled` or `Expired`) and
//   delete-on-terminal removes its record, so it cannot be cancelled later.
//
// `modifyOrder` (v47) moves a resting order: `OrderModified` ends its rest, as it removes a
// projector's entry, and from there the call has to end it or rest it again like a placement. So it
// counts as a second birth, and the two rules read the same for it.
//
// So "never rested AND cancelled" is only expressible inside the one call that placed the order, or
// moved it — which is exactly the window this guard watches. The bounded per-call form is not a
// weaker approximation of the durable property; it is the only place the property can be violated.
//
// ## Why at the emit site rather than as a walk at the drain
//
// Same reason as the group invariant above, and the same choke point: hooking
// [`crate::host::PerpHost::log`] covers every path on both host impls, including the several hundred
// tests that drive an engine handler DIRECTLY and never open or close a call. A hand-attached helper
// covers only the tests someone remembered to attach it to — and the paths most likely to get this
// wrong (the expiry paths, the protocol cancels) are exactly the ones a reviewer would not think to
// annotate.
//
// Not resetting between calls would be STRICTER, not looser (a larger born-set means more cancels
// get checked, and the rested-set grows in lock-step), so the `begin_perp_call` reset is a
// convenience for bounding memory, not a correctness requirement. A direct-handler test that never
// opens a call therefore accumulates across the whole test and is checked throughout.
//
// ## Log truncation is not a hazard
//
// `checkpoint_revert` truncates a SUFFIX of the log vector. A surviving `OrderCancelled` keeps every
// log emitted before it, so its `OrderRested` survives too; a reverted range can only leave this
// guard holding ids for logs that no longer exist, which makes it more permissive, never wrong. (The
// call shell resets it after reverting a failed call anyway — `reset_log_group_guard`.)
//
// ## Two more legs, both about the order lifecycle around an expiry and a self-trade
//
// * **`OrderExpired` names an order BORN in this call that did NOT rest since.** The mirror image
//   of the cancel rule: an expiry is the terminal event of a remainder that did not reach the book
//   (an IOC or market remainder, or one self-trade prevention stopped — a GTC included), so it is
//   emitted by the call that placed or moved the order, after its `OrderPlaced` or `OrderModified`,
//   and never for an order that is resting. An `OrderExpired` for a rested order would leave a
//   projector's open-order entry behind forever (it removes on `OrderCancelled`); one for an order
//   not placed here is an expiry reported for an order that is not this call's taker.
// * **An `OrderCancelled(reason = 9)` (self-trade prevention) names the user of the most recent
//   `OrderPlaced` or `OrderModified`.** STP only ever cancels a resting order of the TAKER's own
//   address, and that event is flushed at the head of its match, before any event the match queued.
//   A reason-9 cancel of anybody else is a cancel attributed to the wrong cause.
#[cfg(debug_assertions)]
mod rested_guard {
    use alloy_sol_types::SolEvent;
    use primitives::{Log, B256};

    use crate::{interface::IPerpDex, PERP_DEX_ADDRESS};

    std::thread_local! {
        /// Order ids whose `OrderPlaced` or `OrderModified` was emitted in this call, and the
        /// subset that then rested.
        /// Per LOG STREAM, and a log stream belongs to one transaction on one thread.
        static SEEN: core::cell::RefCell<Seen> = core::cell::RefCell::new(Seen::default());
    }

    #[derive(Default)]
    struct Seen {
        born: std::collections::BTreeSet<B256>,
        rested: std::collections::BTreeSet<B256>,
        /// The `user` topic of the most recent of these — the taker an STP cancel belongs to.
        last_placed_user: Option<B256>,
    }

    pub(super) fn reset() {
        SEEN.with(|s| {
            let mut s = s.borrow_mut();
            s.born.clear();
            s.rested.clear();
            s.last_placed_user = None;
        });
    }

    pub(super) fn observe(log: &Log) {
        if log.address != PERP_DEX_ADDRESS {
            return;
        }
        let topics = log.data.topics();
        let Some(topic0) = topics.first().copied() else {
            return;
        };

        // ⚠️ THE ORDER-ID TOPIC INDEX IS NOT THE SAME ON ALL FIVE EVENTS.
        //   OrderPlaced / OrderModified / OrderRested / OrderExpired:
        //                   (user, marketId, orderId) -> topic[3]
        //   OrderCancelled: (user, orderId, marketId) -> topic[2]
        // Reading the wrong slot would compare an order id against a market id and this guard would
        // fire on everything, so the index is taken from each event's own declaration.
        let topic = |i: usize| -> B256 {
            *topics
                .get(i)
                .expect("the order events declare three indexed fields")
        };

        if topic0 == IPerpDex::OrderPlaced::SIGNATURE_HASH
            || topic0 == IPerpDex::OrderModified::SIGNATURE_HASH
        {
            let (id, user) = (topic(3), topic(1));
            SEEN.with(|s| {
                let mut s = s.borrow_mut();
                s.born.insert(id);
                // A placement starts a NEW lifecycle for this id, and a move takes it out of the
                // book, so an earlier rest of the same id no longer counts. On a chain an id is
                // never placed twice; it does recur in a test
                // that builds several fresh contexts on one thread without a call boundary in
                // between (the same user's first nonce in each), and the expiry leg below must not
                // read the previous context's rest as this order's.
                s.rested.remove(&id);
                s.last_placed_user = Some(user);
            });
        } else if topic0 == IPerpDex::OrderExpired::SIGNATURE_HASH {
            let id = topic(3);
            let (born, rested) = SEEN.with(|s| {
                let s = s.borrow();
                (s.born.contains(&id), s.rested.contains(&id))
            });
            assert!(
                born && !rested,
                "OrderExpired lifecycle invariant: order {id} expired but was {} in this call. An \
                 expiry is the terminal event of a taker remainder that NEVER reached the book, \
                 emitted by the call that placed or moved it — a rested order leaves by \
                 OrderCancelled.",
                if born { "RESTED" } else { "not PLACED" }
            );
        } else if topic0 == IPerpDex::OrderRested::SIGNATURE_HASH {
            let id = topic(3);
            SEEN.with(|s| s.borrow_mut().rested.insert(id));
        } else if topic0 == IPerpDex::OrderCancelled::SIGNATURE_HASH {
            let id = topic(2);
            let reason = IPerpDex::OrderCancelled::decode_raw_log(topics, &log.data.data)
                .expect("OrderCancelled decodes")
                .reason;
            if reason == crate::types::CancelReason::SelfTradePrevention as u8 {
                let last = SEEN.with(|s| s.borrow().last_placed_user);
                assert_eq!(
                    last,
                    Some(topic(1)),
                    "STP cancel attribution: OrderCancelled(reason 9) for order {id} names user \
                     {} but the most recent OrderPlaced or OrderModified (the taker) is {last:?}. \
                     Self-trade prevention only ever cancels a resting order of the TAKER's own \
                     address.",
                    topic(1)
                );
            }
            let violated = SEEN.with(|s| {
                let s = s.borrow();
                s.born.contains(&id) && !s.rested.contains(&id)
            });
            assert!(
                !violated,
                "OrderCancelled ⇒ prior OrderRested invariant: order {id} was PLACED (or moved) in \
                 this call and CANCELLED without ever having RESTED. A projector keys its open-order map on \
                 OrderRested, so this is a removal of a key that was never inserted — it fails \
                 downstream with \"cancelled order not found\". If this is a TIF expiry (an IOC or \
                 market remainder, which never rests), it belongs on OrderExpired, NOT here."
            );
        }
    }
}

/// Shared test support for the group invariant: the slice-form assertion and the `(event, subject)`
/// stream projection the ordered-stream tests pin. Lives here rather than in one test module because
/// both `trading::tests` and `risk::tests` assert on it — `risk::tests` owns the liquidation and ADL
/// fixtures.
#[cfg(test)]
pub(crate) mod stream_test_support {
    use alloy_sol_types::SolEvent;
    use primitives::{Address, U256};

    use crate::interface::IPerpDex::{
        AccountBalanceChanged, FundingSettled, PositionChanged, Trade,
    };

    /// **THE STREAM INVARIANT: every `AccountBalanceChanged` is one `ACCOUNT_UPDATE` push, and the
    /// `PositionChanged` rows immediately after it are that push's `a.P[]`.**
    ///
    /// This replaces `assert_snapshots_close_pending_rows`, whose "a snapshot for X closes X's
    /// pending rows" framing was built on the header coming LAST — a money row made a user pending
    /// and a later snapshot answered it. The header now comes FIRST, immediately before the rows it
    /// owns, so under that old reading every money row is left permanently unanswered. The
    /// pending-row bookkeeping and the `money_row_users` helper it needed are gone with it.
    ///
    /// Two legs survive, and neither is subsumed by the other:
    ///
    /// 1. **The grouping.** A header opens a group; each following `PositionChanged` must carry that
    ///    header's user; the first non-`PositionChanged` event closes the group. This is the same
    ///    property the `#[cfg(debug_assertions)]` guard in `crate::events` enforces at EMIT time for
    ///    the whole suite — asserted again here because a test reading these assertions should be
    ///    able to see the invariant it is testing, and because the message names the log index.
    /// 2. **Duplicate detection**, carried over verbatim in substance: a group with ZERO position
    ///    rows that also repeats the last payload published for that user carries no news, and is the
    ///    duplicate this design has to avoid — a maker who got a per-fill event and then a drain
    ///    event because the mark was never cleared.
    ///
    /// A group that closes nothing is legitimate ON ITS OWN — the fee recipient's wallet moves with
    /// no `Trade` or `PositionChanged` naming them, and deposits / withdrawals / transfers are
    /// 0-position groups by nature — which is exactly why leg 2 is gated on the payload REPEATING
    /// rather than on the group being empty.
    ///
    /// ⚠️ The fee-recipient LOSS branch (the flush's mark-clear gate dropping a later
    /// `credit_recipient` credit) is invisible to both legs above: the dropped row carries a fee
    /// credit, and a fee credit to the fee recipient is named by no `Trade` / `PositionChanged` /
    /// `FundingSettled`, so nothing structural notices its absence. Its ONLY coverage is
    /// `a_fee_recipient_who_is_also_a_maker_gets_a_drain_row_for_the_later_fee`. Do not delete that
    /// test believing this generic invariant subsumes it.
    pub(crate) fn assert_account_update_groups(logs: &[primitives::Log]) {
        /// The three BALANCES only — `reason` is deliberately NOT part of the duplicate key, which
        /// keeps leg 2 as strict as it was: a row that repeats a payload is a duplicate whether or
        /// not something relabelled it. (Reasons are asserted separately, per stream, by
        /// [`account_update_reasons`].)
        type Payload = (U256, i128, i128);
        /// One open group: `(user, header log index, its payload, rows attached so far)`.
        type Group = (Address, usize, Payload, usize);

        // The payload of the last COMPLETED group per user — the "previous" a duplicate repeats.
        let mut last: std::collections::BTreeMap<Address, Payload> = Default::default();
        // A group is finalised when the next header, a terminator, or the end of the stream ends it;
        // only then is its row count final, so leg 2 has to run here and nowhere else.
        let close = |g: Option<Group>, last: &mut std::collections::BTreeMap<Address, Payload>| {
            if let Some((user, header, payload, rows)) = g {
                assert!(
                    rows > 0 || last.get(&user) != Some(&payload),
                    "log[{header}]: a group for {user} carries zero position rows AND repeats that \
                     user's previous payload — a duplicate with no news in it (the drain repeating \
                     a direct emit whose mark was not cleared)"
                );
                last.insert(user, payload);
            }
        };

        let mut open: Option<Group> = None;
        for (i, log) in logs.iter().enumerate() {
            let topic = log.data.topics().first().copied();
            if topic == Some(AccountBalanceChanged::SIGNATURE_HASH) {
                let e = AccountBalanceChanged::decode_raw_log(log.data.topics(), &log.data.data)
                    .unwrap();
                close(open.take(), &mut last);
                open = Some((
                    e.user,
                    i,
                    (
                        e.usdcBalance,
                        e.totalWalletBalance,
                        e.totalCrossWalletBalance,
                    ),
                    0,
                ));
            } else if topic == Some(PositionChanged::SIGNATURE_HASH) {
                let row = PositionChanged::decode_raw_log(log.data.topics(), &log.data.data)
                    .unwrap()
                    .user;
                match open.as_mut() {
                    Some((user, _, _, rows)) => {
                        assert_eq!(
                            *user, row,
                            "log[{i}]: PositionChanged({row}) sits inside {user}'s group — an \
                             indexer would attribute this position to the WRONG account"
                        );
                        *rows += 1;
                    }
                    None => panic!(
                        "log[{i}]: ORPHAN PositionChanged({row}) — no AccountBalanceChanged({row}) \
                         immediately precedes it, so it belongs to no ACCOUNT_UPDATE push"
                    ),
                }
            } else {
                close(open.take(), &mut last);
            }
        }
        close(open.take(), &mut last);
    }

    /// The ordered `(subject, reason)` sequence of the `AccountBalanceChanged` headers in a stream —
    /// i.e. every `ACCOUNT_UPDATE` push this call produced and WHY.
    ///
    /// Reasons are asserted on real streams rather than at the encoding layer on purpose: the field
    /// is only worth anything if the value a production path actually emits is the right one, and
    /// the drain's value comes from a mark recorded several functions away from the row it labels
    /// (`storage::mark_account_snapshot_dirty`). `from_code` returning `Option` is load-bearing here
    /// — a code no build defines fails the `expect` instead of being folded onto a neighbour.
    pub(crate) fn account_update_reasons(
        logs: &[primitives::Log],
    ) -> Vec<(Address, crate::types::AccountUpdateReason)> {
        logs.iter()
            .filter(|log| {
                log.data.topics().first() == Some(&AccountBalanceChanged::SIGNATURE_HASH)
            })
            .map(|log| {
                let e =
                    AccountBalanceChanged::decode_raw_log(log.data.topics(), &log.data.data)
                        .unwrap();
                (
                    e.user,
                    crate::types::AccountUpdateReason::from_code(e.reason)
                        .expect("AccountBalanceChanged.reason must be a defined wire code"),
                )
            })
            .collect()
    }

    /// The ordered `(event name, subject)` sequence of the PerpDEX log stream, for the tests that
    /// pin a whole stream rather than a count. `subject` is the first indexed field where it is an
    /// address (`user` / `taker`), `None` where the event has no single natural subject.
    pub(crate) fn stream_shape(logs: &[primitives::Log]) -> Vec<(&'static str, Option<Address>)> {
        use crate::interface::IPerpDex::{
            Adl, CrossLiquidationEnded, CrossLiquidationStarted, FundingRateComputed,
            InsuranceFundChanged, InsuranceFundDepleted, Liquidation, MarkPriceUpdated,
            OrderCancelled, OrderExpired, OrderModified, OrderPlaced, OrderRested,
            PositionMarginAdjusted,
        };
        logs.iter()
            .filter_map(|log| {
                let t = log.data.topics();
                let topic = t.first().copied()?;
                let indexed_user = || t.get(1).map(|w| Address::from_word(*w));
                let named = |n: &'static str| Some((n, indexed_user()));
                if topic == AccountBalanceChanged::SIGNATURE_HASH {
                    named("AccountBalanceChanged")
                } else if topic == PositionChanged::SIGNATURE_HASH {
                    named("PositionChanged")
                } else if topic == Trade::SIGNATURE_HASH {
                    // `marketId` is the only indexed field; the taker lives in the data half.
                    let e = Trade::decode_raw_log(t, &log.data.data).unwrap();
                    Some(("Trade", Some(e.taker)))
                } else if topic == FundingSettled::SIGNATURE_HASH {
                    let e = FundingSettled::decode_raw_log(t, &log.data.data).unwrap();
                    Some(("FundingSettled", Some(e.user)))
                } else if topic == Adl::SIGNATURE_HASH {
                    named("Adl")
                } else if topic == Liquidation::SIGNATURE_HASH {
                    named("Liquidation")
                } else if topic == CrossLiquidationStarted::SIGNATURE_HASH {
                    named("CrossLiquidationStarted")
                } else if topic == CrossLiquidationEnded::SIGNATURE_HASH {
                    named("CrossLiquidationEnded")
                } else if topic == OrderPlaced::SIGNATURE_HASH {
                    named("OrderPlaced")
                } else if topic == OrderModified::SIGNATURE_HASH {
                    named("OrderModified")
                } else if topic == OrderRested::SIGNATURE_HASH {
                    named("OrderRested")
                } else if topic == OrderCancelled::SIGNATURE_HASH {
                    named("OrderCancelled")
                } else if topic == OrderExpired::SIGNATURE_HASH {
                    named("OrderExpired")
                } else if topic == PositionMarginAdjusted::SIGNATURE_HASH {
                    named("PositionMarginAdjusted")
                } else if topic == InsuranceFundChanged::SIGNATURE_HASH {
                    Some(("InsuranceFundChanged", None))
                } else if topic == InsuranceFundDepleted::SIGNATURE_HASH {
                    Some(("InsuranceFundDepleted", None))
                } else if topic == FundingRateComputed::SIGNATURE_HASH {
                    Some(("FundingRateComputed", None))
                } else if topic == MarkPriceUpdated::SIGNATURE_HASH {
                    Some(("MarkPriceUpdated", None))
                } else {
                    Some(("other", None))
                }
            })
            .collect()
    }
}

/// The guard asserting on ITSELF. Without these, "the invariant is enforced" rests on the assertion
/// being written correctly, and a helper that accepts everything passes every test in the suite —
/// which is exactly how the predecessor helper (`assert_snapshots_close_pending_rows`) ended up blind
/// to the streams it was supposed to cover.
#[cfg(test)]
mod group_invariant_self_tests {
    use alloy_primitives::IntoLogData;
    use primitives::{address, Address, Log};

    use super::stream_test_support::assert_account_update_groups;
    use crate::{interface::IPerpDex, PERP_DEX_ADDRESS};

    const X: Address = address!("1111111111111111111111111111111111111111");
    const Y: Address = address!("2222222222222222222222222222222222222222");

    fn header(user: Address, wb: i128) -> Log {
        Log {
            address: PERP_DEX_ADDRESS,
            data: IPerpDex::AccountBalanceChanged {
                user,
                // Any reason serves here: these self-tests are about the GROUPING, and the reason
                // is not part of the grouping rule.
                reason: crate::types::AccountUpdateReason::Order.code(),
                usdcBalance: primitives::U256::ZERO,
                totalWalletBalance: wb,
                totalCrossWalletBalance: wb,
            }
            .to_log_data(),
        }
    }

    fn row(user: Address) -> Log {
        Log {
            address: PERP_DEX_ADDRESS,
            data: IPerpDex::PositionChanged {
                user,
                marketId: 1,
                amount: 1,
                vQuoteBalance: -1,
                margin: 1,
                leverage: 1,
                realizedPnl: 0,
                closedQuantity: 0,
                entryPrice: 1,
                unrealizedProfit: 0,
                cumulativeRealizedPnl: 0,
                breakevenPrice: 0,
                marginType: 1,
            }
            .to_log_data(),
        }
    }

    fn terminator() -> Log {
        Log {
            address: PERP_DEX_ADDRESS,
            data: IPerpDex::InsuranceFundChanged {
                delta: 1,
                newBalance: 1,
            }
            .to_log_data(),
        }
    }

    /// The shapes that MUST be accepted: a well-formed group, a 0-position group (a deposit, the fee
    /// recipient), and two 0-position groups for the same user whose payloads differ (the liquidation
    /// end state after its close).
    #[test]
    fn the_legitimate_shapes_are_accepted() {
        assert_account_update_groups(&[header(X, 1), row(X), row(X), terminator()]);
        assert_account_update_groups(&[header(X, 1), terminator(), header(Y, 1)]);
        assert_account_update_groups(&[header(X, 1), terminator(), header(X, 2)]);
    }

    #[test]
    #[should_panic(expected = "ORPHAN PositionChanged")]
    fn an_orphan_row_is_rejected() {
        assert_account_update_groups(&[header(X, 1), terminator(), row(X)]);
    }

    /// The failure the whole design exists to prevent: Y's row trailing X's group.
    #[test]
    #[should_panic(expected = "WRONG account")]
    fn a_row_inside_another_users_group_is_rejected() {
        assert_account_update_groups(&[header(X, 1), row(Y)]);
    }

    #[test]
    #[should_panic(expected = "a duplicate")]
    fn a_zero_position_group_repeating_the_previous_payload_is_rejected() {
        assert_account_update_groups(&[header(X, 1), row(X), terminator(), header(X, 1)]);
    }
}

/// Self-tests for the `OrderCancelled` ⇒ prior `OrderRested` guard.
///
/// These drive [`rested_guard::observe`] DIRECTLY with synthetic logs, because the property is
/// about the guard's own decision procedure and a fixture that had to reach it through the matching
/// engine could only express the shapes the engine currently produces — which is the opposite of
/// what a regression guard needs to be pinned against.
///
/// The guard's coverage of the REAL streams is pinned separately and much more bluntly: reporting a
/// TIF expiry as an `OrderCancelled` (the exact production regression) fails FIFTEEN tests across
/// `trading::tests`, because the hook sits in `PerpHost::log` and therefore sees every path.
#[cfg(all(test, debug_assertions))]
mod rested_invariant_self_tests {
    use alloy_primitives::IntoLogData;
    use primitives::{address, Address, FixedBytes, Log};

    use crate::{interface::IPerpDex, PERP_DEX_ADDRESS};

    const X: Address = address!("1111111111111111111111111111111111111111");
    const Y: Address = address!("2222222222222222222222222222222222222222");
    /// Deliberately NOT 1, so a guard reading `OrderCancelled`'s order id out of the wrong topic
    /// slot would pick up this market id instead and the reject cases below would stop failing.
    const MARKET: u64 = 7;
    /// `CancelReason::SelfTradePrevention`.
    const STP: u8 = 9;

    fn id(n: u8) -> FixedBytes<32> {
        let mut b = [0u8; 32];
        b[31] = n;
        FixedBytes(b)
    }

    fn placed(n: u8) -> Log {
        placed_by(X, n)
    }

    fn placed_by(user: Address, n: u8) -> Log {
        Log {
            address: PERP_DEX_ADDRESS,
            data: IPerpDex::OrderPlaced {
                user,
                marketId: MARKET,
                orderId: id(n),
                side: 0,
                price: 1,
                quantity: 1,
                orderType: 0,
                tif: 0,
                clientOrderId: FixedBytes::default(),
                flags: 0,
            }
            .to_log_data(),
        }
    }

    fn rested(n: u8) -> Log {
        Log {
            address: PERP_DEX_ADDRESS,
            data: IPerpDex::OrderRested {
                user: X,
                marketId: MARKET,
                orderId: id(n),
                side: 0,
                price: 1,
                quantity: 1,
                tif: 0,
                clientOrderId: FixedBytes::default(),
                assumingPrice: 1,
                flags: 0,
            }
            .to_log_data(),
        }
    }

    fn modified(n: u8) -> Log {
        Log {
            address: PERP_DEX_ADDRESS,
            data: IPerpDex::OrderModified {
                user: X,
                marketId: MARKET,
                orderId: id(n),
                price: 1,
                quantity: 2,
                filledQuantity: 1,
            }
            .to_log_data(),
        }
    }

    fn cancelled(n: u8) -> Log {
        cancelled_with(X, n, 0)
    }

    fn cancelled_with(user: Address, n: u8, reason: u8) -> Log {
        Log {
            address: PERP_DEX_ADDRESS,
            data: IPerpDex::OrderCancelled {
                user,
                orderId: id(n),
                marketId: MARKET,
                reason,
            }
            .to_log_data(),
        }
    }

    fn expired(n: u8) -> Log {
        Log {
            address: PERP_DEX_ADDRESS,
            data: IPerpDex::OrderExpired {
                user: X,
                marketId: MARKET,
                orderId: id(n),
                filledQuantity: 0,
                expiredQuantity: 1,
                reason: 0,
            }
            .to_log_data(),
        }
    }

    /// Replay a stream through the guard exactly as `PerpHost::log` would.
    fn feed(logs: &[Log]) {
        super::rested_guard::reset();
        for log in logs {
            super::rested_guard::observe(log);
        }
    }

    #[test]
    fn a_placed_then_rested_order_may_be_cancelled() {
        feed(&[placed(1), rested(1), cancelled(1)]);
    }

    /// The cross-call case, which is the overwhelming majority in production: a GTC placed in an
    /// earlier block is cancelled here, so this call's stream contains the cancel and NOTHING else
    /// about that order. It must be accepted — an order can only be in the book because it rested.
    #[test]
    fn a_cancel_of_an_order_not_placed_in_this_call_is_accepted() {
        feed(&[cancelled(1)]);
    }

    /// A partial fill on placement still rests, so the cancel is legitimate even though the order
    /// was born in this call.
    #[test]
    fn a_partially_filled_order_that_rested_may_be_cancelled() {
        feed(&[placed(1), rested(1), cancelled(1)]);
    }

    /// Several lifecycles interleaved in one call (the batch shape): only the one that never rested
    /// is a violation, and it is found among the others.
    #[test]
    #[should_panic(expected = "without ever having RESTED")]
    fn the_one_unrested_cancel_in_a_batch_is_found() {
        feed(&[
            placed(1),
            rested(1),
            placed(2),
            rested(2),
            placed(3), // never rests
            cancelled(1),
            cancelled(3),
        ]);
    }

    /// THE PRODUCTION REGRESSION: an order placed and cancelled in the same call with no rest in
    /// between. This is the shape a TIF expiry took when it was reported as a cancel, and the shape
    /// that broke a downstream projector with "cancelled order not found".
    #[test]
    #[should_panic(expected = "without ever having RESTED")]
    fn placing_then_cancelling_without_resting_is_rejected() {
        feed(&[placed(1), cancelled(1)]);
    }

    /// And the fix, which must be accepted: the same never-rested order reported as an EXPIRY.
    /// `OrderExpired` carries no claim that a book entry existed, so it is not the projector's
    /// removal path and the guard does not police it.
    #[test]
    fn reporting_the_same_unrested_order_as_expired_is_accepted() {
        feed(&[placed(1), expired(1)]);
    }

    // ── `OrderExpired` ⇒ born here, never rested ─────────────────────────────────────────────

    /// The converse mistake: a RESTED order reported as expired would leave the projector's entry
    /// behind forever — it removes on `OrderCancelled`, not on an expiry.
    #[test]
    #[should_panic(expected = "but was RESTED in this call")]
    fn an_expiry_of_a_rested_order_is_rejected() {
        feed(&[placed(1), rested(1), expired(1)]);
    }

    /// An expiry is emitted by the call that placed the order, after its `OrderPlaced`.
    #[test]
    #[should_panic(expected = "but was not PLACED in this call")]
    fn an_expiry_of_an_order_not_placed_in_this_call_is_rejected() {
        feed(&[expired(1)]);
    }

    /// Keyed on the id: another order's `OrderPlaced` does not license it.
    #[test]
    #[should_panic(expected = "but was not PLACED in this call")]
    fn an_expiry_is_not_licensed_by_another_orders_placement() {
        feed(&[placed(2), expired(1)]);
    }

    /// A re-placement of an id starts a new lifecycle: the earlier rest belongs to the previous one
    /// (the shape of two fresh test contexts on one thread, each placing the same user's nonce 0).
    #[test]
    fn a_rest_before_the_ids_latest_placement_does_not_count_against_an_expiry() {
        feed(&[placed(1), rested(1), placed(1), expired(1)]);
    }

    /// …and does not license a cancel either: the new lifecycle has not rested.
    #[test]
    #[should_panic(expected = "without ever having RESTED")]
    fn a_rest_before_the_ids_latest_placement_does_not_license_a_cancel() {
        feed(&[placed(1), rested(1), placed(1), cancelled(1)]);
    }

    // ── `OrderModified`: the order leaves the book and may come back (v47) ─────────────────────

    /// A move that rests again, then a cancel; and one that fills in part and expires, though the
    /// order had rested in this very call.
    #[test]
    fn a_moved_order_is_born_again() {
        feed(&[modified(1), rested(1), cancelled(1)]);
        feed(&[placed(1), rested(1), modified(1), rested(1), cancelled(1)]);
        feed(&[modified(1), expired(1)]);
        feed(&[placed(1), rested(1), modified(1), expired(1)]);
    }

    /// The move ended its rest, so only a new one licenses a cancel.
    #[test]
    #[should_panic(expected = "without ever having RESTED")]
    fn a_moved_order_that_did_not_rest_again_cannot_be_cancelled() {
        feed(&[placed(1), rested(1), modified(1), cancelled(1)]);
    }

    #[test]
    #[should_panic(expected = "but was RESTED in this call")]
    fn a_moved_order_that_rests_again_cannot_expire() {
        feed(&[modified(1), rested(1), expired(1)]);
    }

    /// A moved order is the taker of its call: what self-trade prevention cancels is its owner's.
    #[test]
    fn an_stp_cancel_belongs_to_the_moved_order() {
        feed(&[placed_by(Y, 2), modified(1), cancelled_with(X, 9, STP)]);
    }

    // ── `OrderCancelled(9)` ⇒ the most recent `OrderPlaced`'s user ───────────────────────────

    /// The real shape: the taker's `OrderPlaced`, then the STP cancel of its OWN resting order,
    /// which rested in an earlier call. A batch puts other placements of the same user in between.
    #[test]
    fn an_stp_cancel_of_the_takers_own_order_is_accepted() {
        feed(&[placed_by(X, 1), cancelled_with(X, 9, STP)]);
        feed(&[placed_by(X, 1), rested(1), placed_by(X, 2), cancelled_with(X, 1, STP)]);
    }

    #[test]
    #[should_panic(expected = "STP cancel attribution")]
    fn an_stp_cancel_of_another_users_order_is_rejected() {
        feed(&[placed_by(X, 1), cancelled_with(Y, 9, STP)]);
    }

    /// Only the MOST RECENT placement is the taker: an earlier placement by the cancelled user does
    /// not license it.
    #[test]
    #[should_panic(expected = "STP cancel attribution")]
    fn only_the_most_recent_placement_is_the_taker() {
        feed(&[placed_by(Y, 1), placed_by(X, 2), cancelled_with(Y, 9, STP)]);
    }

    /// No taker at all in this call — an STP cancel has nothing to belong to.
    #[test]
    #[should_panic(expected = "STP cancel attribution")]
    fn an_stp_cancel_with_no_placement_in_this_call_is_rejected() {
        feed(&[cancelled_with(X, 9, STP)]);
    }

    /// The leg is scoped to reason 9: a K9 cancel (reason 2) of another user's maker is the normal
    /// case and must pass.
    #[test]
    fn other_cancel_reasons_are_not_attributed_to_the_taker() {
        feed(&[placed_by(X, 1), cancelled_with(Y, 9, 2)]);
    }

    /// Resting a DIFFERENT order does not license the cancel — the guard keys on the id, so it
    /// cannot be satisfied by an unrelated rest earlier in the stream.
    #[test]
    #[should_panic(expected = "without ever having RESTED")]
    fn a_rest_of_another_order_does_not_license_the_cancel() {
        feed(&[placed(1), placed(2), rested(2), cancelled(1)]);
    }

    /// Order matters: a rest AFTER the cancel is not a prior rest.
    #[test]
    #[should_panic(expected = "without ever having RESTED")]
    fn a_rest_after_the_cancel_does_not_count() {
        feed(&[placed(1), cancelled(1), rested(1)]);
    }

    /// The reset really does clear both sets, so a call boundary cannot leave a stale `born` entry
    /// that makes the NEXT call's legitimate cross-call cancel fail.
    #[test]
    fn the_call_boundary_reset_clears_the_born_set() {
        feed(&[placed(1)]); // born, never rested — a violation is now one cancel away
        feed(&[cancelled(1)]); // ...but `feed` resets first, so this is a cross-call cancel
    }

    /// Foreign logs are ignored entirely, so another contract's event cannot be mistaken for one of
    /// ours on the strength of a colliding topic0.
    #[test]
    fn logs_from_another_address_are_ignored() {
        let mut foreign = placed(1);
        foreign.address = X;
        let mut foreign_cancel = cancelled(1);
        foreign_cancel.address = X;
        feed(&[foreign, foreign_cancel]);
    }
}
